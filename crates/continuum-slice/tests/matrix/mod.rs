//! The M5 scale, failure and recovery matrix (Mill Board #923).
//!
//! Each trial drives one shape of a frozen matched workload (#919) through
//! the M4 slice instance: every change arrives at its scaled arrival time, is
//! imported, defined, planned, validated on the local pool with a check that
//! runs for its scaled merge-gate cost, authorized and promoted by
//! compare-and-swap. The policy is deterministic and not adaptive: one
//! integration at a time, on the exact head; a change whose base moved before
//! it could land is validated again (and rebased by its agent when its paths
//! no longer apply). One fault is injected per trial. Durations are observed
//! on the host and reported in workload seconds; an estimate from the same
//! arrivals and costs sits beside them. See `docs/scale-matrix-v1.md`.
#![allow(dead_code)]

use crate::slice::{REVIEWER, Setup, Slice, Validation, support};
use continuum_bench::compare::{Conditions, Distribution, MetricId, Pin, Provenance, Series, Unit};
use continuum_bench::frozen::{Frozen, Paths};
use continuum_bench::workload::{self, Change as Planned, Empirical, Matched, Shape, Spec};
use continuum_coordinator::Lease;
use continuum_coordinator::{Coordinator, JobId, Name, Outcome, Phase as JobPhase, SystemClock};
use continuum_kernel::{GitObjectId, PublishedChange};
use continuum_planner::Block;
use continuum_ports::{RepositoryId, Version};
use continuum_promotion::{
    Cas, Disposition, GitRemote, OperationId, Phase, PromotionError, Remote, RemoteError,
};
use continuum_validation::{Check, Policy as CheckPolicy, Requirements, Scope, Toolchain};
use continuum_worker::{
    Assignment, Capabilities, Ending, LocalWorker, Progress, Record, Scheduled, Settled, Worker,
    WorkerError, records,
};
use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// The policy under trial, recorded in every series.
pub const POLICY: &str =
    "serial exact-head: validate on the head, promote by CAS, revalidate stale";
/// How the estimate is computed from the workload alone.
pub const MODEL: &str = "workload model: FIFO, eager revalidation, zero overhead";
/// Name of the required check every transaction carries.
const GATE: &str = "gate";
/// Validation slots and workers.
pub const SLOTS: u32 = 2;
const ATTEMPTS: u8 = 3;

/// The one fault a trial injects.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Fault {
    /// No fault: the reference row.
    None,
    /// The process restarts (journal reopened, pool rebuilt, tasks
    /// resubmitted) after the second integration, with validations in flight.
    Restart,
    /// A worker stops answering on its first assignment and never releases
    /// it; the lease runs out, another worker runs the job, and the late
    /// result is discarded.
    LostLease,
    /// After the first integration, someone pushes to the remote directly;
    /// Converge's view of the branch is stale until a promotion diverges.
    StaleRef,
    /// At the second promotion the update lands but the reply is lost, and
    /// the remote stays unreachable for a while; recovery reads it back.
    Partition,
    /// Every arrival, submission, promotion and integration record is
    /// delivered twice.
    Repeat,
}

impl Fault {
    pub const ALL: [Fault; 6] = [
        Fault::None,
        Fault::Restart,
        Fault::LostLease,
        Fault::StaleRef,
        Fault::Partition,
        Fault::Repeat,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Fault::None => "none",
            Fault::Restart => "restart",
            Fault::LostLease => "lost-lease",
            Fault::StaleRef => "stale-ref",
            Fault::Partition => "partition",
            Fault::Repeat => "repeated-delivery",
        }
    }
}

/// One cell of the matrix.
#[derive(Clone, Copy, Debug)]
pub struct Trial {
    pub shape: Shape,
    pub fault: Fault,
    /// Real microseconds per workload second.
    pub us_per_s: u64,
}

/// The frozen baseline and a matched workload drawn from it with `spec`.
pub struct Bench {
    pub frozen: Frozen,
    pub matched: Matched,
}

impl Bench {
    pub fn load(seed: u64, changes: u32, shared: u32) -> Self {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let frozen = Frozen::load(&Paths::in_repo(&root)).expect("frozen baseline");
        let empirical = Empirical::from_frozen(&frozen).expect("observed distributions");
        let spec = Spec {
            seed,
            changes: NonZeroU32::new(changes).expect("changes"),
            shared_paths: NonZeroU32::new(shared).expect("shared paths"),
        };
        let matched = workload::generate(&spec, &empirical);
        Self { frozen, matched }
    }
}

/// A worker that, on its first assignment only, keeps the job past its lease:
/// it waits until the pool cancels the expired attempt, then runs it anyway
/// and returns late.
struct Unresponsive {
    inner: LocalWorker,
    armed: AtomicBool,
}

impl Worker for Unresponsive {
    fn name(&self) -> &Name {
        self.inner.name()
    }

    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    fn execute(
        &self,
        assignment: &Assignment,
        cancel: &AtomicBool,
    ) -> Result<continuum_validation::Evidence, WorkerError> {
        if !self.armed.swap(false, Ordering::SeqCst) {
            return self.inner.execute(assignment, cancel);
        }
        while !cancel.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        self.inner.execute(assignment, &AtomicBool::new(false))
    }
}

fn setup(fault: Fault) -> Setup {
    let mut setup = Setup::local(SLOTS);
    setup.max_attempts = ATTEMPTS;
    // Wide enough that a slow host does not expire a healthy attempt: a restart
    // already costs a job one of its attempts.
    setup.allowance = Duration::from_secs(10);
    if fault == Fault::LostLease {
        setup.wrap = |w| {
            if w.name().as_str() == "worker-1" {
                Arc::new(Unresponsive {
                    inner: w,
                    armed: AtomicBool::new(true),
                })
            } else {
                Arc::new(w)
            }
        };
    }
    setup
}

