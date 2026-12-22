//! The local pool over a real journal, real candidate worktrees and real
//! processes. Test workers wrap `LocalWorker` to hang, crash, tamper or lie.
#[path = "../../continuum-validation/tests/common/mod.rs"]
mod common;

use common::*;
use continuum_coordinator::{
    AttemptEnd, Clock, Coordinator, CoordinatorError, JobId, Millis, Name, Outcome, Phase, Refusal,
};
use continuum_journal::{ArtifactId, Journal};
use continuum_scheduler::{Class, Deferral, Error as SchedulerError};
use continuum_validation::{Check, EvidenceStore, Inputs};
use continuum_worker::{
    Admission, Assignment, Capabilities, Config, Ending, LocalWorker, Lock, Policy, Pool,
    PoolError, Priority, Progress, Resources, Scheduled, Settled, Task, Worker, WorkerError,
    WorkerReport, Workstream, records,
};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

const CAPS: Capabilities = Capabilities {
    max_checks: 8,
    max_process: Duration::from_secs(60),
    max_log_bytes: 1 << 20,
};
const BUDGET: Resources = Resources {
    cpu_millis: 64_000,
    memory_mib: 1 << 20,
    disk_mib: 1 << 20,
    slots: 16,
};
const POLICY: Policy = Policy {
    validation: BUDGET,
    development: BUDGET,
    aging_step_ms: 60_000,
    starvation_ms: u64::MAX,
    workstream_slots: 16,
    max_waiting: 64,
};
const CONFIG: Config = Config {
    max_attempts: 3,
    allowance: Duration::from_secs(30),
    policy: POLICY,
};
/// Test clock start, in ms. Leases only run out when a test moves the clock.
const T0: u64 = 1_000_000;

#[derive(Clone)]
struct ManualClock(Arc<AtomicU64>);

impl Clock for ManualClock {
    fn now(&self) -> Millis {
        Millis(self.0.load(Ordering::SeqCst))
    }
}

struct Bench {
    fx: Fixture,
    clock: Arc<AtomicU64>,
}

impl Bench {
    fn new() -> Self {
        Self {
            fx: Fixture::new(),
            clock: Arc::new(AtomicU64::new(T0)),
        }
    }

    /// A task for `closure`, bound to its exact candidate.
    fn task(&self, closure: continuum_closure::Closure, checks: Vec<Check>) -> Task {
        let worktree = self.fx.prepare(&closure);
        let application = applied(&closure, &worktree, "agent:a");
        let inputs = bind(&application, &worktree, requirements(checks));
        worktree.remove().expect("remove");
        Task { closure, inputs }
    }

    fn group(&self, checks: Vec<Check>) -> Task {
        self.task(self.fx.group(), checks)
    }

    fn single(&self) -> Task {
        let closure = self.fx.closure(&self.fx.main, &[&self.fx.a]);
        self.task(closure, vec![sh("build", "grep -q a1 a.txt")])
    }

    fn scratch(&self) -> PathBuf {
        self.fx.repo.root.join("pool")
    }

    fn journal(&self) -> Journal {
        Journal::open(self.fx.repo.root.join("journal"))
            .expect("journal")
            .0
    }

    fn pool(&self, journal: &Journal, workers: Vec<Arc<dyn Worker>>, config: Config) -> Pool {
        let coordinator = self.coordinator(journal);
        Pool::new(journal, coordinator, workers, &self.scratch(), config).expect("pool")
    }

    fn coordinator(&self, journal: &Journal) -> Coordinator {
        Coordinator::load(journal, Box::new(ManualClock(Arc::clone(&self.clock)))).expect("load")
    }

    fn local(&self, name: &str, caps: Capabilities) -> LocalWorker {
        LocalWorker::new(worker_name(name), &self.fx.repo.dir(), caps)
    }

    fn worker(&self, name: &str, mode: Mode) -> Arc<dyn Worker> {
        Arc::new(TestWorker {
            inner: self.local(name, CAPS),
            mode,
        })
    }

    fn advance(&self, ms: u64) {
        self.clock.fetch_add(ms, Ordering::SeqCst);
    }

    /// Workspaces under the pool's scratch directory.
    fn workspaces(&self) -> usize {
        std::fs::read_dir(self.scratch())
            .map(|d| d.filter_map(Result::ok).count())
            .unwrap_or(0)
    }
}

/// One slot in the test workstream.
fn slot() -> Admission {
    Admission::slot(Workstream::new("card-1900").expect("workstream"))
}

/// A config whose validation budget has `slots` worker slots.
fn slots(slots: u32) -> Config {
    Config {
        policy: Policy {
            validation: Resources { slots, ..BUDGET },
            ..POLICY
        },
        ..CONFIG
    }
}

/// The reservation releases journaled for `job`, in order.
fn endings(journal: &Journal, job: &JobId) -> Vec<Ending> {
    records(journal)
        .expect("records")
        .into_iter()
        .filter(|r| r.job == *job)
        .filter_map(|r| match r.scheduled {
            Scheduled::Released(ending) => Some(ending),
            _ => None,
        })
        .collect()
}

