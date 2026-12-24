//! The pool behind `ExecutionPort`: a real journal, real Git revisions and real
//! processes, driven only through the port and the host's catalog.
#[path = "../../continuum-validation/tests/common/mod.rs"]
mod common;

use common::support::{KEY, put};
use common::*;
use continuum_coordinator::{AttemptEnd, Coordinator, Name, SystemClock};
use continuum_journal::{ArtifactId, Journal};
use continuum_ports::{
    Applied, AuthContext, ExecutionEvidence, ExecutionPort, IdempotencyKey, JobId, JobSpec,
    JobState, Limits, Permission, PortError, Principal, RepositoryId, SourceRevision, TaskName,
    Verdict, compat,
};
use continuum_validation::{Check, EvidenceStore, Policy as CheckPolicy};
use continuum_worker::{
    Admission, Capabilities, Catalog, CatalogError, Config, Definition, FailureReport, LocalWorker,
    Policy, Pool, PoolError, PoolPort, Resources, Unfinished, WorkerReport, Workstream,
};
use std::sync::Arc;
use std::time::{Duration, Instant};

const BUDGET: Resources = Resources {
    cpu_millis: 64_000,
    memory_mib: 1 << 20,
    disk_mib: 1 << 20,
    slots: 1,
};
const CONFIG: Config = Config {
    max_attempts: 1,
    allowance: Duration::from_secs(30),
    policy: Policy {
        validation: BUDGET,
        development: BUDGET,
        aging_step_ms: 60_000,
        starvation_ms: u64::MAX,
        workstream_slots: 16,
        max_waiting: 64,
    },
};

/// A repository with `main` and one commit on it that sets `a.txt` to `a1`.
struct Host {
    fx: Fixture,
    revision: String,
}

impl Host {
    fn new() -> Self {
        let fx = Fixture::new();
        let revision = fx
            .repo
            .commit(Some(&fx.main), &[put("100644", "a.txt", b"a1\n")]);
        Self { fx, revision }
    }

    fn journal(&self) -> Journal {
        Journal::open(self.fx.repo.root.join("journal"))
            .expect("journal")
            .0
    }

    fn catalog(&self, tasks: &[(&str, Definition)]) -> Catalog {
        let mut catalog = Catalog::new(repository(KEY), &self.fx.repo.dir());
        for (name, definition) in tasks {
            catalog
                .register(task(name), definition.clone())
                .expect("register");
        }
        catalog
    }

    fn try_open(&self, catalog: Catalog, config: Config) -> Result<PoolPort, PoolError> {
        let journal = self.journal();
        let coordinator = Coordinator::load(&journal, Box::new(SystemClock)).expect("load");
        let worker = LocalWorker::new(
            Name::new("local/0").expect("name"),
            &self.fx.repo.dir(),
            Capabilities {
                max_checks: 2,
                max_process: Duration::from_secs(60),
                max_log_bytes: 1 << 20,
            },
        );
        let scratch = self.fx.repo.root.join("pool");
        let pool = Pool::new(
            &journal,
            coordinator,
            vec![Arc::new(worker)],
            &scratch,
            config,
        )?;
        PoolPort::open(journal, pool, catalog)
    }

    fn open(&self, tasks: &[(&str, Definition)]) -> PoolPort {
        self.try_open(self.catalog(tasks), CONFIG).expect("open")
    }

    fn spec(&self, name: &str) -> JobSpec {
        self.spec_at(name, &self.revision)
    }

    fn spec_at(&self, name: &str, revision: &str) -> JobSpec {
        JobSpec {
            at: SourceRevision {
                repository: repository(KEY),
                revision: self.fx.repo.oid(revision),
            },
            task: task(name),
            limits: limits(60, 512),
        }
    }
}

fn repository(name: &str) -> RepositoryId {
    RepositoryId::new(name).expect("repository")
}

fn task(name: &str) -> TaskName {
    TaskName::new(name).expect("task")
}

fn limits(cpu: u32, memory: u32) -> Limits {
    Limits::new(cpu, memory).expect("limits")
}

fn key(text: &str) -> IdempotencyKey {
    IdempotencyKey::new(text).expect("key")
}