/// The real remote, with a partition counted in reads, so it holds however
/// slow the host is. When armed, the next update is delivered, its reply is
/// lost, and the next `partition_on_send` reads fail.
struct Link {
    inner: GitRemote,
    sent: usize,
    partition_on_send: Option<usize>,
    /// Reads still to refuse.
    down_reads: usize,
    /// Reads refused.
    unreadable: usize,
}

/// Reads the partition refuses after the lost reply.
const PARTITION_READS: usize = 3;

impl Remote for Link {
    fn repository(&self) -> &RepositoryId {
        self.inner.repository()
    }
    fn read(
        &mut self,
        branch: &continuum_authority::Branch,
    ) -> Result<Option<GitObjectId>, RemoteError> {
        if self.down_reads > 0 {
            self.down_reads -= 1;
            self.unreadable += 1;
            return Err(RemoteError("partitioned".into()));
        }
        self.inner.read(branch)
    }
    fn compare_and_swap(
        &mut self,
        branch: &continuum_authority::Branch,
        expected: &GitObjectId,
        new: &GitObjectId,
    ) -> Cas {
        if let Some(down) = self.partition_on_send.take() {
            self.sent += 1;
            let _ = self.inner.compare_and_swap(branch, expected, new);
            self.down_reads = down;
            return Cas::Unknown("partitioned after send".into());
        }
        self.sent += 1;
        self.inner.compare_and_swap(branch, expected, new)
    }
    fn lands(
        &mut self,
        head: &GitObjectId,
        base: &GitObjectId,
        candidate: &GitObjectId,
    ) -> Result<bool, RemoteError> {
        self.inner.lands(head, base, candidate)
    }
}

/// A change whose intent is recorded and whose update is being sent or
/// resolved.
#[derive(Clone)]
struct Promoting {
    validation: Validation,
    rev: u32,
    job: JobId,
    op: OperationId,
    permit: continuum_authority::Permit,
}

/// Where one change stands.
#[derive(Clone)]
enum Stage {
    Pending,
    Validating {
        validation: Box<Validation>,
        /// The agent's revision this validation's candidate was built from.
        rev: u32,
        job: JobId,
        submitted: u64,
    },
    Promoting(Box<Promoting>),
    Integrated,
}

/// One workload change and what happened to it.
struct Item {
    planned: Planned,
    tx: String,
    actor: String,
    change: Option<PublishedChange>,
    rev: u32,
    stage: Stage,
    arrived: Option<Instant>,
    integrated: Option<Instant>,
    /// The revision admitted with the validation that was promoted.
    admitted_rev: Option<u32>,
    /// Distinct jobs submitted (each is one validation of distinct inputs).
    jobs: Vec<JobId>,
    rebases: u32,
    /// Queue wait and execution of the validation that landed, coordinator ms.
    landed: Option<(u64, u64)>,
}

impl Item {
    fn paths(&self) -> Vec<String> {
        written(&self.planned)
    }

    fn content(&self) -> String {
        content(self.planned.index, self.rev)
    }
}

/// The bytes change `index` writes to each of its paths at revision `rev`.
pub fn content(index: u32, rev: u32) -> String {
    format!("change {index} rev {rev}\n")
}

/// The paths a workload change writes; a change with no path gets one marker
/// file so it has a commit (its own, so overlap is unchanged).
pub fn written(change: &Planned) -> Vec<String> {
    if change.paths.is_empty() {
        return vec![format!("c{}/.marker", change.index)];
    }
    change.paths.clone()
}

/// What one trial observed.
pub struct TrialRun {
    pub trial: Trial,
    pub changes: usize,
    pub integrations: usize,
    pub updates_sent: usize,
    /// Per change, workload seconds.
    pub latency: Vec<i64>,
    pub queue: Vec<i64>,
    pub execution: Vec<i64>,
    pub estimated_latency: Vec<i64>,
    pub estimated_queue: Vec<i64>,
    /// The workload's gate cost per change, the estimate of execution.
    pub gate_costs: Vec<i64>,
    /// Per change: validations run (distinct inputs) and agent rebases.
    pub validations: Vec<i64>,
    pub rebases: Vec<i64>,
    /// Attempts by ending, from the admission log.
    pub endings: BTreeMap<String, usize>,
    /// Busy slot time over slots × makespan.
    pub utilization_pct: i64,
    /// Longest wait for a slot, workload seconds.
    pub max_queue: i64,
    pub deferrals: usize,
    pub correctness: Vec<(String, bool)>,
    pub notes: Vec<String>,
    pub spent: Spent,
    /// First arrival to last integration, host time.
    pub makespan: Duration,
    pub wall: Duration,
}

/// Run one trial of `bench`.
pub fn run(bench: &Bench, trial: Trial) -> TrialRun {
    let started = Instant::now();
    let mut d = Driver::new(bench, trial);
    let deadline = d.t0 + Duration::from_secs(600);
    while d
        .items
        .iter()
        .any(|i| !matches!(i.stage, Stage::Integrated))
    {
        assert!(Instant::now() < deadline, "trial did not finish");
        d.arrivals();
        d.step_pool();
        d.validations();
        d.promotion();
        d.faults();
        std::thread::sleep(Duration::from_millis(2));
    }
    let makespan = d.t0.elapsed();
    d.drain();
    d.finish(makespan, started)
}

/// One trial's live state.
struct Driver<'a> {
    bench: &'a Bench,
    trial: Trial,
    s: Slice,
    items: Vec<Item>,
    link: Link,
    repeat: bool,
    notes: Vec<String>,
    external: Option<GitObjectId>,
    restarted: bool,
    promotions: usize,
    checks: Checks,
    spent: Spent,
    t0: Instant,
}