/// Jobs in the order the scheduler admitted them, from the journal.
fn admitted(journal: &Journal) -> Vec<JobId> {
    records(journal)
        .expect("records")
        .into_iter()
        .filter(|r| matches!(r.scheduled, Scheduled::Admitted { .. }))
        .map(|r| r.job)
        .collect()
}

/// Every reservation is back: the pool's validation budget is whole.
fn released(pool: &Pool) -> bool {
    pool.scheduler().free(Class::Validation) == pool.scheduler().policy().validation
}

fn worker_name(text: &str) -> Name {
    Name::new(text).expect("name")
}

enum Mode {
    Real,
    /// Panic on the first run, then behave.
    PanicOnce(AtomicBool),
    /// Ignore cancel and wait until released, then run for real: an
    /// unresponsive worker whose result arrives late.
    Hold(Arc<AtomicBool>),
    /// Rewrite a stored log after the run.
    Tamper,
    /// Run other inputs on the same candidate and return that evidence.
    Foreign(Box<Inputs>),
}

struct TestWorker {
    inner: LocalWorker,
    mode: Mode,
}

impl Worker for TestWorker {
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
        match &self.mode {
            Mode::Real => self.inner.execute(assignment, cancel),
            Mode::PanicOnce(done) => {
                if !done.swap(true, Ordering::SeqCst) {
                    panic!("test worker crash");
                }
                self.inner.execute(assignment, cancel)
            }
            Mode::Hold(release) => {
                while !release.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                self.inner.execute(assignment, &AtomicBool::new(false))
            }
            Mode::Tamper => {
                let evidence = self.inner.execute(assignment, cancel)?;
                let log = stored_log(&assignment.logs).expect("a stored log");
                std::fs::remove_file(&log).expect("unlink");
                std::fs::write(&log, b"tampered\n").expect("rewrite");
                Ok(evidence)
            }
            Mode::Foreign(inputs) => {
                let mut other = assignment.clone();
                other.task = Arc::new(Task {
                    closure: assignment.task.closure.clone(),
                    inputs: (**inputs).clone(),
                });
                self.inner.execute(&other, cancel)
            }
        }
    }
}

/// The first published log file under an artifact directory.
fn stored_log(dir: &Path) -> Option<PathBuf> {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).ok()?.filter_map(Result::ok) {
            let path = entry.path();
            if path.file_name().is_some_and(|n| n == "staging") {
                continue;
            }
            if path.is_dir() {
                stack.push(path);
            } else {
                return Some(path);
            }
        }
    }
    None
}