fn agent(name: &str) -> AuthContext {
    let grants = [Permission::SubmitJobs, Permission::ReadJobs]
        .into_iter()
        .map(|p| (p, repository(KEY)));
    AuthContext::new(Principal::new(name).expect("principal"), grants)
}

fn define(checks: Vec<Check>) -> Definition {
    Definition {
        requirements: requirements(checks),
        lock: "Cargo.lock".into(),
        admission: Admission::slot(Workstream::new("agents").expect("workstream")),
        needs: limits(10, 256),
    }
}

fn passing() -> Definition {
    define(vec![sh("build", "grep -q a1 a.txt")])
}

fn head(port: &PoolPort) -> u64 {
    port.with_pool(|_, journal| journal.head().seq)
        .expect("head")
}

fn state(port: &PoolPort, id: &JobId) -> JobState {
    port.job(&agent("agent:a"), id).expect("job").state
}

/// Step until `id` is finished.
fn finish(port: &PoolPort, id: &JobId) -> ExecutionEvidence {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        port.step().expect("step");
        if let JobState::Finished(done) = state(port, id) {
            return done;
        }
        assert!(Instant::now() < deadline, "job did not finish");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn artifact(port: &PoolPort, done: &ExecutionEvidence) -> Vec<u8> {
    port.with_pool(|_, journal| journal.artifacts().get(&ArtifactId(done.evidence.0)))
        .expect("pool")
        .expect("read")
        .expect("stored")
}

fn failure(port: &PoolPort, done: &ExecutionEvidence) -> FailureReport {
    assert_eq!(done.verdict, Verdict::Failed);
    FailureReport::decode(&artifact(port, done)).expect("failure report")
}

#[test]
fn the_pool_passes_the_execution_port_suite() {
    let host = Host::new();
    let port = host.open(&[("check", passing())]);
    compat::execution_port(&port, &host.spec("check")).expect("contract");
}

#[test]
fn a_submitted_task_runs_at_its_exact_revision_and_returns_its_evidence() {
    let host = Host::new();
    // The check compares the candidate's tree with the revision's own.
    let tree = host.fx.repo.tree(&host.revision);
    let exact = sh("exact", &format!("test $(git write-tree) = {tree}"));
    let port = host.open(&[("check", define(vec![exact]))]);
    let a = agent("agent:a");
    let id = port
        .submit(&a, &key("k"), &host.spec("check"))
        .expect("submit")
        .job;
    assert_eq!(state(&port, &id), JobState::Queued);
    port.step().expect("step");
    assert_eq!(state(&port, &id), JobState::Running);
    let done = finish(&port, &id);
    assert_eq!(done.verdict, Verdict::Passed);

    let report = WorkerReport::decode(&artifact(&port, &done)).expect("worker report");
    port.with_pool(|_, journal| {
        let store = EvidenceStore::load(journal).expect("store");
        let runs = store.runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].key.digest(), &report.key);
    })
    .expect("pool");

    // Another agent asking for the same thing gets its own job over the same
    // pool job, already verified: nothing runs twice.
    let b = agent("agent:b");
    let theirs = port
        .submit(&b, &key("k"), &host.spec("check"))
        .expect("submit")
        .job;
    assert_ne!(theirs, id);
    let progress = port.step().expect("step");
    assert!(progress.dispatched.is_empty());
    assert_eq!(state(&port, &theirs), JobState::Finished(done));
}