impl<'a> Driver<'a> {
    fn new(bench: &'a Bench, trial: Trial) -> Self {
        let s = Slice::with(setup(trial.fault));
        let items = bench
            .matched
            .get(trial.shape)
            .changes
            .iter()
            .map(|p| Item {
                planned: p.clone(),
                tx: format!("T-{}", p.index),
                actor: format!("agent:c{}", p.index),
                change: None,
                rev: 0,
                stage: Stage::Pending,
                arrived: None,
                integrated: None,
                admitted_rev: None,
                jobs: Vec::new(),
                rebases: 0,
                landed: None,
            })
            .collect();
        let link = Link {
            inner: s.wire(false).inner,
            sent: 0,
            partition_on_send: None,
            down_reads: 0,
            unreadable: 0,
        };
        Self {
            bench,
            trial,
            s,
            items,
            link,
            repeat: trial.fault == Fault::Repeat,
            notes: Vec::new(),
            external: None,
            restarted: false,
            promotions: 0,
            checks: Checks::default(),
            spent: Spent::default(),
            t0: Instant::now(),
        }
    }

    /// Changes whose scaled arrival time has come are imported and validated.
    fn arrivals(&mut self) {
        let now = self.t0.elapsed();
        let (trial, repeat) = (self.trial, self.repeat);
        for item in self.items.iter_mut() {
            if !matches!(item.stage, Stage::Pending) || now < scaled(trial, item.planned.arrival_s)
            {
                continue;
            }
            item.arrived = Some(Instant::now());
            let s = &mut self.s;
            timed(&mut self.spent.prepare, || {
                revalidate(s, item, trial, repeat)
            });
        }
    }

    fn step_pool(&mut self) {
        let steps = if self.repeat { 2 } else { 1 };
        for _ in 0..steps {
            let s = &mut self.s;
            let progress = timed(&mut self.spent.pool, || {
                s.pool.step(&mut s.journal).expect("step")
            });
            self.checks.observe(progress);
        }
    }

    /// Step until no worker thread is left, still recording what each step
    /// did: a late result can settle after the last integration.
    fn drain(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(120);
        while self.s.pool.busy() > 0 {
            assert!(Instant::now() < deadline, "workers did not finish");
            self.step_pool();
            std::thread::sleep(Duration::from_millis(20));
        }
        self.step_pool();
    }

    /// A verified validation whose base moved, or a failed one, goes round
    /// again on the head.
    fn validations(&mut self) {
        let (trial, repeat) = (self.trial, self.repeat);
        for item in self.items.iter_mut() {
            let Stage::Validating { job, .. } = &item.stage else {
                continue;
            };
            let phase = self
                .s
                .pool
                .coordinator()
                .job(job)
                .expect("job")
                .phase
                .clone();
            // Equal inputs are one job, so a job that failed for good would
            // fail again: every check here passes on a correct candidate, so
            // that is a broken run, not a retry.
            assert!(
                !matches!(phase, JobPhase::Failed | JobPhase::Cancelled),
                "{} validation ended {phase:?}: {:?}",
                item.tx,
                records(&self.s.journal)
                    .expect("records")
                    .into_iter()
                    .filter(|r| r.job == *job)
                    .map(|r| r.scheduled)
                    .collect::<Vec<_>>()
            );
            let again = matches!(phase, JobPhase::Verified { .. }) && !item_on_head(&self.s, item);
            if again {
                let s = &mut self.s;
                timed(&mut self.spent.prepare, || {
                    revalidate(s, item, trial, repeat)
                });
            }
        }
    }

    /// One promotion in flight at a time: settle it, or start the next.
    fn promotion(&mut self) {
        let i = match self
            .items
            .iter()
            .position(|i| matches!(i.stage, Stage::Promoting(_)))
        {
            Some(i) => i,
            None => {
                let Some(i) = next_ready(&self.s, &self.items) else {
                    return;
                };
                self.promotions += 1;
                if self.trial.fault == Fault::Partition && self.promotions == 2 {
                    self.partition();
                }
                let (s, item) = (&mut self.s, &mut self.items[i]);
                timed(&mut self.spent.promote, || start_promotion(s, item));
                i
            }
        };
        let (s, item, link, notes) = (
            &mut self.s,
            &mut self.items[i],
            &mut self.link,
            &mut self.notes,
        );
        let (trial, repeat) = (self.trial, self.repeat);
        timed(&mut self.spent.promote, || {
            settle_promotion(s, item, link, notes, trial, repeat)
        });
    }

    /// The next update lands, its reply is lost, and the remote refuses the
    /// next reads.
    fn partition(&mut self) {
        self.link.partition_on_send = Some(PARTITION_READS);
        self.notes.push(format!(
            "partition: update {} lands, its reply is lost, the next {PARTITION_READS} remote reads fail",
            self.promotions
        ));
    }

    /// Faults triggered by progress: the external push and the restart.
    fn faults(&mut self) {
        let landed = self
            .items
            .iter()
            .filter(|i| matches!(i.stage, Stage::Integrated))
            .count();
        if self.trial.fault == Fault::StaleRef && landed >= 1 && self.external.is_none() {
            self.external = Some(push_external(&self.s));
            self.notes
                .push("stale-ref: external commit pushed to the remote".into());
        }
        if self.trial.fault == Fault::Restart && landed >= 2 && !self.restarted {
            let executing: Vec<JobId> = self
                .s
                .coordinator()
                .jobs()
                .filter(|j| matches!(j.phase, JobPhase::Executing(_)))
                .map(|j| j.id)
                .collect();
            if !executing.is_empty() {
                self.checks.interrupted = executing;
                self.restart();
            }
        }
    }

