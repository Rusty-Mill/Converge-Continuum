//! Shared builders and a seeded discrete-event simulation of the scheduler.
#![allow(dead_code)]

use continuum_scheduler::{
    Class, Decision, EvidenceKey, Finished, Lock, Millis, Policy, Priority, Request, RequestId,
    Resources, Scheduler, Workstream,
};
use std::collections::{BTreeMap, BTreeSet};

pub fn id(n: u32) -> RequestId {
    let mut bytes = [0u8; 32];
    bytes[28..].copy_from_slice(&n.to_be_bytes());
    RequestId(bytes)
}

pub fn key(n: u32) -> EvidenceKey {
    EvidenceKey(id(n).0)
}

pub fn res(cpu_millis: u64, memory_mib: u64, slots: u32) -> Resources {
    Resources {
        cpu_millis,
        memory_mib,
        disk_mib: 100 * u64::from(slots),
        slots,
    }
}

pub fn policy() -> Policy {
    Policy {
        validation: res(4000, 8192, 4),
        development: res(2000, 4096, 2),
        aging_step_ms: 1_000,
        starvation_ms: 10_000,
        workstream_slots: 2,
        max_waiting: 64,
    }
}

/// A one-slot validation request in workstream `ws`.
pub fn req(n: u32, ws: &str) -> Request {
    Request {
        id: id(n),
        workstream: Workstream::new(ws).expect("workstream"),
        class: Class::Validation,
        priority: Priority(0),
        demand: res(1000, 2048, 1),
        needs: BTreeSet::new(),
        locks: BTreeSet::new(),
        evidence: None,
    }
}

pub fn lock(name: &str) -> Lock {
    Lock::new(name).expect("lock")
}

pub fn admitted(decisions: &[Decision]) -> Vec<RequestId> {
    decisions
        .iter()
        .filter_map(|d| match d {
            Decision::Admitted { id, .. } => Some(*id),
            _ => None,
        })
        .collect()
}

/// SplitMix64: a tiny seeded generator, so workloads need no dependency.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// One simulated job: when it arrives, how long it runs, and how it ends.
#[derive(Clone, Debug)]
pub struct Job {
    pub arrives: Millis,
    pub request: Request,
    pub runs_ms: Millis,
    pub passes: bool,
    /// The first run ends without evidence (a crashed worker).
    pub aborts_once: bool,
}

/// A seeded workload: `n` jobs across `workstreams`, with priorities, sizes,
/// prerequisites, shared evidence keys and failures drawn from `seed`.
pub fn workload(seed: u64, n: u32, workstreams: u32) -> Vec<Job> {
    let mut rng = Rng::new(seed);
    let mut arrives = 0;
    (0..n)
        .map(|i| {
            arrives += rng.below(400);
            let ws = format!("ws-{}", rng.below(u64::from(workstreams)));
            let mut request = req(i, &ws);
            request.priority = Priority(u8::try_from(rng.below(4)).unwrap_or(0));
            let slots = if rng.below(8) == 0 { 3 } else { 1 };
            request.demand = res(900 * u64::from(slots), 1500 * u64::from(slots), slots);
            if rng.below(5) == 0 {
                request.class = Class::Development;
                request.demand = res(1000, 2000, 1);
            } else {
                request.evidence = Some(key(
                    u32::try_from(rng.below(u64::from(n) / 2 + 1)).unwrap_or(0)
                ));
            }
            if i > 0 && rng.below(4) == 0 {
                request
                    .needs
                    .insert(id(u32::try_from(rng.below(u64::from(i))).unwrap_or(0)));
            }
            if rng.below(6) == 0 {
                request.locks.insert(lock("branch:main"));
            }
            Job {
                arrives,
                request,
                runs_ms: 500 + rng.below(3_000),
                passes: rng.below(10) != 0,
                aborts_once: rng.below(12) == 0,
            }
        })
        .collect()
}

/// What a simulation run produced: the full decision log and its measures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub log: Vec<(Millis, Decision)>,
    /// Requests settled as passing (ran, reused or shared).
    pub passed: usize,
    pub runs: usize,
    pub makespan: Millis,
    /// Longest wait from arrival to admission or settlement without a run.
    pub max_wait: Millis,
    pub waits: BTreeMap<RequestId, Millis>,
    /// Passing requests per workstream.
    pub progress: BTreeMap<String, usize>,
    pub refused: usize,
}