#[test]
fn what_the_catalog_does_not_offer_is_refused_with_nothing_written() {
    let host = Host::new();
    let too_many = (0..3).map(|i| sh(&format!("c{i}"), "true")).collect();
    let mut no_lock = passing();
    no_lock.lock = "sub/missing.lock".into();
    let port = host.open(&[
        ("check", passing()),
        ("no-lock", no_lock),
        ("too-many", define(too_many)),
    ]);
    let a = agent("agent:a");
    let before = head(&port);
    let refuse = |spec: &JobSpec, why: &str| {
        match port.submit(&a, &key("k"), spec) {
            Err(PortError::Invalid(message)) => assert!(message.contains(why), "{message}"),
            other => panic!("{why}: {other:?}"),
        }
        assert_eq!(head(&port), before, "{why}: nothing is written");
    };
    refuse(&host.spec("rm-rf"), "task rm-rf is not offered");
    refuse(&host.spec("no-lock"), "no lock file sub/missing.lock");
    refuse(&host.spec("too-many"), "no worker admits");
    refuse(&host.spec_at("check", &"1".repeat(40)), "missing object");
    refuse(&host.spec_at("check", &host.fx.main), "root commit");
    let blob = host.fx.repo.blob(b"not a commit");
    refuse(&host.spec_at("check", &blob), "expected Commit");
    for small in [limits(9, 256), limits(10, 255)] {
        let spec = JobSpec {
            limits: small,
            ..host.spec("check")
        };
        refuse(&spec, "needs at least 10 cpu_seconds and 256 memory_mib");
    }

    // Another repository, even for a caller who may submit there.
    let elsewhere = JobSpec {
        at: SourceRevision {
            repository: repository("repo:other"),
            ..host.spec("check").at
        },
        ..host.spec("check")
    };
    let both = AuthContext::new(
        Principal::new("agent:a").expect("principal"),
        [(Permission::SubmitJobs, repository("repo:other"))],
    );
    assert!(matches!(
        port.submit(&both, &key("k"), &elsewhere),
        Err(PortError::Invalid(_))
    ));
    // Authorization comes first: an unauthorized caller cannot probe names.
    assert!(matches!(
        port.submit(&both, &key("k"), &host.spec("rm-rf")),
        Err(PortError::Forbidden { .. })
    ));
    assert_eq!(head(&port), before);

    // A refusal binds no key.
    port.submit(&a, &key("k"), &host.spec("check"))
        .expect("the key is still free");
}

#[test]
fn failed_and_cancelled_jobs_finish_failed_with_a_report_of_why() {
    let host = Host::new();
    let port = host.open(&[
        ("fails", define(vec![sh("fails", "exit 3")])),
        ("slow", define(vec![sh("slow", "sleep 9")])),
    ]);
    let a = agent("agent:a");
    let failed = port
        .submit(&a, &key("f"), &host.spec("fails"))
        .expect("submit")
        .job;
    let report = failure(&port, &finish(&port, &failed));
    assert_eq!(report.ending, Unfinished::Failed);
    let reason = Name::new("checks-failed").expect("name");
    assert_eq!(report.attempts, [AttemptEnd::Failed { reason }]);
    assert!(report.subject.as_str().starts_with("validation/"));

    let slow = port
        .submit(&a, &key("s"), &host.spec("slow"))
        .expect("submit")
        .job;
    port.with_pool(|pool, journal| {
        let job = pool.coordinator().queued()[0].id;
        let by = Name::new("operator").expect("name");
        pool.cancel(journal, job, by).expect("cancel");
    })
    .expect("pool");
    let report = failure(&port, &finish(&port, &slow));
    assert_eq!(report.ending, Unfinished::Cancelled);
}

#[test]
fn a_restart_keeps_results_and_resumes_waiting_jobs_under_backpressure() {
    let host = Host::new();
    let tasks = [
        ("check", passing()),
        ("second", define(vec![sh("second", "true")])),
        ("third", define(vec![sh("third", "true")])),
    ];
    let a = agent("agent:a");
    let port = host.open(&tasks);
    let submit = |port: &PoolPort, name: &str| {
        port.submit(&a, &key(name), &host.spec(name))
            .expect("submit")
    };
    let first = submit(&port, "check").job;
    let done = finish(&port, &first);
    let (second, third) = (submit(&port, "second").job, submit(&port, "third").job);
    drop(port);

    // The new pool lets only one request wait at a time.
    let mut config = CONFIG;
    config.policy.max_waiting = 1;
    let port = host.try_open(host.catalog(&tasks), config).expect("open");
    assert_eq!(state(&port, &first), JobState::Finished(done), "immutable");
    assert_eq!(state(&port, &second), JobState::Queued);
    let replay = submit(&port, "second");
    assert!(replay.replayed && replay.job == second);
    assert_eq!(finish(&port, &second).verdict, Verdict::Passed);
    assert_eq!(finish(&port, &third).verdict, Verdict::Passed);
}