    /// Restart the process with validations in flight; the pool keeps tasks
    /// in memory only, so they are submitted again and find their jobs.
    fn restart(&mut self) {
        self.restarted = true;
        self.checks.replay_before = Some(jobs_of(&self.s.coordinator()));
        self.s.restart();
        self.checks.replay_after = Some(jobs_of(&self.s.coordinator()));
        let mut in_flight = 0;
        for item in &self.items {
            if let Stage::Validating {
                validation, job, ..
            } = &item.stage
            {
                let again = self.s.submit(validation, &item.tx);
                assert_eq!(&again, job, "resubmitting finds the same job");
                in_flight += 1;
            }
        }
        self.notes.push(format!(
            "restart: {} attempts executing, {in_flight} validations resubmitted",
            self.checks.interrupted.len()
        ));
    }

    fn finish(self, makespan: Duration, started: Instant) -> TrialRun {
        finish(self, makespan, started)
    }
}

/// Host time Converge spent outside the checks, by activity.
#[derive(Clone, Debug, Default)]
pub struct Spent {
    /// Import, define, plan, materialize and bind (per validation).
    pub prepare: Duration,
    /// Pool steps: admission, dispatch, settlement and recording.
    pub pool: Duration,
    /// Gate, grant, approval, intent, compare-and-swap, read-back and recording.
    pub promote: Duration,
}

fn timed<T>(slot: &mut Duration, f: impl FnOnce() -> T) -> T {
    let t = Instant::now();
    let out = f();
    *slot += t.elapsed();
    out
}

#[derive(Default)]
struct Checks {
    replay_before: Option<Vec<(JobId, JobPhase)>>,
    replay_after: Option<Vec<(JobId, JobPhase)>>,
    /// Jobs executing when the process restarted.
    interrupted: Vec<JobId>,
    /// Every lease handed out, every expiry and every discarded result, in
    /// step order.
    dispatched: Vec<Lease>,
    expired: Vec<JobId>,
    discarded: Vec<Lease>,
}

impl Checks {
    fn observe(&mut self, p: Progress) {
        self.dispatched.extend(p.dispatched);
        self.expired.extend(p.expired);
        self.discarded
            .extend(p.settled.into_iter().filter_map(|s| match s {
                Settled::Discarded { lease } => Some(lease),
                _ => None,
            }));
    }

    /// The injected lost lease: `worker-1`'s first lease expired, its job
    /// got a later attempt, and that first attempt's late result was
    /// discarded.
    fn lost_lease(&self) -> Option<(Lease, u8)> {
        let held = self
            .dispatched
            .iter()
            .find(|l| l.worker.as_str() == "worker-1")?;
        let retried = self
            .dispatched
            .iter()
            .filter(|l| l.job == held.job && l.attempt > held.attempt)
            .map(|l| l.attempt)
            .max()?;
        let ok = self.expired.contains(&held.job) && self.discarded.contains(held);
        ok.then(|| (held.clone(), retried))
    }
}

fn scaled(trial: Trial, workload_s: i64) -> Duration {
    Duration::from_micros(u64::try_from(workload_s).unwrap_or(0) * trial.us_per_s)
}

fn median_cost(planned: &[Planned]) -> i64 {
    let mut costs: Vec<i64> = planned.iter().map(|p| p.gate_cost_s).collect();
    costs.sort_unstable();
    costs.get(costs.len() / 2).copied().unwrap_or(0)
}

/// The change's check: its own content is in the candidate, then it runs for
/// its scaled gate cost.
fn requirements(s: &Slice, item: &Item, trial: Trial) -> Requirements {
    let cost = scaled(trial, item.planned.gate_cost_s);
    let path = &item.paths()[0];
    let script = format!(
        "grep -q '^change {} ' '{path}' && sleep {}.{:06}",
        item.planned.index,
        cost.as_secs(),
        cost.subsec_micros()
    );
    let timeout = cost * 2 + Duration::from_secs(5);
    let probe = Check::new(
        "probe",
        &["sh", "-c", "echo tool 1.0"],
        Duration::from_secs(5),
    )
    .expect("probe");
    Requirements {
        toolchain: Toolchain::new(probe, "tool 1.0").expect("toolchain"),
        tools: Vec::new(),
        // The gate check runs no Cargo; the target directory is only keyed.
        environment: s.environment(&s.base()),
        policy: CheckPolicy::new("matrix", "1").expect("policy"),
        scope: Scope::Full,
        checks: vec![Check::new(GATE, &["sh", "-c", &script], timeout).expect("check")],
        max_log_bytes: 4096,
    }
}

/// The agent commits its change on the branch as it stands now.
fn commit(s: &Slice, item: &mut Item) -> PublishedChange {
    let content = item.content();
    let files: Vec<(String, String)> = item
        .paths()
        .into_iter()
        .map(|p| (p, content.clone()))
        .collect();
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, c)| (p.as_str(), c.as_str()))
        .collect();
    s.publish(&refs).1
}

/// Define the item's transaction on the current head and plan it; when its
/// change no longer applies there, its agent rebases (a new commit) first.
fn define_on_head(s: &Slice, item: &mut Item, repeat: bool) -> continuum_planner::Proposal {
    let change = match item.change.clone() {
        Some(c) => c,
        None => {
            let c = commit(s, item);
            if repeat {
                assert_eq!(commit(s, item).id(), c.id(), "same commit, same change");
            }
            c
        }
    };
    let v = define(s, item, &change, repeat);
    let plan = s.plan(&[(&item.tx, v)]);
    if let Some(p) = plan.proposals.into_iter().next() {
        item.change = Some(change);
        return p;
    }
    let conflicted = plan
        .blocked
        .iter()
        .any(|b| matches!(b.block, Block::Conflict { .. }));
    assert!(
        conflicted,
        "only a conflict blocks a change defined on the head: {:?}",
        plan.blocked
    );
    item.rev += 1;
    item.rebases += 1;
    let rebased = commit(s, item);
    let v = define(s, item, &rebased, repeat);
    let plan = s.plan(&[(&item.tx, v)]);
    item.change = Some(rebased);
    plan.proposals
        .into_iter()
        .next()
        .expect("a rebased change applies on the head")
}