/// Step until `done` holds, collecting what was settled.
fn drive(pool: &mut Pool, journal: &mut Journal, done: impl Fn(&Pool) -> bool) -> Vec<Settled> {
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut settled = Vec::new();
    loop {
        let progress: Progress = pool.step(journal).expect("step");
        settled.extend(progress.settled);
        if done(pool) {
            return settled;
        }
        assert!(Instant::now() < deadline, "pool did not settle");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn phase(pool: &Pool, id: &JobId) -> Phase {
    pool.coordinator().job(id).expect("job").phase.clone()
}

fn finished(id: JobId) -> impl Fn(&Pool) -> bool {
    move |pool| pool.busy() == 0 && phase(pool, &id).is_terminal()
}

fn verified(pool: &Pool, id: &JobId) -> bool {
    matches!(phase(pool, id), Phase::Verified { .. })
}

fn report_of(journal: &Journal, artifact: &ArtifactId) -> WorkerReport {
    let bytes = journal
        .artifacts()
        .get(artifact)
        .expect("read")
        .expect("stored");
    WorkerReport::decode(&bytes).expect("report")
}

fn evidence_of(pool: &Pool, id: &JobId) -> ArtifactId {
    match phase(pool, id) {
        Phase::Verified { evidence } => evidence,
        other => panic!("not verified: {other:?}"),
    }
}

fn recorded(journal: &Journal, inputs: &Inputs) -> usize {
    EvidenceStore::load(journal)
        .expect("store")
        .recorded(journal, &inputs.key())
        .expect("recorded")
}

fn failed(reason: &str) -> AttemptEnd {
    AttemptEnd::Failed {
        reason: worker_name(reason),
    }
}

#[test]
fn two_workers_verify_two_jobs_with_exact_evidence_in_disposable_workspaces() {
    let bench = Bench::new();
    let mut journal = bench.journal();
    let workers = vec![
        bench.worker("local/0", Mode::Real),
        bench.worker("local/1", Mode::Real),
    ];
    let mut pool = bench.pool(&journal, workers, CONFIG);
    let group = bench.group(standard());
    let single = bench.single();
    let g = pool
        .submit(&mut journal, group.clone(), slot())
        .expect("submit");
    let s = pool
        .submit(&mut journal, single.clone(), slot())
        .expect("submit");
    // Resubmitting is the same job.
    assert_eq!(
        pool.submit(&mut journal, group.clone(), slot())
            .expect("again"),
        g
    );

    let first = pool.step(&mut journal).expect("step");
    let workers: Vec<&str> = first.dispatched.iter().map(|l| l.worker.as_str()).collect();
    assert_eq!(workers, ["local/0", "local/1"], "both run at once");
    assert_eq!(bench.workspaces(), 2, "one workspace per attempt");

    drive(&mut pool, &mut journal, |p| {
        p.busy() == 0 && verified(p, &g) && verified(p, &s)
    });
    for (id, task, worker) in [(g, &group, "local/0"), (s, &single, "local/1")] {
        let report = report_of(&journal, &evidence_of(&pool, &id));
        assert_eq!(
            report,
            WorkerReport {
                job: id,
                attempt: 1,
                worker: worker_name(worker),
                key: *task.inputs.key().digest(),
            }
        );
        let mut store = EvidenceStore::load(&journal).expect("store");
        let evidence = store
            .reusable(&journal, &task.inputs)
            .expect("read")
            .expect("recorded passing evidence");
        assert_eq!(evidence.inputs(), &task.inputs, "exact revision");
    }
    assert_eq!(bench.workspaces(), 0, "workspaces are deleted");
    assert_eq!(bench.fx.repo.worktrees(), 1, "candidate worktrees removed");
    assert_eq!(admitted(&journal), [g, s], "admitted in submission order");
    assert_eq!(endings(&journal, &g), [Ending::Passed]);
    assert_eq!(endings(&journal, &s), [Ending::Passed]);
    assert!(released(&pool));
    assert_eq!(journal.verify().expect("verify").missing, Vec::new());

    // The coordinator's state is the journal's: a reload equals it.
    let reloaded = bench.coordinator(&journal);
    assert!(pool.coordinator().jobs().eq(reloaded.jobs()));
}

#[test]
fn failing_checks_are_recorded_and_retried_until_attempts_run_out() {
    let bench = Bench::new();
    let mut journal = bench.journal();
    let config = Config {
        max_attempts: 2,
        ..CONFIG
    };
    let mut pool = bench.pool(&journal, vec![bench.worker("local/0", Mode::Real)], config);
    let task = bench.group(vec![sh("fails", "exit 3")]);
    let id = pool
        .submit(&mut journal, task.clone(), slot())
        .expect("submit");
    drive(&mut pool, &mut journal, finished(id));
    let job = pool.coordinator().job(&id).expect("job");
    assert_eq!(job.phase, Phase::Failed);
    assert_eq!(job.ended, vec![failed("checks-failed"); 2]);
    assert_eq!(recorded(&journal, &task.inputs), 2, "failures are recorded");
    assert_eq!(endings(&journal, &id), [Ending::Aborted, Ending::Failed]);
    assert!(released(&pool));
}

#[test]
fn a_check_past_its_timeout_is_killed_and_fails_the_attempt() {
    let bench = Bench::new();
    let mut journal = bench.journal();
    let config = Config {
        max_attempts: 1,
        ..CONFIG
    };
    let mut pool = bench.pool(&journal, vec![bench.worker("local/0", Mode::Real)], config);
    let slow = Check::new(
        "slow",
        &["sh", "-c", "sleep 30"],
        Duration::from_millis(300),
    )
    .expect("check");
    let task = bench.group(vec![slow]);
    let id = pool
        .submit(&mut journal, task.clone(), slot())
        .expect("submit");
    let started = Instant::now();
    drive(&mut pool, &mut journal, finished(id));
    assert!(started.elapsed() < Duration::from_secs(20), "bounded");
    let job = pool.coordinator().job(&id).expect("job");
    assert_eq!(job.ended, vec![failed("checks-failed")]);
    assert_eq!(recorded(&journal, &task.inputs), 1);
    assert_eq!(endings(&journal, &id), [Ending::Failed]);
    assert!(released(&pool));
}

#[test]
fn capabilities_decide_admission_and_assignment() {
    let bench = Bench::new();
    let mut journal = bench.journal();
    let small = Capabilities {
        max_process: Duration::from_secs(1),
        ..CAPS
    };
    let workers: Vec<Arc<dyn Worker>> = vec![
        Arc::new(bench.local("small", small)),
        Arc::new(bench.local("large", CAPS)),
    ];
    let mut pool = bench.pool(&journal, workers, CONFIG);
    let long = |secs| Check::new("build", &["true"], Duration::from_secs(secs)).expect("check");

    // Only the large worker admits a 10 s check, although the small one is first.
    let id = pool
        .submit(&mut journal, bench.group(vec![long(10)]), slot())
        .expect("submit");
    let progress = pool.step(&mut journal).expect("step");
    let workers: Vec<&str> = progress
        .dispatched
        .iter()
        .map(|l| l.worker.as_str())
        .collect();
    assert_eq!(workers, ["large"]);
    drive(&mut pool, &mut journal, |p| {
        p.busy() == 0 && verified(p, &id)
    });

    // Nothing admits these: refused and nothing written.
    let jobs = pool.coordinator().jobs().count();
    let head = journal.head();
    let too_long = bench.group(vec![long(61)]);
    let too_many = bench.group((0..9).map(|i| sh(&format!("c{i}"), "true")).collect());
    let mut too_loud = bench.group(standard());
    let mut req = requirements(standard());
    req.max_log_bytes = (1 << 20) + 1;
    let worktree = bench.fx.prepare(&too_loud.closure);
    too_loud.inputs = bind(
        &applied(&too_loud.closure, &worktree, "agent:a"),
        &worktree,
        req,
    );
    worktree.remove().expect("remove");
    for task in [too_long, too_many, too_loud] {
        assert!(matches!(
            pool.submit(&mut journal, task, slot()),
            Err(PoolError::Unserved)
        ));
    }
    let config = Config {
        allowance: Duration::from_secs(25 * 60 * 60),
        ..CONFIG
    };
    let mut other = bench.pool(&journal, vec![bench.worker("local/0", Mode::Real)], config);
    assert!(matches!(
        other.submit(&mut journal, bench.single(), slot()),
        Err(PoolError::TooLong { .. })
    ));
    pool.step(&mut journal).expect("step");
    assert_eq!(pool.coordinator().jobs().count(), jobs);
    assert_eq!(journal.head(), head, "nothing written");
}

/// Lease expiry and duplicate results: an unresponsive worker's attempt
/// expires, another worker completes the job, and the late result is discarded.
#[test]
fn an_expired_attempt_is_requeued_and_its_late_result_discarded() {
    let bench = Bench::new();
    let mut journal = bench.journal();
    let release = Arc::new(AtomicBool::new(false));
    let workers = vec![
        bench.worker("stuck", Mode::Hold(Arc::clone(&release))),
        bench.worker("local/1", Mode::Real),
    ];
    let mut pool = bench.pool(&journal, workers, CONFIG);
    let task = bench.group(standard());
    let id = pool
        .submit(&mut journal, task.clone(), slot())
        .expect("submit");
    let first = pool.step(&mut journal).expect("step");
    let lease = first.dispatched[0].clone();
    assert_eq!(lease.worker.as_str(), "stuck");

    bench.advance(lease.expires_at.0 - T0);
    let progress = pool.step(&mut journal).expect("step");
    assert_eq!(progress.expired, vec![id]);
    assert_eq!(progress.dispatched[0].worker.as_str(), "local/1");
    assert_eq!(progress.dispatched[0].attempt, 2);
    assert_eq!(
        endings(&journal, &id),
        [Ending::Aborted],
        "released at expiry"
    );
    drive(&mut pool, &mut journal, |p| verified(p, &id));
    assert!(
        released(&pool),
        "the reservation follows the lease, not the thread"
    );

    release.store(true, Ordering::SeqCst);
    let late = drive(&mut pool, &mut journal, |p| p.busy() == 0);
    assert_eq!(late, vec![Settled::Discarded { lease }]);
    let job = pool.coordinator().job(&id).expect("job");
    assert_eq!(job.ended, vec![AttemptEnd::Expired]);
    assert_eq!(report_of(&journal, &evidence_of(&pool, &id)).attempt, 2);
    assert_eq!(
        recorded(&journal, &task.inputs),
        1,
        "late result not recorded"
    );
    assert_eq!(bench.workspaces(), 0);
}

#[test]
fn cancellation_stops_the_running_check_and_discards_the_result() {
    let bench = Bench::new();
    let mut journal = bench.journal();
    let mut pool = bench.pool(&journal, vec![bench.worker("local/0", Mode::Real)], CONFIG);
    let task = bench.group(vec![sh("long", "sleep 30")]);
    let id = pool
        .submit(&mut journal, task.clone(), slot())
        .expect("submit");
    let lease = pool.step(&mut journal).expect("step").dispatched[0].clone();
    let started = Instant::now();
    pool.cancel(&mut journal, id, worker_name("operator"))
        .expect("cancel");
    let settled = drive(&mut pool, &mut journal, |p| p.busy() == 0);
    assert!(started.elapsed() < Duration::from_secs(20), "run stopped");
    assert_eq!(settled, vec![Settled::Discarded { lease }]);
    assert_eq!(phase(&pool, &id), Phase::Cancelled);
    assert_eq!(endings(&journal, &id), [Ending::Cancelled]);
    assert!(released(&pool));
    assert_eq!(recorded(&journal, &task.inputs), 0);
    assert_eq!(bench.workspaces(), 0);
}

#[test]
fn a_crashed_worker_fails_its_attempt_and_its_slot_runs_again() {
    let bench = Bench::new();
    let mut journal = bench.journal();
    let worker = bench.worker("local/0", Mode::PanicOnce(AtomicBool::new(false)));
    let mut pool = bench.pool(&journal, vec![worker], CONFIG);
    let id = pool
        .submit(&mut journal, bench.group(standard()), slot())
        .expect("submit");
    drive(&mut pool, &mut journal, |p| verified(p, &id));
    let job = pool.coordinator().job(&id).expect("job");
    assert_eq!(job.ended, vec![failed("worker-crashed")]);
    assert_eq!(job.attempts, 2);
    assert_eq!(bench.workspaces(), 0, "the crashed attempt's workspace too");
    assert_eq!(endings(&journal, &id), [Ending::Aborted, Ending::Passed]);
    assert!(released(&pool));
}

#[test]
fn a_restarted_pool_recovers_a_job_left_running() {
    let bench = Bench::new();
    let task = bench.group(standard());
    let release = Arc::new(AtomicBool::new(false));
    let (id, lease) = {
        let mut journal = bench.journal();
        let worker = bench.worker("local/0", Mode::Hold(Arc::clone(&release)));
        let mut pool = bench.pool(&journal, vec![worker], CONFIG);
        let id = pool
            .submit(&mut journal, task.clone(), slot())
            .expect("submit");
        let lease = pool.step(&mut journal).expect("step").dispatched[0].clone();
        (id, lease)
        // The pool and journal go away with the attempt still running.
    };
    assert_eq!(bench.workspaces(), 1, "left behind");

    let mut journal = bench.journal();
    let mut pool = bench.pool(&journal, vec![bench.worker("local/0", Mode::Real)], CONFIG);
    assert_eq!(bench.workspaces(), 0, "leftover workspace cleared");
    assert_eq!(phase(&pool, &id), Phase::Executing(lease.clone()));
    assert_eq!(
        pool.submit(&mut journal, task, slot()).expect("resubmit"),
        id
    );
    let progress = pool.step(&mut journal).expect("step");
    assert!(
        progress.dispatched.is_empty(),
        "the old lease is still live"
    );

    bench.advance(lease.expires_at.0 - T0);
    drive(&mut pool, &mut journal, |p| verified(p, &id));
    let job = pool.coordinator().job(&id).expect("job");
    assert_eq!(job.ended, vec![AttemptEnd::Expired]);
    assert_eq!(report_of(&journal, &evidence_of(&pool, &id)).attempt, 2);
    assert_eq!(
        admitted(&journal),
        [id, id],
        "admitted by each pool; the second waited for the old lease"
    );
    assert_eq!(endings(&journal, &id), [Ending::Passed]);
    release.store(true, Ordering::SeqCst);
}

/// Windows refuses to delete a directory holding an open file, as a check that
/// outlives its pool leaves it.
#[cfg(windows)]
#[test]
fn a_leftover_still_in_use_is_cleared_once_released() {
    use std::os::windows::fs::OpenOptionsExt;
    let bench = Bench::new();
    let leftover = bench.scratch().join("attempt-old-1");
    std::fs::create_dir_all(&leftover).expect("leftover");
    let open = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(leftover.join("held"))
        .expect("hold a file open");

    let mut journal = bench.journal();
    let mut pool = bench.pool(&journal, vec![bench.worker("local/0", Mode::Real)], CONFIG);
    assert_eq!(pool.leftovers(), std::slice::from_ref(&leftover));
    let id = pool
        .submit(&mut journal, bench.single(), slot())
        .expect("submit");
    drive(&mut pool, &mut journal, |p| verified(p, &id));
    assert_eq!(pool.leftovers(), std::slice::from_ref(&leftover));

    drop(open);
    pool.step(&mut journal).expect("step");
    assert!(pool.leftovers().is_empty());
    assert_eq!(bench.workspaces(), 0);
}

#[test]
fn tampered_logs_are_refused_and_never_recorded() {
    let bench = Bench::new();
    let mut journal = bench.journal();
    let config = Config {
        max_attempts: 1,
        ..CONFIG
    };
    let mut pool = bench.pool(
        &journal,
        vec![bench.worker("local/0", Mode::Tamper)],
        config,
    );
    let task = bench.group(standard());
    let id = pool
        .submit(&mut journal, task.clone(), slot())
        .expect("submit");
    drive(&mut pool, &mut journal, finished(id));
    let job = pool.coordinator().job(&id).expect("job");
    assert_eq!(job.phase, Phase::Failed);
    assert_eq!(job.ended, vec![failed("evidence-corrupt")]);
    assert_eq!(recorded(&journal, &task.inputs), 0);
    assert_eq!(endings(&journal, &id), [Ending::Failed]);
}

#[test]
fn evidence_for_other_inputs_is_refused() {
    let bench = Bench::new();
    let task = bench.group(standard());
    let mut other = standard();
    other.push(sh("lint", "true"));
    let foreign = bench.group(other).inputs;
    let mut journal = bench.journal();
    let config = Config {
        max_attempts: 1,
        ..CONFIG
    };
    let worker = bench.worker("local/0", Mode::Foreign(Box::new(foreign.clone())));
    let mut pool = bench.pool(&journal, vec![worker], config);
    let id = pool
        .submit(&mut journal, task.clone(), slot())
        .expect("submit");
    drive(&mut pool, &mut journal, finished(id));
    let job = pool.coordinator().job(&id).expect("job");
    assert_eq!(job.ended, vec![failed("evidence-mismatch")]);
    assert_eq!(recorded(&journal, &task.inputs), 0);
    assert_eq!(recorded(&journal, &foreign), 0);
}

#[test]
fn pool_settings_are_checked() {
    let bench = Bench::new();
    let journal = bench.journal();
    let make = |workers: Vec<Arc<dyn Worker>>, config| {
        Pool::new(
            &journal,
            bench.coordinator(&journal),
            workers,
            &bench.scratch(),
            config,
        )
    };
    let none = make(Vec::new(), CONFIG);
    assert!(matches!(none, Err(PoolError::Config(_))));
    let twins = make(
        vec![
            bench.worker("local/0", Mode::Real),
            bench.worker("local/0", Mode::Real),
        ],
        CONFIG,
    );
    assert!(matches!(twins, Err(PoolError::Config(_))));
    let zero = Config {
        max_attempts: 0,
        ..CONFIG
    };
    let zero = make(vec![bench.worker("local/0", Mode::Real)], zero);
    assert!(matches!(zero, Err(PoolError::Config(_))));
    let mut never = CONFIG;
    never.policy.max_waiting = 0;
    let never = make(vec![bench.worker("local/0", Mode::Real)], never);
    assert!(matches!(
        never,
        Err(PoolError::Scheduler(SchedulerError::InvalidPolicy(_)))
    ));
}

/// A task with one passing check of its own, so each is a distinct job.
fn distinct(bench: &Bench, index: usize) -> Task {
    bench.group(vec![sh(&format!("check-{index}"), "true")])
}

fn verified_all(ids: &[JobId]) -> impl Fn(&Pool) -> bool + '_ {
    move |pool| pool.busy() == 0 && ids.iter().all(|id| verified(pool, id))
}

#[test]
fn the_validation_budget_bounds_running_jobs_and_development_capacity_is_not_used() {
    let bench = Bench::new();
    let mut journal = bench.journal();
    let workers = vec![
        bench.worker("local/0", Mode::Real),
        bench.worker("local/1", Mode::Real),
    ];
    // Two idle workers and spare development capacity, but one validation slot.
    let mut pool = bench.pool(&journal, workers, slots(1));
    let a = pool
        .submit(&mut journal, distinct(&bench, 0), slot())
        .expect("a");
    let b = pool
        .submit(&mut journal, distinct(&bench, 1), slot())
        .expect("b");
    let c = pool
        .submit(&mut journal, distinct(&bench, 2), slot())
        .expect("c");

    let first = pool.step(&mut journal).expect("step");
    assert_eq!(first.dispatched.len(), 1, "one slot, one run");
    assert_eq!(first.dispatched[0].job, a);
    let kinds: Vec<(JobId, bool)> = first
        .recorded
        .iter()
        .map(|r| (r.job, matches!(r.scheduled, Scheduled::Admitted { .. })))
        .collect();
    assert_eq!(kinds, [(a, true), (b, false), (c, false)]);
    assert!(first.recorded[1..].iter().all(|r| matches!(
        r.scheduled,
        Scheduled::Deferred {
            reason: Deferral::Capacity,
            ..
        }
    )));
    assert_eq!(pool.scheduler().free(Class::Validation).slots, 0);
    assert_eq!(
        pool.scheduler().free(Class::Development),
        BUDGET,
        "agent-development capacity is never drawn on"
    );
    // A repeated deferral is not journaled again.
    let again = pool.step(&mut journal).expect("step");
    assert!(
        again
            .recorded
            .iter()
            .all(|r| !matches!(r.scheduled, Scheduled::Deferred { .. }))
    );

    // A job cancelled while it waits leaves the queue at the next step.
    pool.cancel(&mut journal, c, worker_name("operator"))
        .expect("cancel");
    drive(&mut pool, &mut journal, verified_all(&[a, b]));
    assert_eq!(admitted(&journal), [a, b]);
    assert_eq!(endings(&journal, &c), [Ending::Cancelled]);
    assert_eq!(phase(&pool, &c), Phase::Cancelled);
    assert_eq!(records(&journal).expect("records").len(), 7);
    assert!(released(&pool));
}

#[test]
fn backpressure_and_oversized_demands_are_refused_writing_nothing() {
    let bench = Bench::new();
    let mut journal = bench.journal();
    let mut config = slots(1);
    config.policy.max_waiting = 1;
    let mut pool = bench.pool(&journal, vec![bench.worker("local/0", Mode::Real)], config);
    let a = pool
        .submit(&mut journal, distinct(&bench, 0), slot())
        .expect("a");

    let head = journal.head();
    let refused = pool.submit(&mut journal, distinct(&bench, 1), slot());
    assert!(matches!(
        refused,
        Err(PoolError::Scheduler(SchedulerError::Saturated {
            waiting: 1,
            limit: 1
        }))
    ));
    let mut huge = slot();
    huge.demand.slots = 2;
    assert!(matches!(
        pool.submit(&mut journal, distinct(&bench, 2), huge),
        Err(PoolError::Scheduler(SchedulerError::Unserved { .. }))
    ));
    let mut orphan = slot();
    orphan.needs.insert(JobId([9; 32]));
    assert!(matches!(
        pool.submit(&mut journal, distinct(&bench, 3), orphan),
        Err(PoolError::Scheduler(
            SchedulerError::UnknownPrerequisite { .. }
        ))
    ));
    assert_eq!(journal.head(), head, "nothing written");
    assert_eq!(pool.coordinator().jobs().count(), 1);

    // Admitting the waiting job makes room: the same submission is accepted.
    pool.step(&mut journal).expect("step");
    let b = pool
        .submit(&mut journal, distinct(&bench, 1), slot())
        .expect("b");
    drive(&mut pool, &mut journal, verified_all(&[a, b]));
    assert_eq!(admitted(&journal), [a, b]);
}

#[test]
fn a_shared_lock_keeps_two_jobs_apart() {
    let bench = Bench::new();
    let mut journal = bench.journal();
    let workers = vec![
        bench.worker("local/0", Mode::Real),
        bench.worker("local/1", Mode::Real),
    ];
    let mut pool = bench.pool(&journal, workers, CONFIG);
    let mut locked = slot();
    locked.locks = BTreeSet::from([Lock::new("refs/heads/main").expect("lock")]);
    let a = pool
        .submit(&mut journal, distinct(&bench, 0), locked.clone())
        .expect("a");
    let b = pool
        .submit(&mut journal, distinct(&bench, 1), locked)
        .expect("b");
    let first = pool.step(&mut journal).expect("step");
    assert_eq!(first.dispatched.len(), 1);
    assert!(matches!(
        &first.recorded[1].scheduled,
        Scheduled::Deferred { reason: Deferral::Locked { by, .. }, .. } if by.0 == a.0
    ));
    drive(&mut pool, &mut journal, verified_all(&[a, b]));
    assert_eq!(admitted(&journal), [a, b]);
}

#[test]
fn a_failed_prerequisite_blocks_and_cancels_its_dependent() {
    let bench = Bench::new();
    let mut journal = bench.journal();
    let config = Config {
        max_attempts: 1,
        ..slots(1)
    };
    let mut pool = bench.pool(&journal, vec![bench.worker("local/0", Mode::Real)], config);
    let failing = pool
        .submit(
            &mut journal,
            bench.group(vec![sh("fails", "exit 3")]),
            slot(),
        )
        .expect("failing");
    let passing = pool
        .submit(&mut journal, distinct(&bench, 0), slot())
        .expect("passing");
    let needs = |job: JobId| Admission {
        needs: BTreeSet::from([job]),
        // Urgent, but it still waits for its prerequisite.
        priority: Priority(200),
        ..slot()
    };
    let blocked = pool
        .submit(&mut journal, distinct(&bench, 1), needs(failing))
        .expect("blocked");
    let unblocked = pool
        .submit(&mut journal, distinct(&bench, 2), needs(passing))
        .expect("unblocked");
    drive(&mut pool, &mut journal, |p| {
        p.busy() == 0
            && phase(p, &failing).is_terminal()
            && phase(p, &blocked).is_terminal()
            && verified(p, &unblocked)
    });
    assert_eq!(phase(&pool, &failing), Phase::Failed);
    assert_eq!(phase(&pool, &blocked), Phase::Cancelled);
    assert_eq!(admitted(&journal), [failing, passing, unblocked]);
    let all = records(&journal).expect("records");
    assert!(all.iter().any(|r| r.job == blocked
        && r.scheduled
            == Scheduled::Blocked {
                prerequisite: failing
            }));
    assert_eq!(endings(&journal, &failing), [Ending::Failed]);
    assert!(endings(&journal, &blocked).is_empty(), "never reserved");
    assert!(released(&pool));
}

/// SplitMix64: a tiny seeded generator for workloads.
fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Runs a seeded workload of five jobs on one slot and returns the order the
/// jobs were admitted in, as submission indices.
fn seeded_order(seed: u64) -> (Vec<usize>, Vec<u8>) {
    let bench = Bench::new();
    let mut journal = bench.journal();
    let mut pool = bench.pool(
        &journal,
        vec![bench.worker("local/0", Mode::Real)],
        slots(1),
    );
    let mut state = seed;
    let mut priorities = Vec::new();
    let mut ids = Vec::new();
    for index in 0..5 {
        let priority = u8::try_from(splitmix(&mut state) % 4).expect("small");
        let workstream = format!("ws-{}", splitmix(&mut state) % 2);
        let admission = Admission {
            priority: Priority(priority),
            ..Admission::slot(Workstream::new(&workstream).expect("workstream"))
        };
        let id = pool
            .submit(&mut journal, distinct(&bench, index), admission)
            .expect("submit");
        priorities.push(priority);
        ids.push(id);
    }
    drive(&mut pool, &mut journal, verified_all(&ids));
    let order = admitted(&journal)
        .iter()
        .map(|job| ids.iter().position(|id| id == job).expect("known"))
        .collect();
    (order, priorities)
}

/// The clock stands still, so nothing ages: priority, then submission order.
fn by_priority(priorities: &[u8]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..priorities.len()).collect();
    order.sort_by_key(|&i| (std::cmp::Reverse(priorities[i]), i));
    order
}

