//! The local pool over a real journal, real candidate worktrees and real
//! processes. Test workers wrap `LocalWorker` to hang, crash, tamper or lie.
#[path = "../../continuum-validation/tests/common/mod.rs"]
mod common;

use common::*;
use continuum_coordinator::{AttemptEnd, Clock, Coordinator, JobId, Millis, Name, Phase};
use continuum_journal::{ArtifactId, Journal};
use continuum_validation::{Check, EvidenceStore, Inputs};
use continuum_worker::{
    Assignment, Capabilities, Config, LocalWorker, Pool, PoolError, Progress, Settled, Task,
    Worker, WorkerError, WorkerReport,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

const CAPS: Capabilities = Capabilities {
    max_checks: 8,
    max_process: Duration::from_secs(60),
    max_log_bytes: 1 << 20,
};
const CONFIG: Config = Config {
    max_attempts: 3,
    allowance: Duration::from_secs(30),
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
    let g = pool.submit(&mut journal, group.clone()).expect("submit");
    let s = pool.submit(&mut journal, single.clone()).expect("submit");
    // Resubmitting is the same job.
    assert_eq!(pool.submit(&mut journal, group.clone()).expect("again"), g);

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
    let id = pool.submit(&mut journal, task.clone()).expect("submit");
    drive(&mut pool, &mut journal, finished(id));
    let job = pool.coordinator().job(&id).expect("job");
    assert_eq!(job.phase, Phase::Failed);
    assert_eq!(job.ended, vec![failed("checks-failed"); 2]);
    assert_eq!(recorded(&journal, &task.inputs), 2, "failures are recorded");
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
    let id = pool.submit(&mut journal, task.clone()).expect("submit");
    let started = Instant::now();
    drive(&mut pool, &mut journal, finished(id));
    assert!(started.elapsed() < Duration::from_secs(20), "bounded");
    let job = pool.coordinator().job(&id).expect("job");
    assert_eq!(job.ended, vec![failed("checks-failed")]);
    assert_eq!(recorded(&journal, &task.inputs), 1);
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
        .submit(&mut journal, bench.group(vec![long(10)]))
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
    let cursor = pool.coordinator().cursor();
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
            pool.submit(&mut journal, task),
            Err(PoolError::Unserved)
        ));
    }
    let config = Config {
        allowance: Duration::from_secs(25 * 60 * 60),
        ..CONFIG
    };
    let mut other = bench.pool(&journal, vec![bench.worker("local/0", Mode::Real)], config);
    assert!(matches!(
        other.submit(&mut journal, bench.single()),
        Err(PoolError::TooLong { .. })
    ));
    pool.step(&mut journal).expect("step");
    assert_eq!(pool.coordinator().jobs().count(), jobs);
    assert_eq!(pool.coordinator().cursor(), cursor, "nothing written");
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
    let id = pool.submit(&mut journal, task.clone()).expect("submit");
    let first = pool.step(&mut journal).expect("step");
    let lease = first.dispatched[0].clone();
    assert_eq!(lease.worker.as_str(), "stuck");

    bench.advance(lease.expires_at.0 - T0);
    let progress = pool.step(&mut journal).expect("step");
    assert_eq!(progress.expired, vec![id]);
    assert_eq!(progress.dispatched[0].worker.as_str(), "local/1");
    assert_eq!(progress.dispatched[0].attempt, 2);
    drive(&mut pool, &mut journal, |p| verified(p, &id));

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
    let id = pool.submit(&mut journal, task.clone()).expect("submit");
    let lease = pool.step(&mut journal).expect("step").dispatched[0].clone();
    let started = Instant::now();
    pool.cancel(&mut journal, id, worker_name("operator"))
        .expect("cancel");
    let settled = drive(&mut pool, &mut journal, |p| p.busy() == 0);
    assert!(started.elapsed() < Duration::from_secs(20), "run stopped");
    assert_eq!(settled, vec![Settled::Discarded { lease }]);
    assert_eq!(phase(&pool, &id), Phase::Cancelled);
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
        .submit(&mut journal, bench.group(standard()))
        .expect("submit");
    drive(&mut pool, &mut journal, |p| verified(p, &id));
    let job = pool.coordinator().job(&id).expect("job");
    assert_eq!(job.ended, vec![failed("worker-crashed")]);
    assert_eq!(job.attempts, 2);
    assert_eq!(bench.workspaces(), 0, "the crashed attempt's workspace too");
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
        let id = pool.submit(&mut journal, task.clone()).expect("submit");
        let lease = pool.step(&mut journal).expect("step").dispatched[0].clone();
        (id, lease)
        // The pool and journal go away with the attempt still running.
    };
    assert_eq!(bench.workspaces(), 1, "left behind");

    let mut journal = bench.journal();
    let mut pool = bench.pool(&journal, vec![bench.worker("local/0", Mode::Real)], CONFIG);
    assert_eq!(bench.workspaces(), 0, "leftover workspace cleared");
    assert_eq!(phase(&pool, &id), Phase::Executing(lease.clone()));
    assert_eq!(pool.submit(&mut journal, task).expect("resubmit"), id);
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
    release.store(true, Ordering::SeqCst);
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
    let id = pool.submit(&mut journal, task.clone()).expect("submit");
    drive(&mut pool, &mut journal, finished(id));
    let job = pool.coordinator().job(&id).expect("job");
    assert_eq!(job.phase, Phase::Failed);
    assert_eq!(job.ended, vec![failed("evidence-corrupt")]);
    assert_eq!(recorded(&journal, &task.inputs), 0);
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
    let id = pool.submit(&mut journal, task.clone()).expect("submit");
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
}