fn define(s: &Slice, item: &Item, change: &PublishedChange, repeat: bool) -> Version {
    s.define_delivered(&item.tx, &[change], &[GATE], if repeat { 2 } else { 1 })
}

/// Validate the item on the current head (first arrival or stale base).
fn revalidate(s: &mut Slice, item: &mut Item, trial: Trial, repeat: bool) {
    let proposal = define_on_head(s, item, repeat);
    let requirements = requirements(s, item, trial);
    let validation = s.validation_with(&proposal, &item.actor, requirements);
    let submitted = now_ms();
    let job = s.submit(&validation, &item.tx);
    if repeat {
        assert_eq!(
            s.submit(&validation, &item.tx),
            job,
            "same inputs, same job"
        );
    }
    if !item.jobs.contains(&job) {
        item.jobs.push(job);
    }
    item.stage = Stage::Validating {
        validation: Box::new(validation),
        rev: item.rev,
        job,
        submitted,
    };
}

fn now_ms() -> u64 {
    use continuum_coordinator::Clock as _;
    SystemClock.now().0
}

/// The validated candidate's parent is the head Converge sees.
fn item_on_head(s: &Slice, item: &Item) -> bool {
    let Stage::Validating { validation, .. } = &item.stage else {
        return false;
    };
    validation.inputs.base() == &s.base()
}

/// The earliest-arrived verified change validated on the current head.
fn next_ready(s: &Slice, items: &[Item]) -> Option<usize> {
    items.iter().position(|i| match &i.stage {
        Stage::Validating { job, .. } => {
            matches!(
                s.pool.coordinator().job(job).expect("job").phase,
                JobPhase::Verified { .. }
            ) && item_on_head(s, i)
        }
        _ => false,
    })
}

/// Gate, authorize independently and record the intent.
fn start_promotion(s: &mut Slice, item: &mut Item) {
    let Stage::Validating {
        validation,
        rev,
        job,
        submitted,
    } = item.stage.clone()
    else {
        return;
    };
    let evidence = s
        .evidence()
        .reusable(&s.journal, &validation.inputs)
        .expect("store")
        .expect("passing evidence");
    let target = s.target(&validation);
    let grant = s.issue(&target, &item.actor);
    s.approve(REVIEWER, &grant, &evidence).expect("approve");
    let (op, permit) = s
        .prepare(&item.actor, target, grant, &validation, Some(&evidence))
        .expect("prepare");
    item.landed = Some(landed_times(s, &job, submitted));
    item.stage = Stage::Promoting(Box::new(Promoting {
        validation: *validation,
        rev,
        job,
        op,
        permit,
    }));
}

/// Queue wait and execution of `job`'s passing attempt, from the admission log.
fn landed_times(s: &Slice, job: &JobId, submitted: u64) -> (u64, u64) {
    let mine: Vec<Record> = records(&s.journal)
        .expect("records")
        .into_iter()
        .filter(|r| r.job == *job)
        .collect();
    let admitted = mine
        .iter()
        .rev()
        .find(|r| matches!(r.scheduled, Scheduled::Admitted { .. }))
        .map_or(submitted, |r| r.at.0);
    let released = mine
        .iter()
        .find(|r| matches!(r.scheduled, Scheduled::Released(Ending::Passed)))
        .map_or(admitted, |r| r.at.0);
    (
        admitted.saturating_sub(submitted),
        released.saturating_sub(admitted),
    )
}

/// Send, or resolve, the item's promotion.
fn settle_promotion(
    s: &mut Slice,
    item: &mut Item,
    link: &mut Link,
    notes: &mut Vec<String>,
    trial: Trial,
    repeat: bool,
) {
    let Stage::Promoting(p) = item.stage.clone() else {
        return;
    };
    let Promoting {
        rev,
        job,
        op,
        permit,
        ..
    } = *p;
    let phase = s.promotions.get(&op).expect("operation").phase.clone();
    let phase = match phase {
        Phase::Prepared | Phase::RetryEligible { .. } => {
            match s.promote(&item.actor, &permit, link, &op) {
                Ok(p) => p,
                Err(PromotionError::Remote(_)) => return,
                Err(e) => panic!("promote: {e:?}"),
            }
        }
        Phase::Attempted { .. } | Phase::OutcomeUnknown { .. } => {
            let mut objects = continuum_git::GitCli::open(&s.repo.dir()).expect("open");
            let recovered = s
                .promotions
                .recover(&mut s.journal, link, &mut objects)
                .expect("recover");
            match recovered
                .iter()
                .find(|r| r.id == op)
                .map(|r| r.disposition.clone())
            {
                Some(Disposition::Settled(p)) => {
                    notes.push(format!(
                        "recovered {} as {p:?} from the remote, nothing resent",
                        short(&op)
                    ));
                    p
                }
                Some(Disposition::Resume { .. }) => return,
                Some(Disposition::Blocked(_)) | None => return,
            }
        }
        p => p,
    };
    match phase {
        Phase::Confirmed => {
            if repeat {
                let again = s.promote(&item.actor, &permit, link, &op);
                assert!(again.is_err(), "a confirmed operation is never sent again");
            }
            s.follow_remote();
            assert_eq!(integrate(s, &job, &op), Outcome::Committed);
            if repeat {
                assert_eq!(integrate(s, &job, &op), Outcome::Duplicate, "recorded once");
            }
            item.integrated = Some(Instant::now());
            item.admitted_rev = Some(rev);
            item.stage = Stage::Integrated;
        }
        Phase::Diverged { observed } => {
            notes.push(format!(
                "{} diverged: remote at {}; followed it and revalidated",
                item.tx,
                observed
                    .as_ref()
                    .map_or("none".into(), |o| continuum_git::hex(o)[..12].to_owned())
            ));
            s.follow_remote();
            revalidate(s, item, trial, repeat);
        }
        Phase::OutcomeUnknown { .. }
        | Phase::Attempted { .. }
        | Phase::Prepared
        | Phase::RetryEligible { .. } => {}
        other => panic!("promotion ended {other:?}"),
    }
}

