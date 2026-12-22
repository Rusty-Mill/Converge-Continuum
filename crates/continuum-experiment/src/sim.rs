//! Discrete-event simulation of the #920 scheduler over a list of jobs. Pure.
//!
//! Every job is a one-slot validation run whose cost, the time it takes alone,
//! is fixed by the workload. How runs slow each other is an explicit
//! [`Contention`] setting: [`simulate`] uses none, so a run takes the same time
//! however many run beside it, and [`simulate_with`] takes a measured model.
//! Two modes decide how overlapping jobs are kept apart:
//!
//! - [`Mode::Locked`]: each footprint key is an exclusive scheduler lock, so
//!   two jobs sharing a key never run at once (the deterministic baseline).
//! - [`Mode::Speculative`]: no locks; overlapping jobs run together, and when
//!   one passes, every running job sharing a key with it was validated against
//!   a stale base, so it is aborted and queued again. Its run time is waste.
//!
//! Correctness is checked, not assumed: every job passes exactly once, no class
//! exceeds its budget, locked runs never overlap, and no pass is stale.

use crate::contention::{ALONE, Contention};
use continuum_scheduler::{
    Class, Decision, Finished, Lock, Millis, Policy, Priority, Request, RequestId, Resources,
    Scheduler, Workstream,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// One validation job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Job {
    pub index: u32,
    pub arrival_ms: Millis,
    pub cost_ms: Millis,
    /// Footprint keys: paths, or overlap tokens of the historical cohort.
    pub keys: BTreeSet<String>,
    /// Number of paths the job's change touches (the priority predictor input).
    pub footprint: u64,
    pub priority: Priority,
}

/// How overlapping jobs are kept apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Locked,
    Speculative,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Locked => "exclusive lock per footprint key",
            Mode::Speculative => "none; abort and requeue stale runs",
        }
    }
}

/// One slot of the validation budget, and what every job demands.
pub const DEMAND: Resources = Resources {
    cpu_millis: 1000,
    memory_mib: 2048,
    disk_mib: 1024,
    slots: 1,
};

/// What a run produced, in milliseconds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// Arrival to passing evidence, by job index.
    pub latency: BTreeMap<u32, Millis>,
    /// Arrival to the admission whose run passed, by job index.
    pub wait: BTreeMap<u32, Millis>,
    /// Runs started, by job index.
    pub runs: BTreeMap<u32, u32>,
    /// Run time of aborted (stale) runs.
    pub wasted_ms: Millis,
    /// Run time of passing runs.
    pub useful_ms: Millis,
    pub makespan_ms: Millis,
    /// Broken invariants; empty when the run is correct.
    pub violations: Vec<String>,
}

/// Why a simulation could not run at all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Scheduler(continuum_scheduler::Error),
    /// The policy can run more validations at once than the contention model
    /// was measured for.
    Unmeasured {
        running: u32,
    },
    /// The event loop exceeded its step bound (a scheduler that never drains).
    Stalled {
        steps: u64,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Scheduler(e) => write!(f, "scheduler: {e}"),
            Error::Unmeasured { running } => write!(
                f,
                "the contention model has no slowdown for {running} runs at once"
            ),
            Error::Stalled { steps } => write!(f, "simulation stalled after {steps} steps"),
        }
    }
}

impl std::error::Error for Error {}

impl From<continuum_scheduler::Error> for Error {
    fn from(e: continuum_scheduler::Error) -> Self {
        Error::Scheduler(e)
    }
}

fn request_id(index: u32) -> RequestId {
    let mut bytes = [0u8; 32];
    bytes[28..].copy_from_slice(&index.to_be_bytes());
    RequestId(bytes)
}

fn request(job: &Job, mode: Mode) -> Result<Request, Error> {
    let locks = match mode {
        Mode::Locked => job
            .keys
            .iter()
            .map(|k| Lock::new(k))
            .collect::<Result<_, _>>()?,
        Mode::Speculative => BTreeSet::new(),
    };
    Ok(Request {
        id: request_id(job.index),
        workstream: Workstream::new(&format!("change-{}", job.index))?,
        class: Class::Validation,
        priority: job.priority,
        demand: DEMAND,
        needs: BTreeSet::new(),
        locks,
        evidence: None,
    })
}