/// Runs `jobs` to completion against `policy`, checking after every pass that
/// no class reserves more than its budget.
pub fn simulate(policy: Policy, jobs: &[Job]) -> Outcome {
    let mut scheduler = Scheduler::new(policy.clone()).expect("policy");
    let jobs_by_id: BTreeMap<RequestId, &Job> = jobs.iter().map(|j| (j.request.id, j)).collect();
    let mut pending: Vec<&Job> = jobs.iter().rev().collect();
    let mut running: BTreeMap<(Millis, RequestId), Resources> = BTreeMap::new();
    let mut aborted: BTreeSet<RequestId> = BTreeSet::new();
    let mut out = Outcome {
        log: Vec::new(),
        passed: 0,
        runs: 0,
        makespan: 0,
        max_wait: 0,
        waits: BTreeMap::new(),
        progress: BTreeMap::new(),
        refused: 0,
    };
    let mut now: Millis = 0;
    loop {
        while pending.last().is_some_and(|j| j.arrives <= now) {
            let Some(job) = pending.pop() else { break };
            if scheduler.submit(job.request.clone(), now).is_err() {
                out.refused += 1;
            }
        }
        for decision in scheduler.decide(now) {
            record(&mut out, &jobs_by_id, now, &decision);
            if let Decision::Admitted { id, reserved, .. } = decision {
                let runs_ms = jobs_by_id.get(&id).map_or(1, |j| j.runs_ms);
                running.insert((now + runs_ms, id), reserved);
                out.runs += 1;
            }
            out.log.push((now, decision));
        }
        for class in [Class::Validation, Class::Development] {
            let used = running
                .iter()
                .filter(|((_, id), _)| jobs_by_id.get(id).is_some_and(|j| j.request.class == class))
                .fold(Resources::ZERO, |acc, (_, r)| acc.saturating_add(r));
            assert!(
                used.fits(policy.capacity(class)),
                "{class:?} over budget: {used:?}"
            );
        }
        let next_finish = running.keys().next().map(|(t, _)| *t);
        let next_arrival = pending.last().map(|j| j.arrives);
        now = match (next_finish, next_arrival) {
            (Some(f), Some(a)) => f.min(a),
            (Some(t), None) | (None, Some(t)) => t,
            (None, None) => break,
        };
        let due: Vec<(Millis, RequestId)> =
            running.keys().filter(|(t, _)| *t <= now).copied().collect();
        for slot in due {
            running.remove(&slot);
            let (_, id) = slot;
            let Some(job) = jobs_by_id.get(&id) else {
                continue;
            };
            let finished = if job.aborts_once && aborted.insert(id) {
                Finished::Aborted
            } else if job.passes {
                Finished::Passed
            } else {
                Finished::Failed
            };
            if finished == Finished::Passed {
                credit(&mut out, job);
            }
            for decision in scheduler.finish(&id, finished).expect("running") {
                if let Decision::Shared {
                    id, passed: true, ..
                } = decision
                    && let Some(j) = jobs_by_id.get(&id)
                {
                    credit(&mut out, j);
                }
                out.log.push((now, decision));
            }
        }
        out.makespan = now;
    }
    assert_eq!(scheduler.waiting(), 0, "work left waiting");
    out
}

fn credit(out: &mut Outcome, job: &Job) {
    out.passed += 1;
    *out.progress
        .entry(job.request.workstream.as_str().to_owned())
        .or_default() += 1;
}

fn record(out: &mut Outcome, jobs: &BTreeMap<RequestId, &Job>, now: Millis, decision: &Decision) {
    let (id, reused) = match decision {
        Decision::Admitted { id, .. } | Decision::Coalesced { id, .. } => (*id, false),
        Decision::Reused { id, .. } => (*id, true),
        _ => return,
    };
    let Some(job) = jobs.get(&id) else { return };
    if reused {
        credit(out, job);
    }
    let wait = now.saturating_sub(job.arrives);
    out.waits.entry(id).or_insert(wait);
    out.max_wait = out.max_wait.max(wait);
}