#[test]
fn backpressure_is_unavailable_and_writes_nothing() {
    let host = Host::new();
    let tasks = [
        ("check", passing()),
        ("second", define(vec![sh("second", "true")])),
    ];
    let mut config = CONFIG;
    config.policy.max_waiting = 1;
    let port = host.try_open(host.catalog(&tasks), config).expect("open");
    let a = agent("agent:a");
    let first = port
        .submit(&a, &key("1"), &host.spec("check"))
        .expect("submit")
        .job;
    let before = head(&port);
    assert!(matches!(
        port.submit(&a, &key("2"), &host.spec("second")),
        Err(PortError::Unavailable {
            applied: Applied::No,
            ..
        })
    ));
    assert_eq!(head(&port), before);
    finish(&port, &first);
    port.submit(&a, &key("2"), &host.spec("second"))
        .expect("room again");
}

#[test]
fn a_changed_definition_withdraws_waiting_jobs_instead_of_running_something_else() {
    let host = Host::new();
    let a = agent("agent:a");
    let port = host.open(&[("check", passing())]);
    let submit = |port: &PoolPort, k: &str, name: &str| {
        port.submit(&a, &key(k), &host.spec(name))
            .expect("submit")
            .job
    };
    let changed = submit(&port, "1", "check");
    drop(port);

    let mut stricter = passing();
    stricter.requirements.policy = CheckPolicy::new("default", "2").expect("policy");
    let port = host.open(&[("check", stricter)]);
    let JobState::Finished(done) = state(&port, &changed) else {
        panic!("withdrawn at once");
    };
    let report = failure(&port, &done);
    assert_eq!(report.ending, Unfinished::Withdrawn);
    assert_eq!(report.attempts, []);
    // A new submission runs under the new definition.
    let again = submit(&port, "2", "check");
    assert_eq!(finish(&port, &again).verdict, Verdict::Passed);
    drop(port);

    // The withdrawn pool job was only left waiting: with the old definition
    // back, the same task can run.
    let port = host.open(&[("check", passing())]);
    assert_eq!(state(&port, &changed), JobState::Finished(done));
    let back = submit(&port, "3", "check");
    assert_eq!(finish(&port, &back).verdict, Verdict::Passed);
}

#[test]
fn names_sharing_a_pool_job_are_withdrawn_one_by_one_after_a_restart() {
    let mut stricter = passing();
    stricter.requirements.policy = CheckPolicy::new("default", "2").expect("policy");
    // The other name was removed or changed, submitted before or after "kept".
    let now = [
        vec![("kept", passing())],
        vec![("kept", passing()), ("other", stricter)],
    ];
    for tasks in now {
        for order in [["kept", "other"], ["other", "kept"]] {
            let host = Host::new();
            let a = agent("agent:a");
            let port = host.open(&[("kept", passing()), ("other", passing())]);
            let [first, second] = order.map(|name| {
                port.submit(&a, &key(name), &host.spec(name))
                    .expect("submit")
                    .job
            });
            port.with_pool(|pool, _| assert_eq!(pool.coordinator().jobs().count(), 1))
                .expect("pool");
            drop(port);

            let port = host.open(&tasks);
            let (kept, other) = match order[0] {
                "kept" => (first, second),
                _ => (second, first),
            };
            assert_eq!(finish(&port, &kept).verdict, Verdict::Passed, "{order:?}");
            let report = failure(&port, &finish(&port, &other));
            assert_eq!(report.ending, Unfinished::Withdrawn, "{order:?}");
        }
    }
}

#[test]
fn definitions_are_checked_and_never_replaced() {
    let host = Host::new();
    let mut catalog = host.catalog(&[("check", passing())]);
    assert_eq!(
        catalog.register(task("check"), passing()),
        Err(CatalogError::Duplicate(task("check")))
    );
    for path in ["", "/etc/passwd", "../Cargo.lock", "a//b"] {
        let mut definition = passing();
        definition.lock = path.into();
        assert_eq!(
            catalog.register(task("lock"), definition),
            Err(CatalogError::LockPath(path.into()))
        );
    }
    let mut definition = passing();
    let job = continuum_coordinator::JobId([1; 32]);
    definition.admission.needs.insert(job);
    assert_eq!(
        catalog.register(task("needs"), definition),
        Err(CatalogError::Prerequisites)
    );
}