/// Work is counted in this many units per millisecond of a run alone, so that
/// progress under contention stays in integers.
const UNITS: u64 = 1_000_000;

struct Running {
    start: Millis,
    /// Work left, in [`UNITS`].
    left: u64,
}

/// Units each run completes per millisecond while `running` run at once.
fn speed(contention: &Contention, running: usize) -> Result<u64, Error> {
    let slowdown = contention.at(running).ok_or(Error::Unmeasured {
        running: u32::try_from(running).unwrap_or(u32::MAX),
    })?;
    Ok((UNITS * ALONE / slowdown).max(1))
}

struct State<'a> {
    jobs: BTreeMap<RequestId, &'a Job>,
    running: BTreeMap<RequestId, Running>,
    /// When each job passed.
    passed_at: BTreeMap<u32, Millis>,
    out: Outcome,
}

impl State<'_> {
    fn overlaps(&self, a: &Job, b: &Job) -> bool {
        a.index != b.index && !a.keys.is_disjoint(&b.keys)
    }

    fn admit(&mut self, id: RequestId, now: Millis, mode: Mode) {
        let Some(job) = self.jobs.get(&id).copied() else {
            self.out.violations.push(format!("admitted unknown {id}"));
            return;
        };
        if mode == Mode::Locked {
            let clash = self
                .running
                .keys()
                .filter_map(|r| self.jobs.get(r))
                .any(|other| self.overlaps(job, other));
            if clash {
                self.out
                    .violations
                    .push(format!("job {} ran beside an overlapping job", job.index));
            }
        }
        *self.out.runs.entry(job.index).or_default() += 1;
        self.out.wait.insert(job.index, now - job.arrival_ms);
        self.running.insert(
            id,
            Running {
                start: now,
                left: job.cost_ms.saturating_mul(UNITS),
            },
        );
    }

    fn pass(&mut self, job: &Job, run: &Running, now: Millis) {
        let stale = self
            .passed_at
            .iter()
            .filter(|(_, at)| **at > run.start)
            .filter_map(|(i, _)| self.jobs.get(&request_id(*i)))
            .any(|other| self.overlaps(job, other));
        if stale {
            self.out
                .violations
                .push(format!("job {} passed on a stale base", job.index));
        }
        if self.passed_at.insert(job.index, now).is_some() {
            self.out
                .violations
                .push(format!("job {} passed twice", job.index));
        }
        self.out.latency.insert(job.index, now - job.arrival_ms);
        self.out.useful_ms += now - run.start;
    }
}

/// Simulates `jobs` under `policy` and `mode`, runs never slowing each other.
pub fn simulate(policy: &Policy, jobs: &[Job], mode: Mode) -> Result<Outcome, Error> {
    simulate_with(policy, jobs, mode, &Contention::None)
}

/// Simulates `jobs` under `policy` and `mode`, runs slowing each other as
/// `contention` says. Whenever the number running changes, every run's speed
/// changes with it.
pub fn simulate_with(
    policy: &Policy,
    jobs: &[Job],
    mode: Mode,
    contention: &Contention,
) -> Result<Outcome, Error> {
    let mut scheduler = Scheduler::new(policy.clone())?;
    let mut pending: Vec<(&Job, Request)> = jobs
        .iter()
        .map(|j| request(j, mode).map(|r| (j, r)))
        .collect::<Result<_, _>>()?;
    pending.sort_by_key(|(j, _)| std::cmp::Reverse((j.arrival_ms, j.index)));
    let mut state = State {
        jobs: jobs.iter().map(|j| (request_id(j.index), j)).collect(),
        running: BTreeMap::new(),
        passed_at: BTreeMap::new(),
        out: Outcome::default(),
    };
    let bound = 64 * (jobs.len() as u64 + 1) * (jobs.len() as u64 + 1);
    let mut now: Millis = 0;
    for _ in 0..bound {
        while let Some((job, _)) = pending.last()
            && job.arrival_ms <= now
        {
            let Some((_, req)) = pending.pop() else { break };
            scheduler.submit(req, now)?;
        }
        for decision in scheduler.decide(now) {
            match decision {
                Decision::Admitted { id, .. } => state.admit(id, now, mode),
                Decision::Deferred { .. } | Decision::Requeued { .. } => {}
                other => state
                    .out
                    .violations
                    .push(format!("unexpected decision {other:?}")),
            }
        }
        if state.running.len() > policy.validation.slots as usize {
            state.out.violations.push(format!("over budget at {now}"));
        }
        let speed = match state.running.len() {
            0 => UNITS,
            running => speed(contention, running)?,
        };
        let next_end = state
            .running
            .values()
            .map(|r| now.saturating_add(r.left.div_ceil(speed)))
            .min();
        let next_arrival = pending.last().map(|(j, _)| j.arrival_ms);
        let next = match (next_end, next_arrival) {
            (Some(e), Some(a)) => e.min(a),
            (Some(t), None) | (None, Some(t)) => t,
            (None, None) => return Ok(finish(state, jobs, &scheduler, now)),
        };
        for run in state.running.values_mut() {
            run.left = run.left.saturating_sub((next - now).saturating_mul(speed));
        }
        now = next;
        complete_due(&mut state, &mut scheduler, now, mode)?;
    }
    Err(Error::Stalled { steps: bound })
}