fn integrate(s: &mut Slice, job: &JobId, op: &OperationId) -> Outcome {
    let mut coordinator =
        Coordinator::load(&s.journal, Box::new(SystemClock)).expect("coordinator");
    coordinator
        .integrated(
            &mut s.journal,
            *job,
            Name::new(op.to_string()).expect("name"),
        )
        .expect("integrated")
}

/// Someone outside Converge pushes a commit onto the remote branch.
fn push_external(s: &Slice) -> GitObjectId {
    let head = continuum_git::hex(&s.remote_main());
    let commit = s.repo.commit(
        Some(&head),
        &[support::put(
            "100644",
            "EXTERNAL.md",
            b"pushed outside Converge\n",
        )],
    );
    let remote = s.remote_dir.to_str().expect("utf-8 path").to_owned();
    s.repo.git(
        &[
            "push",
            "--quiet",
            &remote,
            &format!("{commit}:refs/heads/main"),
        ],
        b"",
    );
    s.repo.oid(&commit)
}

fn coordinator_phase(s: &Slice, job: &JobId) -> JobPhase {
    s.coordinator().job(job).expect("job").phase.clone()
}

fn jobs_of(c: &Coordinator) -> Vec<(JobId, JobPhase)> {
    c.jobs().map(|j| (j.id, j.phase.clone())).collect()
}

fn short(op: &OperationId) -> String {
    op.hex()[..12].to_owned()
}

/// The estimate: integrations in arrival order, each validated on the head
/// as soon as the previous one landed, with no overhead.
pub fn estimate(planned: &[Planned]) -> (Vec<i64>, Vec<i64>) {
    let mut done = 0i64;
    let mut latency = Vec::new();
    let mut queue = Vec::new();
    for p in planned {
        let start = done.max(p.arrival_s);
        done = start + p.gate_cost_s;
        queue.push(start - p.arrival_s);
        latency.push(done - p.arrival_s);
    }
    (latency, queue)
}