#[test]
fn admission_order_is_the_schedulers_and_reproducible_from_a_seed() {
    let (order, priorities) = seeded_order(2);
    assert_eq!(order, by_priority(&priorities));
    assert_ne!(order, (0..5).collect::<Vec<_>>(), "the seed reorders");
    assert_eq!(
        seeded_order(2),
        (order.clone(), priorities.clone()),
        "same seed"
    );
    let (other, other_priorities) = seeded_order(6);
    assert_eq!(other, by_priority(&other_priorities));
    assert_ne!(other, order, "another seed, another order");
}

#[test]
fn a_verified_job_is_recorded_as_integrated_once_and_others_are_refused() {
    let bench = Bench::new();
    let mut journal = bench.journal();
    let workers = || vec![bench.worker("local/0", Mode::Real)];
    let config = Config {
        max_attempts: 1,
        ..CONFIG
    };
    let mut pool = bench.pool(&journal, workers(), config.clone());
    let promotion = || worker_name("promotion/1");
    let refusal = |result: Result<Outcome, PoolError>| match result {
        Err(PoolError::Coordinator(CoordinatorError::Refused(why))) => why,
        other => panic!("expected a refusal, got {other:?}"),
    };

    let good = pool
        .submit(&mut journal, distinct(&bench, 0), slot())
        .expect("good");
    let bad = pool
        .submit(
            &mut journal,
            bench.group(vec![sh("fails", "exit 3")]),
            slot(),
        )
        .expect("bad");
    let before = journal.head();
    assert_eq!(
        refusal(pool.integrated(&mut journal, good, promotion())),
        Refusal::NotVerified,
        "queued"
    );
    assert_eq!(
        refusal(pool.integrated(&mut journal, JobId([7; 32]), promotion())),
        Refusal::UnknownJob
    );
    assert_eq!(journal.head(), before, "refusals write nothing");

    drive(&mut pool, &mut journal, |p| {
        p.busy() == 0 && verified(p, &good) && phase(p, &bad).is_terminal()
    });
    let evidence = evidence_of(&pool, &good);
    let before = journal.head();
    assert_eq!(
        refusal(pool.integrated(&mut journal, bad, promotion())),
        Refusal::Terminal,
        "failed"
    );
    assert_eq!(journal.head(), before, "refusals write nothing");

    assert_eq!(
        pool.integrated(&mut journal, good, promotion())
            .expect("integrated"),
        Outcome::Committed
    );
    let integrated = Phase::Integrated {
        evidence,
        record: promotion(),
    };
    assert_eq!(phase(&pool, &good), integrated);
    let after = journal.head();
    assert_eq!(after.seq, before.seq + 1, "one event");

    let check_repeats = |pool: &mut Pool, journal: &mut Journal| {
        assert_eq!(
            pool.integrated(journal, good, promotion()).expect("repeat"),
            Outcome::Duplicate
        );
        match pool.integrated(journal, good, worker_name("promotion/2")) {
            Err(PoolError::AlreadyIntegrated { by }) => assert_eq!(by, promotion()),
            other => panic!("expected AlreadyIntegrated, got {other:?}"),
        }
        assert_eq!(journal.head(), after, "a repeat writes nothing");
    };
    check_repeats(&mut pool, &mut journal);

    let live: Vec<_> = pool.coordinator().jobs().cloned().collect();
    drop(pool);
    drop(journal);
    let mut journal = bench.journal();
    let mut pool = bench.pool(&journal, workers(), config);
    let restored: Vec<_> = pool.coordinator().jobs().cloned().collect();
    assert_eq!(restored, live);
    assert!(pool.coordinator().rejected().is_empty());
    check_repeats(&mut pool, &mut journal);
}