fn complete_due(
    state: &mut State<'_>,
    scheduler: &mut Scheduler,
    now: Millis,
    mode: Mode,
) -> Result<(), Error> {
    let due: Vec<RequestId> = state
        .running
        .iter()
        .filter(|(_, r)| r.left == 0)
        .map(|(id, _)| *id)
        .collect();
    for id in due {
        let (Some(run), Some(job)) = (state.running.remove(&id), state.jobs.get(&id).copied())
        else {
            continue;
        };
        scheduler.finish(&id, Finished::Passed)?;
        state.pass(job, &run, now);
        if mode == Mode::Speculative {
            abort_stale(state, scheduler, job, now)?;
        }
    }
    Ok(())
}

/// Aborts every running job that shares a key with `passed`: its base moved.
fn abort_stale(
    state: &mut State<'_>,
    scheduler: &mut Scheduler,
    passed: &Job,
    now: Millis,
) -> Result<(), Error> {
    let stale: Vec<RequestId> = state
        .running
        .keys()
        .filter(|id| {
            state
                .jobs
                .get(id)
                .is_some_and(|other| state.overlaps(passed, other))
        })
        .copied()
        .collect();
    for id in stale {
        if let Some(run) = state.running.remove(&id) {
            state.out.wasted_ms += now - run.start;
            scheduler.finish(&id, Finished::Aborted)?;
        }
    }
    Ok(())
}