/// Measure the finished trial and check its correctness.
fn finish(d: Driver, makespan: Duration, started: Instant) -> TrialRun {
    let Driver {
        bench,
        trial,
        mut s,
        items,
        link,
        external,
        checks,
        notes,
        spent,
        ..
    } = d;
    let to_s = |us: u128| i64::try_from(us / u128::from(trial.us_per_s)).unwrap_or(i64::MAX);
    let ms_to_s = |ms: u64| to_s(u128::from(ms) * 1000);
    let latency: Vec<i64> = items
        .iter()
        .map(|i| {
            to_s((i.integrated.expect("integrated") - i.arrived.expect("arrived")).as_micros())
        })
        .collect();
    let queue: Vec<i64> = items
        .iter()
        .map(|i| ms_to_s(i.landed.expect("landed").0))
        .collect();
    let execution: Vec<i64> = items
        .iter()
        .map(|i| ms_to_s(i.landed.expect("landed").1))
        .collect();
    let planned = &bench.matched.get(trial.shape).changes;
    let (estimated_latency, estimated_queue) = estimate(planned);

    let log = s.admissions();
    let mut endings = BTreeMap::new();
    let mut open: BTreeMap<JobId, u64> = BTreeMap::new();
    let mut busy_ms = 0u64;
    let mut deferrals = 0;
    for r in &log {
        match &r.scheduled {
            Scheduled::Admitted { .. } => {
                open.insert(r.job, r.at.0);
            }
            Scheduled::Released(e) => {
                *endings.entry(format!("{e:?}").to_lowercase()).or_insert(0) += 1;
                if let Some(at) = open.remove(&r.job) {
                    busy_ms += r.at.0.saturating_sub(at);
                }
            }
            Scheduled::Deferred { .. } => deferrals += 1,
            Scheduled::Blocked { .. } => {}
        }
    }
    let mut passes: BTreeMap<JobId, usize> = BTreeMap::new();
    for r in &log {
        if matches!(r.scheduled, Scheduled::Released(Ending::Passed)) {
            *passes.entry(r.job).or_insert(0) += 1;
        }
    }
    let span_ms = u64::try_from(makespan.as_millis())
        .unwrap_or(u64::MAX)
        .max(1);
    let utilization_pct = i64::try_from(busy_ms * 100 / (span_ms * u64::from(SLOTS))).unwrap_or(0);

    // Correctness, read from Git and the journal.
    let mut correctness = Vec::new();
    let head = s.remote_main();
    let head_hex = continuum_git::hex(&head);
    let integrated = items.iter().filter(|i| i.integrated.is_some()).count();
    correctness.push((
        "every change integrated".to_owned(),
        integrated == items.len(),
    ));
    let chain = s
        .repo
        .git(&["rev-list", "--first-parent", "--count", &head_hex], b"");
    let expected_chain = 1 + items.len() + usize::from(external.is_some());
    correctness.push((
        format!("main gained exactly one commit per integration ({expected_chain} on the chain)"),
        chain.trim() == expected_chain.to_string(),
    ));
    correctness.push((
        "one update sent per integration (none resent)".to_owned(),
        link.sent == items.len(),
    ));
    let mut contents_ok = true;
    let last_writer = last_writers(&items);
    for (path, content) in &last_writer {
        let shown = s.repo.git(&["show", &format!("{head_hex}:{path}")], b"");
        contents_ok &= shown == content.trim_end_matches('\n') || shown == *content;
    }
    correctness.push((
        "main holds each path's last integrated content".to_owned(),
        contents_ok,
    ));
    correctness.push((
        REPLAY_CHECK.to_owned(),
        replays_workload(
            &s.repo,
            &head_hex,
            planned,
            &admitted(&items),
            external.as_ref().map(continuum_git::hex).as_deref(),
        ),
    ));
    if let Some(ext) = &external {
        let ok = support::run(
            &s.repo.dir(),
            &[
                "merge-base",
                "--is-ancestor",
                &continuum_git::hex(ext),
                &head_hex,
            ],
            b"",
            None,
        )
        .is_ok();
        correctness.push((
            "the external commit was kept, not overwritten".to_owned(),
            ok,
        ));
    }
    let coordinator = s.coordinator();
    let jobs_live = jobs_of(&coordinator);
    let integrated_jobs = coordinator
        .jobs()
        .filter(|j| matches!(j.phase, JobPhase::Integrated { .. }))
        .count();
    correctness.push((
        "one integrated job per change".to_owned(),
        integrated_jobs == items.len(),
    ));
    correctness.push((
        "no inputs validated twice (one passing run per job)".to_owned(),
        passes.values().all(|n| *n == 1),
    ));
    match trial.fault {
        Fault::Restart => correctness.push((
            "the restart interrupted executing attempts, and each was run again after it expired and verified".to_owned(),
            !checks.interrupted.is_empty()
                && checks.interrupted.iter().all(|j| {
                    checks.expired.contains(j)
                        && matches!(
                            coordinator_phase(&s, j),
                            JobPhase::Verified { .. } | JobPhase::Integrated { .. }
                        )
                }),
        )),
        Fault::LostLease => correctness.push((
            "worker-1's lease expired, its job ran again and the late result was discarded".to_owned(),
            checks.lost_lease().is_some_and(|(held, _)| {
                matches!(
                    coordinator_phase(&s, &held.job),
                    JobPhase::Verified { .. } | JobPhase::Integrated { .. }
                )
            }),
        )),
        Fault::Partition => correctness.push((
            "recovery met the unreadable remote after the send, then confirmed without resending".to_owned(),
            link.unreadable > 0
                && link.sent == items.len()
                && notes.iter().any(|n| n.starts_with("recovered")),
        )),
        _ => {}
    }
    if let (Some(before), Some(after)) = (&checks.replay_before, &checks.replay_after) {
        correctness.push(("restart rebuilt the same jobs".to_owned(), before == after));
    }
    let ops_live: Vec<_> = s.promotions.pending().map(|o| o.id).collect();
    s.restart();
    correctness.push((
        "replay after the run equals the live jobs".to_owned(),
        jobs_of(&s.coordinator()) == jobs_live,
    ));
    correctness.push((
        "no promotion left unfinished".to_owned(),
        ops_live.is_empty(),
    ));
    let rejected = s.coordinator().rejected().len()
        + s.promotions.rejected().len()
        + s.evidence().rejected().len();
    correctness.push((
        "no journal event rejected on replay".to_owned(),
        rejected == 0,
    ));
    correctness.push(("journal verifies".to_owned(), s.journal.verify().is_ok()));

    let max_queue = queue.iter().copied().max().unwrap_or(0);
    TrialRun {
        trial,
        changes: items.len(),
        integrations: integrated,
        updates_sent: link.sent,
        latency,
        queue,
        execution,
        estimated_latency,
        estimated_queue,
        gate_costs: planned.iter().map(|p| p.gate_cost_s).collect(),
        validations: items.iter().map(|i| i.jobs.len() as i64).collect(),
        rebases: items.iter().map(|i| i64::from(i.rebases)).collect(),
        endings,
        utilization_pct,
        max_queue,
        deferrals,
        correctness,
        notes,
        spent,
        makespan,
        wall: started.elapsed(),
    }
}

/// The check [`replays_workload`] makes, as reported.
const REPLAY_CHECK: &str = "main replays the frozen workload: one commit per change in landing order, writing exactly its paths and its admitted revision's bytes";

/// Each integrated change and the revision admitted for it, in landing order.
fn admitted(items: &[Item]) -> Vec<(u32, u32)> {
    let mut landed: Vec<&Item> = items.iter().filter(|i| i.integrated.is_some()).collect();
    landed.sort_by_key(|i| i.integrated);
    landed
        .iter()
        .filter_map(|i| Some((i.planned.index, i.admitted_rev?)))
        .collect()
}

/// Whether `head`'s first-parent chain, read from Git alone, is a serial
/// replay of the frozen workload. `admitted` gives each change's index and
/// admitted revision in landing order and must hold every change once. After
/// the root and leaving out `external`, commit k must write exactly the k-th
/// change's paths with exactly the bytes of that revision, and nothing else.
pub fn replays_workload(
    repo: &support::Repo,
    head: &str,
    workload: &[Planned],
    admitted: &[(u32, u32)],
    external: Option<&str>,
) -> bool {
    let mut left: BTreeMap<u32, &Planned> = workload.iter().map(|c| (c.index, c)).collect();
    let mut expected = Vec::new();
    for (index, rev) in admitted {
        let Some(change) = left.remove(index) else {
            return false;
        };
        let blob = repo.git(
            &["hash-object", "--no-filters", "--stdin"],
            content(*index, *rev).as_bytes(),
        );
        let entry = format!("100644 {blob}");
        let files: BTreeMap<String, String> = written(change)
            .into_iter()
            .map(|path| (path, entry.clone()))
            .collect();
        expected.push(files);
    }
    left.is_empty() && steps(repo, head, external).is_some_and(|steps| steps == expected)
}