#[test]
fn a_restarted_pool_restores_ended_prerequisites_instead_of_cancelling_them() {
    let bench = Bench::new();
    let config = Config {
        max_attempts: 1,
        ..slots(1)
    };
    let good = distinct(&bench, 0);
    let bad = bench.group(vec![sh("fails", "exit 3")]);
    let (integrated, failed_job) = {
        let mut journal = bench.journal();
        let worker = bench.worker("local/0", Mode::Real);
        let mut pool = bench.pool(&journal, vec![worker], config.clone());
        let a = pool.submit(&mut journal, good.clone(), slot()).expect("a");
        let b = pool.submit(&mut journal, bad.clone(), slot()).expect("b");
        drive(&mut pool, &mut journal, |p| {
            p.busy() == 0 && verified(p, &a) && phase(p, &b).is_terminal()
        });
        pool.integrated(&mut journal, a, worker_name("promotion/1"))
            .expect("integrated");
        (a, b)
    };

    let mut journal = bench.journal();
    let mut pool = bench.pool(&journal, vec![bench.worker("local/0", Mode::Real)], config);
    assert_eq!(
        pool.submit(&mut journal, good, slot()).expect("a"),
        integrated
    );
    assert_eq!(
        pool.submit(&mut journal, bad, slot()).expect("b"),
        failed_job
    );
    let needs = |job: JobId| Admission {
        needs: BTreeSet::from([job]),
        ..slot()
    };
    let after_good = pool
        .submit(&mut journal, distinct(&bench, 1), needs(integrated))
        .expect("after good");
    let after_bad = pool
        .submit(&mut journal, distinct(&bench, 2), needs(failed_job))
        .expect("after bad");
    drive(&mut pool, &mut journal, |p| {
        p.busy() == 0 && verified(p, &after_good) && phase(p, &after_bad).is_terminal()
    });
    assert!(matches!(
        phase(&pool, &integrated),
        Phase::Integrated { .. }
    ));
    assert_eq!(phase(&pool, &after_bad), Phase::Cancelled);
    assert_eq!(
        admitted(&journal),
        [integrated, failed_job, after_good],
        "ended jobs never run again"
    );
    assert_eq!(endings(&journal, &integrated), [Ending::Passed]);
    assert!(released(&pool));
}