fn finish(mut state: State<'_>, jobs: &[Job], scheduler: &Scheduler, now: Millis) -> Outcome {
    if scheduler.waiting() != 0 {
        state
            .out
            .violations
            .push(format!("{} jobs left waiting", scheduler.waiting()));
    }
    for job in jobs {
        if !state.passed_at.contains_key(&job.index) {
            state
                .out
                .violations
                .push(format!("job {} never passed", job.index));
        }
    }
    state.out.makespan_ms = now;
    state.out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contention::Slowdowns;

    fn policy(slots: u32) -> Policy {
        Policy {
            validation: Resources {
                cpu_millis: 1000 * u64::from(slots),
                memory_mib: 2048 * u64::from(slots),
                disk_mib: 1024 * u64::from(slots),
                slots,
            },
            development: Resources::ZERO,
            aging_step_ms: 1_000,
            starvation_ms: u64::MAX,
            workstream_slots: 1,
            max_waiting: 64,
        }
    }

    fn job(index: u32, arrival_ms: Millis, cost_ms: Millis, keys: &[&str]) -> Job {
        Job {
            index,
            arrival_ms,
            cost_ms,
            keys: keys.iter().map(|k| (*k).to_owned()).collect(),
            footprint: keys.len() as u64,
            priority: Priority(0),
        }
    }

    #[test]
    fn locked_mode_serializes_overlapping_jobs() {
        let jobs = [job(0, 0, 100, &["hot"]), job(1, 0, 100, &["hot"])];
        let out = simulate(&policy(2), &jobs, Mode::Locked).unwrap();
        assert!(out.violations.is_empty(), "{:?}", out.violations);
        assert_eq!(
            out.latency.values().copied().collect::<Vec<_>>(),
            [100, 200]
        );
        assert_eq!(out.wasted_ms, 0);
    }

    #[test]
    fn speculative_mode_aborts_stale_runs_and_counts_waste() {
        let jobs = [job(0, 0, 100, &["hot"]), job(1, 50, 100, &["hot"])];
        let out = simulate(&policy(2), &jobs, Mode::Speculative).unwrap();
        assert!(out.violations.is_empty(), "{:?}", out.violations);
        // Job 1 started at 50, was aborted at 100 (50 ms wasted), reran to 200.
        assert_eq!(out.wasted_ms, 50);
        assert_eq!(out.runs.get(&1), Some(&2));
        assert_eq!(out.latency.get(&1), Some(&150));
    }

    #[test]
    fn disjoint_jobs_run_in_parallel_in_both_modes() {
        let jobs = [job(0, 0, 100, &["a"]), job(1, 0, 100, &["b"])];
        for mode in [Mode::Locked, Mode::Speculative] {
            let out = simulate(&policy(2), &jobs, mode).unwrap();
            assert_eq!(out.makespan_ms, 100, "{mode:?}");
            assert_eq!(out.wasted_ms, 0);
        }
    }

    #[test]
    fn identical_inputs_give_identical_outcomes() {
        let jobs: Vec<Job> = (0..20)
            .map(|i| job(i, u64::from(i) * 30, 70 + u64::from(i % 3) * 40, &["x"]))
            .collect();
        let a = simulate(&policy(3), &jobs, Mode::Speculative).unwrap();
        assert_eq!(a, simulate(&policy(3), &jobs, Mode::Speculative).unwrap());
        assert!(a.violations.is_empty());
    }

    #[test]
    fn refuses_an_unusable_lock_name() {
        let long = "k".repeat(200);
        let jobs = [job(0, 0, 1, &[long.as_str()])];
        assert!(matches!(
            simulate(&policy(1), &jobs, Mode::Locked),
            Err(Error::Scheduler(_))
        ));
    }

    fn slowed(permille: &[u64]) -> Contention {
        Contention::Measured(Slowdowns::new("test", permille.to_vec()).unwrap())
    }

    #[test]
    fn contention_slows_only_the_time_runs_share() {
        // Alone until 40, then at half speed together: job 0 has 60 left, so it
        // ends at 160; job 1 then has 40 left alone and ends at 200.
        let jobs = [job(0, 0, 100, &["a"]), job(1, 40, 100, &["b"])];
        let run = |c: &Contention| simulate_with(&policy(2), &jobs, Mode::Locked, c).unwrap();
        let out = run(&slowed(&[1000, 2000]));
        assert!(out.violations.is_empty(), "{:?}", out.violations);
        assert_eq!(out.latency, [(0, 160), (1, 160)].into());
        assert_eq!(out.useful_ms, 320);
        assert_eq!(run(&slowed(&[1000, 1000])), run(&Contention::None));
    }

    #[test]
    fn serialized_runs_do_not_slow_each_other() {
        let jobs = [job(0, 0, 100, &["hot"]), job(1, 0, 100, &["hot"])];
        let model = slowed(&[1000, 2000]);
        let out = simulate_with(&policy(2), &jobs, Mode::Locked, &model).unwrap();
        assert_eq!(out.latency, [(0, 100), (1, 200)].into());
        let out = simulate_with(&policy(2), &jobs, Mode::Speculative, &model).unwrap();
        // Both pass at 200 at the earliest: speculation wastes a slowed run.
        assert_eq!(out.wasted_ms, 200);
        assert_eq!(out.latency, [(0, 200), (1, 300)].into());
    }

    #[test]
    fn a_level_without_a_measurement_is_refused() {
        let jobs = [job(0, 0, 1, &["a"]), job(1, 0, 1, &["b"])];
        assert_eq!(
            simulate_with(&policy(2), &jobs, Mode::Locked, &slowed(&[1000])),
            Err(Error::Unmeasured { running: 2 })
        );
    }
}