/// What each first-parent commit after the root wrote, `external` left out:
/// path to mode and blob. `None` when a commit removes a path.
fn steps(
    repo: &support::Repo,
    head: &str,
    external: Option<&str>,
) -> Option<Vec<BTreeMap<String, String>>> {
    let chain = repo.git(&["rev-list", "--first-parent", "--reverse", head], b"");
    let mut commits = chain.lines();
    let mut before = tree(repo, commits.next()?);
    let mut steps = Vec::new();
    for commit in commits {
        let after = tree(repo, commit);
        if external != Some(commit) {
            if before.keys().any(|path| !after.contains_key(path)) {
                return None;
            }
            steps.push(
                after
                    .iter()
                    .filter(|(path, entry)| before.get(*path) != Some(*entry))
                    .map(|(path, entry)| (path.clone(), entry.clone()))
                    .collect(),
            );
        }
        before = after;
    }
    Some(steps)
}

/// Every path in a commit's tree with its mode and blob id.
fn tree(repo: &support::Repo, commit: &str) -> BTreeMap<String, String> {
    repo.git(
        &[
            "ls-tree",
            "-r",
            "-z",
            "--format=%(objectmode) %(objectname)%x09%(path)",
            commit,
        ],
        b"",
    )
    .split('\0')
    .filter_map(|e| e.split_once('\t'))
    .map(|(entry, path)| (path.to_owned(), entry.to_owned()))
    .collect()
}

/// Each path's content from the change integrated last that wrote it.
fn last_writers(items: &[Item]) -> BTreeMap<String, String> {
    let mut order: Vec<&Item> = items.iter().filter(|i| i.integrated.is_some()).collect();
    order.sort_by_key(|i| i.integrated);
    let mut out = BTreeMap::new();
    for item in order {
        for path in item.paths() {
            out.insert(path, item.content());
        }
    }
    out
}

/// Nearest-rank percentile, as the comparator computes p50 and p90.
pub fn pct(values: &[i64], p: usize) -> Option<i64> {
    let mut v = values.to_vec();
    v.sort_unstable();
    let i = (p * v.len()).div_ceil(100).max(1);
    v.get(i - 1).copied()
}

/// The trial as a continuum-bench series under its pinned conditions.
pub fn series(bench: &Bench, o: &TrialRun, environment: &BTreeMap<String, String>) -> Series {
    let observed = |name: &str, unit: Unit| MetricId {
        name: name.into(),
        unit,
        provenance: Provenance::Observed,
    };
    let estimated = |name: &str, unit: Unit| MetricId {
        name: name.into(),
        unit,
        provenance: Provenance::Estimated {
            method: MODEL.into(),
        },
    };
    let d = |v: &[i64]| Distribution::of(v.to_vec(), 0, BTreeMap::new());
    let metrics = BTreeMap::from([
        (
            observed("integration_latency", Unit::Seconds),
            d(&o.latency),
        ),
        (observed("ci_queue", Unit::Seconds), d(&o.queue)),
        (observed("ci_execution", Unit::Seconds), d(&o.execution)),
        (
            observed("validations_per_change", Unit::Count),
            d(&o.validations),
        ),
        (observed("agent_rebases", Unit::Count), d(&o.rebases)),
        (
            estimated("integration_latency", Unit::Seconds),
            d(&o.estimated_latency),
        ),
        (estimated("ci_queue", Unit::Seconds), d(&o.estimated_queue)),
        (estimated("ci_execution", Unit::Seconds), d(&o.gate_costs)),
    ]);
    let mut env = environment.clone();
    env.insert(
        "time_scale".into(),
        format!("1 workload s = {} us", o.trial.us_per_s),
    );
    Series {
        label: format!(
            "m5-matrix {} {}",
            o.trial.shape.name(),
            o.trial.fault.name()
        ),
        conditions: Conditions {
            cohort: bench.frozen.cohort(),
            workload: Some(bench.matched.pin(o.trial.shape)),
            policy: BTreeMap::from([
                ("integration".into(), POLICY.into()),
                ("fault".into(), o.trial.fault.name().into()),
                ("slots".into(), SLOTS.to_string()),
                ("max_attempts".into(), ATTEMPTS.to_string()),
            ]),
            environment: env,
            commands: vec![command(bench, o.trial.us_per_s)],
        },
        metrics,
    }
}

pub fn command(bench: &Bench, us_per_s: u64) -> String {
    let s = bench.matched.spec;
    format!(
        "cargo run --locked --release -p continuum-slice --example m5_matrix -- {} {} {} {us_per_s}",
        s.seed, s.changes, s.shared_paths
    )
}

/// The commit this source was checked out at, `-dirty` when tracked files
/// differ from it: what a pinned run was produced by.
pub fn source_commit() -> String {
    std::process::Command::new("git")
        .args([
            "describe",
            "--always",
            "--abbrev=40",
            "--exclude=*",
            "--dirty",
        ])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map_or("unknown".into(), |o| {
            String::from_utf8_lossy(&o.stdout).trim().to_owned()
        })
}

/// The host, as far as the run can tell.
pub fn environment() -> BTreeMap<String, String> {
    let git = std::process::Command::new("git")
        .arg("--version")
        .output()
        .ok()
        .map_or("unknown".into(), |o| {
            String::from_utf8_lossy(&o.stdout).trim().to_owned()
        });
    let cpus = std::thread::available_parallelism().map_or(0, |n| n.get());
    BTreeMap::from([
        (
            "host".into(),
            format!(
                "{} {}, {cpus} CPUs",
                std::env::consts::OS,
                std::env::consts::ARCH
            ),
        ),
        ("workers".into(), "2 local threads, one process".into()),
        ("git".into(), git),
        (
            "build".into(),
            if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            }
            .into(),
        ),
    ])
}

pub fn pin_text(p: &Pin) -> String {
    format!("{} sha256 {}", p.id, &p.sha256[..16])
}
