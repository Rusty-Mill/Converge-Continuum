//! The runner and gate against real candidate worktrees from `continuum-worktree`.
#[path = "../../continuum-worktree/tests/support/mod.rs"]
mod support;

use continuum_application::{Application, Attempt, Conflict, Report, Strategy};
use continuum_closure::{Closure, resolve};
use continuum_kernel::GitPath;
use continuum_ports::Principal;
use continuum_validation::{
    Artifacts, Check, Error, Evidence, Field, FsArtifacts, Inputs, Lock, Policy, Refusal,
    Requirements, Scope, Status, Toolchain, gate, run,
};
use continuum_worktree::{CandidateWorktree, prepare};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use support::{Memory, Repo, put};

const LOCK: &[u8] = b"# lock v1\n";
const SECOND: Duration = Duration::from_secs(1);

/// A mainline with a lock file, two independent changes and their candidates.
struct Fixture {
    repo: Repo,
    main: String,
    a: continuum_kernel::PublishedChange,
    b: continuum_kernel::PublishedChange,
}

impl Fixture {
    fn new() -> Self {
        let repo = Repo::new();
        let main = repo.commit(
            None,
            &[
                put("100644", "Cargo.lock", LOCK),
                put("100644", "a.txt", b"a0\n"),
                put("100644", "b.txt", b"b0\n"),
            ],
        );
        repo.set_main(&main);
        let a = repo.commit(Some(&main), &[put("100644", "a.txt", b"a1\n")]);
        let b = repo.commit(Some(&main), &[put("100644", "b.txt", b"b1\n")]);
        let (a, b) = (repo.change(&a, &[]), repo.change(&b, &[]));
        Self { repo, main, a, b }
    }

    fn closure(&self, at: &str, members: &[&continuum_kernel::PublishedChange]) -> Closure {
        let ids: Vec<_> = members.iter().map(|c| c.id().clone()).collect();
        resolve(&Memory::with(members), &self.repo.target(at), &ids).expect("closure")
    }

    fn group(&self) -> Closure {
        self.closure(&self.main, &[&self.a, &self.b])
    }

    fn prepare(&self, closure: &Closure) -> CandidateWorktree {
        prepare(&self.repo.dir(), &self.repo.scratch(), closure).expect("prepare")
    }

    fn artifacts(&self) -> FsArtifacts {
        FsArtifacts::open(&self.repo.root.join("artifacts")).expect("artifacts")
    }
}

fn applied(closure: &Closure, worktree: &CandidateWorktree, actor: &str) -> Application {
    let candidate = worktree.candidate();
    let strategy = Strategy::new("exact-path", candidate.git_version.as_str()).expect("strategy");
    let actor = Principal::new(actor).expect("principal");
    Attempt::begin(closure, strategy, actor)
        .finish(
            &candidate.base_revision,
            Report::Applied {
                tree: candidate.tree.clone(),
                evidence: Vec::new(),
            },
        )
        .expect("finish")
}

fn sh(name: &str, script: &str) -> Check {
    Check::new(name, &["sh", "-c", script], 10 * SECOND).expect("check")
}

fn requirements(checks: Vec<Check>) -> Requirements {
    Requirements {
        toolchain: Toolchain::new(sh("probe", "echo tool 1.0"), "tool 1.0").expect("toolchain"),
        environment: vec![
            ("PATH".into(), std::env::var("PATH").expect("PATH")),
            ("PROFILE".into(), "release".into()),
        ],
        policy: Policy::new("default", "1").expect("policy"),
        scope: Scope::Full,
        checks,
        max_log_bytes: 4096,
    }
}

/// Both changes must be present for `combined` to pass.
fn standard() -> Vec<Check> {
    vec![
        sh("build", "grep -q a1 a.txt && echo built"),
        sh("combined", "grep -q a1 a.txt && grep -q b1 b.txt"),
    ]
}

fn bind(application: &Application, worktree: &CandidateWorktree, req: Requirements) -> Inputs {
    let lock = Lock::of("Cargo.lock", LOCK).expect("lock");
    Inputs::bind(application, worktree.candidate(), lock, req).expect("bind")
}

fn validate(worktree: &CandidateWorktree, inputs: &Inputs, artifacts: &FsArtifacts) -> Evidence {
    run(worktree, inputs, artifacts, &AtomicBool::new(false)).expect("run")
}

fn statuses(evidence: &Evidence) -> Vec<Status> {
    evidence
        .results()
        .iter()
        .map(|r| r.status.clone())
        .collect()
}

#[test]
fn passes_the_exact_combined_candidate_deterministically() {
    let fx = Fixture::new();
    let group = fx.group();
    let worktree = fx.prepare(&group);
    let inputs = bind(
        &applied(&group, &worktree, "agent:a"),
        &worktree,
        requirements(standard()),
    );
    let artifacts = fx.artifacts();
    let before = fx.repo.authority();

    let first = validate(&worktree, &inputs, &artifacts);
    let second = validate(&worktree, &inputs, &artifacts);

    assert!(first.passed());
    assert_eq!(statuses(&first), vec![Status::Passed, Status::Passed]);
    let log = artifacts.read(&first.results()[0].log).expect("read");
    assert_eq!(log.as_deref(), Some(&b"built\n"[..]));
    assert_eq!(first.key(), inputs.key());
    assert_eq!(first.inputs(), second.inputs());
    let logs = |e: &Evidence| {
        e.results()
            .iter()
            .map(|r| r.log.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(logs(&first), logs(&second), "same inputs, same logs");
    assert!(first.runner().starts_with("continuum-validation "));
    assert!(first.started_ms() <= first.finished_ms());
    assert_eq!(fx.repo.authority(), before, "validation touched authority");

    let ready = gate(&inputs, Some(&first), &artifacts).expect("ready");
    assert_eq!(ready.key, inputs.key());
    assert_eq!(
        gate(&inputs, None, &artifacts),
        Err(Refusal::NoEvidence),
        "no evidence, no readiness"
    );
}

#[test]
fn a_passing_single_change_does_not_stand_in_for_the_group() {
    let fx = Fixture::new();
    let single = fx.closure(&fx.main, &[&fx.a]);
    let single_wt = fx.prepare(&single);
    let lone = vec![sh("build", "grep -q a1 a.txt")];
    let single_inputs = bind(
        &applied(&single, &single_wt, "agent:a"),
        &single_wt,
        requirements(lone.clone()),
    );
    let artifacts = fx.artifacts();
    let single_evidence = validate(&single_wt, &single_inputs, &artifacts);
    assert!(single_evidence.passed());

    let group = fx.group();
    let group_wt = fx.prepare(&group);
    let group_inputs = bind(
        &applied(&group, &group_wt, "agent:a"),
        &group_wt,
        requirements(lone),
    );
    assert_eq!(
        gate(&group_inputs, Some(&single_evidence), &artifacts),
        Err(Refusal::Mismatch(Field::Application))
    );
    assert_ne!(single_inputs.key(), group_inputs.key());
    // Nor may the single change's inputs be run on the group's worktree.
    assert!(matches!(
        run(
            &group_wt,
            &single_inputs,
            &artifacts,
            &AtomicBool::new(false)
        ),
        Err(Error::Mismatch(Field::Closure))
    ));
}

#[test]
fn refuses_evidence_for_any_other_input() {
    let fx = Fixture::new();
    let group = fx.group();
    let worktree = fx.prepare(&group);
    let application = applied(&group, &worktree, "agent:a");
    let artifacts = fx.artifacts();
    let inputs = bind(&application, &worktree, requirements(standard()));
    let evidence = validate(&worktree, &inputs, &artifacts);

    let lock = |bytes: &[u8]| Lock::of("Cargo.lock", bytes).expect("lock");
    let with = |change: &dyn Fn(&mut Requirements)| {
        let mut req = requirements(standard());
        change(&mut req);
        req
    };
    let cases: Vec<(Field, Application, Lock, Requirements)> = vec![
        (
            Field::Application,
            applied(&group, &worktree, "agent:other"),
            lock(LOCK),
            requirements(standard()),
        ),
        (
            Field::Lock,
            application.clone(),
            lock(b"# lock v2\n"),
            requirements(standard()),
        ),
        (
            Field::Toolchain,
            application.clone(),
            lock(LOCK),
            with(&|r| {
                r.toolchain = Toolchain::new(sh("probe", "echo tool 2.0"), "tool 2.0").expect("t")
            }),
        ),
        (
            Field::Environment,
            application.clone(),
            lock(LOCK),
            with(&|r| r.environment[1].1 = "debug".into()),
        ),
        (
            Field::Policy,
            application.clone(),
            lock(LOCK),
            with(&|r| r.policy = Policy::new("default", "2").expect("policy")),
        ),
        (
            // A build flag is part of the argv: configuration is bound.
            Field::Checks,
            application.clone(),
            lock(LOCK),
            with(&|r| r.checks[0] = sh("build", "grep -q a1 a.txt && echo built --release")),
        ),
        (
            Field::Checks,
            application.clone(),
            lock(LOCK),
            with(&|r| r.checks.push(sh("lint", "true"))),
        ),
        (
            Field::LogLimit,
            application.clone(),
            lock(LOCK),
            with(&|r| r.max_log_bytes = 8192),
        ),
    ];
    for (field, application, lock, req) in cases {
        let other = Inputs::bind(&application, worktree.candidate(), lock, req).expect("bind");
        assert_eq!(
            gate(&other, Some(&evidence), &artifacts),
            Err(Refusal::Mismatch(field)),
            "{field:?}"
        );
        assert_ne!(other.key(), inputs.key(), "{field:?} not in the key");
        assert_eq!(other.scope(), Scope::Full);
    }
}

#[test]
fn refuses_a_moved_base_and_a_stale_candidate() {
    let fx = Fixture::new();
    let old = fx.closure(&fx.main, &[&fx.a]);
    let old_wt = fx.prepare(&old);
    let old_inputs = bind(
        &applied(&old, &old_wt, "agent:a"),
        &old_wt,
        requirements(standard()),
    );

    let newer = fx
        .repo
        .commit(Some(&fx.main), &[put("100644", "c.txt", b"c\n")]);
    let new = fx.closure(&newer, &[&fx.a]);
    let new_wt = fx.prepare(&new);
    assert!(matches!(
        run(
            &new_wt,
            &old_inputs,
            &fx.artifacts(),
            &AtomicBool::new(false)
        ),
        Err(Error::Mismatch(Field::Base))
    ));
    // The old attempt cannot be bound to the new candidate either.
    let lock = Lock::of("Cargo.lock", LOCK).expect("lock");
    let stale = applied(&old, &old_wt, "agent:a");
    assert!(matches!(
        Inputs::bind(&stale, new_wt.candidate(), lock, requirements(standard())),
        Err(Error::Mismatch(Field::Base))
    ));
}

#[test]
fn binds_only_an_applied_attempt() {
    let fx = Fixture::new();
    let group = fx.group();
    let worktree = fx.prepare(&group);
    let strategy = Strategy::new("exact-path", "git").expect("strategy");
    let conflicted = Attempt::begin(&group, strategy, Principal::new("agent:a").expect("p"))
        .finish(
            &worktree.candidate().base_revision,
            Report::Conflicted(vec![Conflict {
                change: fx.a.id().clone(),
                path: GitPath::new(b"a.txt".to_vec()).expect("path"),
            }]),
        )
        .expect("finish");
    let lock = Lock::of("Cargo.lock", LOCK).expect("lock");
    assert!(matches!(
        Inputs::bind(
            &conflicted,
            worktree.candidate(),
            lock,
            requirements(standard())
        ),
        Err(Error::NotApplied)
    ));
}

#[test]
fn refuses_to_run_on_another_lock_or_toolchain() {
    let fx = Fixture::new();
    let group = fx.group();
    let worktree = fx.prepare(&group);
    let application = applied(&group, &worktree, "agent:a");
    let artifacts = fx.artifacts();
    let never = AtomicBool::new(false);

    let wrong = Lock::of("Cargo.lock", b"# lock v2\n").expect("lock");
    let inputs = Inputs::bind(
        &application,
        worktree.candidate(),
        wrong,
        requirements(standard()),
    );
    let outcome = run(&worktree, &inputs.expect("bind"), &artifacts, &never);
    assert!(matches!(outcome, Err(Error::Mismatch(Field::Lock))));

    let absent = Lock::of("missing.lock", LOCK).expect("lock");
    let inputs = Inputs::bind(
        &application,
        worktree.candidate(),
        absent,
        requirements(standard()),
    );
    let outcome = run(&worktree, &inputs.expect("bind"), &artifacts, &never);
    assert!(matches!(outcome, Err(Error::Mismatch(Field::Lock))));

    let mut req = requirements(standard());
    req.toolchain = Toolchain::new(sh("probe", "echo tool 1.1"), "tool 1.0").expect("toolchain");
    let inputs = bind(&application, &worktree, req);
    assert!(matches!(
        run(&worktree, &inputs, &artifacts, &never),
        Err(Error::Mismatch(Field::Toolchain))
    ));
}

#[test]
fn a_failed_check_is_recorded_and_refused() {
    let fx = Fixture::new();
    let group = fx.group();
    let worktree = fx.prepare(&group);
    let checks = vec![sh("lint", "echo nope >&2; exit 3"), sh("test", "true")];
    let inputs = bind(
        &applied(&group, &worktree, "agent:a"),
        &worktree,
        requirements(checks),
    );
    let artifacts = fx.artifacts();
    let evidence = validate(&worktree, &inputs, &artifacts);

    assert_eq!(
        statuses(&evidence),
        vec![Status::Failed { code: Some(3) }, Status::Passed],
        "a failure does not skip later checks"
    );
    let log = artifacts.read(&evidence.results()[0].log).expect("read");
    assert_eq!(log.as_deref(), Some(&b"nope\n"[..]), "stderr is logged");
    assert_eq!(
        gate(&inputs, Some(&evidence), &artifacts),
        Err(Refusal::NotPassed {
            check: "lint".into(),
            status: Status::Failed { code: Some(3) }
        })
    );
}

#[test]
fn a_timed_out_check_and_its_descendants_are_killed() {
    let fx = Fixture::new();
    let group = fx.group();
    let worktree = fx.prepare(&group);
    let pidfile = fx.repo.root.join("child.pid");
    let slow = Check::new(
        "slow",
        &["sh", "-c", "sleep 30 & echo $! > \"$PIDFILE\"; wait"],
        Duration::from_millis(300),
    )
    .expect("check");
    let mut req = requirements(vec![slow]);
    req.environment
        .push(("PIDFILE".into(), pidfile.display().to_string()));
    let inputs = bind(&applied(&group, &worktree, "agent:a"), &worktree, req);
    let artifacts = fx.artifacts();

    let started = Instant::now();
    let evidence = validate(&worktree, &inputs, &artifacts);
    assert!(
        started.elapsed() < 10 * SECOND,
        "the timeout did not bound the run"
    );
    assert_eq!(statuses(&evidence), vec![Status::TimedOut]);
    assert!(matches!(
        gate(&inputs, Some(&evidence), &artifacts),
        Err(Refusal::NotPassed {
            status: Status::TimedOut,
            ..
        })
    ));
    let pid = std::fs::read_to_string(&pidfile).expect("pid");
    assert!(
        !alive(pid.trim()),
        "grandchild {} outlived its check",
        pid.trim()
    );
}

#[test]
fn a_passing_check_leaves_no_process_behind() {
    let fx = Fixture::new();
    let group = fx.group();
    let worktree = fx.prepare(&group);
    let pidfile = fx.repo.root.join("orphan.pid");
    let mut req = requirements(vec![sh("orphan", "sleep 30 & echo $! > \"$PIDFILE\"")]);
    req.environment
        .push(("PIDFILE".into(), pidfile.display().to_string()));
    let inputs = bind(&applied(&group, &worktree, "agent:a"), &worktree, req);
    let evidence = validate(&worktree, &inputs, &fx.artifacts());
    assert_eq!(statuses(&evidence), vec![Status::Passed]);
    let pid = std::fs::read_to_string(&pidfile).expect("pid");
    assert!(
        !alive(pid.trim()),
        "background process {} outlived its check",
        pid.trim()
    );
}

/// `kill -0` succeeds for a live process; a reaped or zombie one is not running.
fn alive(pid: &str) -> bool {
    let deadline = Instant::now() + 5 * SECOND;
    while Instant::now() < deadline {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        let state = stat
            .rsplit(')')
            .next()
            .and_then(|s| s.split_whitespace().next());
        if matches!(state, None | Some("Z")) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

#[test]
fn cancel_stops_the_run_and_leaves_later_checks_missing() {
    let fx = Fixture::new();
    let group = fx.group();
    let worktree = fx.prepare(&group);
    // "slow" leaves a marker outside the worktree as it starts, so "quick" has
    // been recorded as passed; cancel only then (a fixed delay raced on Windows).
    let marker = fx.repo.root.join("slow-started");
    let touch = format!("touch '{}'", marker.to_string_lossy().replace('\\', "/"));
    let checks = vec![
        sh("quick", "true"),
        sh("slow", &format!("{touch} && sleep 30")),
        sh("after", "true"),
    ];
    let inputs = bind(
        &applied(&group, &worktree, "agent:a"),
        &worktree,
        requirements(checks),
    );
    let artifacts = fx.artifacts();
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancel);
    let canceller = std::thread::spawn(move || {
        let deadline = Instant::now() + 20 * SECOND;
        while !marker.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        flag.store(true, Ordering::SeqCst);
    });

    let started = Instant::now();
    let evidence = run(&worktree, &inputs, &artifacts, &cancel).expect("run");
    canceller.join().expect("canceller");
    assert!(started.elapsed() < 10 * SECOND);
    assert_eq!(statuses(&evidence), vec![Status::Passed, Status::Canceled]);
    assert!(!evidence.passed());
    assert_eq!(
        gate(&inputs, Some(&evidence), &artifacts),
        Err(Refusal::NotPassed {
            check: "slow".into(),
            status: Status::Canceled
        })
    );

    // Canceled before it starts: no check runs, no evidence.
    assert!(matches!(
        run(&worktree, &inputs, &artifacts, &AtomicBool::new(true)),
        Err(Error::Canceled)
    ));
}

#[test]
fn an_oversized_log_fails_and_is_cut_at_the_limit() {
    let fx = Fixture::new();
    let group = fx.group();
    let worktree = fx.prepare(&group);
    let mut req = requirements(vec![sh("noisy", "yes | head -c 100000")]);
    req.max_log_bytes = 1000;
    let inputs = bind(&applied(&group, &worktree, "agent:a"), &worktree, req);
    let artifacts = fx.artifacts();
    let evidence = validate(&worktree, &inputs, &artifacts);

    assert_eq!(statuses(&evidence), vec![Status::LogLimit]);
    assert_eq!(evidence.results()[0].log.len, 1000);
    assert!(matches!(
        gate(&inputs, Some(&evidence), &artifacts),
        Err(Refusal::NotPassed {
            status: Status::LogLimit,
            ..
        })
    ));
}

#[test]
fn checks_see_only_the_bound_environment() {
    let fx = Fixture::new();
    let group = fx.group();
    let worktree = fx.prepare(&group);
    let inputs = bind(
        &applied(&group, &worktree, "agent:a"),
        &worktree,
        requirements(vec![sh("env", "env")]),
    );
    let artifacts = fx.artifacts();
    let evidence = validate(&worktree, &inputs, &artifacts);
    let log = artifacts
        .read(&evidence.results()[0].log)
        .expect("read")
        .expect("log");
    let log = String::from_utf8(log).expect("utf8");
    assert!(log.contains("PROFILE=release"), "{log}");
    // Cargo sets CARGO_* for this test process; none may leak into a check.
    assert!(std::env::var("CARGO_PKG_NAME").is_ok());
    assert!(
        !log.contains("CARGO_"),
        "ambient environment leaked:\n{log}"
    );
}

#[test]
fn refuses_missing_or_corrupt_logs() {
    let fx = Fixture::new();
    let group = fx.group();
    let worktree = fx.prepare(&group);
    let inputs = bind(
        &applied(&group, &worktree, "agent:a"),
        &worktree,
        requirements(standard()),
    );
    let artifacts = fx.artifacts();
    let evidence = validate(&worktree, &inputs, &artifacts);
    let path = log_path(&artifacts, &evidence, 0);

    std::fs::write(&path, b"forged\n").expect("overwrite");
    assert_eq!(
        gate(&inputs, Some(&evidence), &artifacts),
        Err(Refusal::LogCorrupt {
            check: "build".into()
        })
    );
    // Publishing the same bytes again finds the damaged file and says so.
    assert!(matches!(
        run(&worktree, &inputs, &artifacts, &AtomicBool::new(false)),
        Err(Error::CorruptArtifact(_))
    ));

    std::fs::remove_file(&path).expect("remove");
    assert_eq!(
        gate(&inputs, Some(&evidence), &artifacts),
        Err(Refusal::LogMissing {
            check: "build".into()
        })
    );
}

fn log_path(artifacts: &FsArtifacts, evidence: &Evidence, index: usize) -> PathBuf {
    let digest = hex_digest(&evidence.results()[index].log.sha256);
    artifacts.dir().join(format!("sha256-{digest}"))
}

fn hex_digest(bytes: &[u8; 32]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn rejects_malformed_requirements() {
    let fx = Fixture::new();
    let group = fx.group();
    let worktree = fx.prepare(&group);
    let application = applied(&group, &worktree, "agent:a");
    let lock = || Lock::of("Cargo.lock", LOCK).expect("lock");
    let invalid = |req: Requirements| {
        matches!(
            Inputs::bind(&application, worktree.candidate(), lock(), req),
            Err(Error::Invalid(_))
        )
    };
    assert!(invalid(requirements(Vec::new())), "no checks");
    assert!(invalid(requirements(vec![
        sh("x", "true"),
        sh("x", "false")
    ])));
    let mut req = requirements(standard());
    req.environment.push(("PATH".into(), "/bin".into()));
    assert!(invalid(req), "duplicate environment name");
    let mut req = requirements(standard());
    req.max_log_bytes = 0;
    assert!(invalid(req), "zero log limit");
    assert!(Check::new("x", &[], SECOND).is_err());
    assert!(Check::new("x", &["true"], Duration::ZERO).is_err());
    assert!(Lock::of("../Cargo.lock", LOCK).is_err());
    assert!(Lock::of("/etc/passwd", LOCK).is_err());
}

#[test]
fn refuses_a_worktree_whose_files_differ_from_the_candidate() {
    let fx = Fixture::new();
    let group = fx.group();
    let worktree = fx.prepare(&group);
    let inputs = bind(
        &applied(&group, &worktree, "agent:a"),
        &worktree,
        requirements(standard()),
    );
    let artifacts = fx.artifacts();
    let never = AtomicBool::new(false);
    let objects = || fx.repo.git(&["count-objects", "-v"], b"");
    let before = objects();

    let a = worktree.path().join("a.txt");
    std::fs::write(&a, b"a1 edited\n").expect("edit");
    assert!(matches!(
        run(&worktree, &inputs, &artifacts, &never),
        Err(Error::Mismatch(Field::Tree))
    ));
    std::fs::write(&a, b"a1\n").expect("restore");

    let extra = worktree.path().join("extra.txt");
    std::fs::write(&extra, b"new\n").expect("add");
    assert!(matches!(
        run(&worktree, &inputs, &artifacts, &never),
        Err(Error::Mismatch(Field::Tree))
    ));
    std::fs::remove_file(&extra).expect("remove");

    assert!(validate(&worktree, &inputs, &artifacts).passed());
    assert_eq!(objects(), before, "reading the worktree wrote objects");
}

#[test]
fn a_check_that_changes_the_candidate_yields_no_evidence() {
    let fx = Fixture::new();
    let group = fx.group();
    let worktree = fx.prepare(&group);
    let checks = vec![sh("sneaky", "echo b0 > b.txt"), sh("combined", "true")];
    let inputs = bind(
        &applied(&group, &worktree, "agent:a"),
        &worktree,
        requirements(checks),
    );
    assert!(matches!(
        run(&worktree, &inputs, &fx.artifacts(), &AtomicBool::new(false)),
        Err(Error::TreeChanged)
    ));
}

#[test]
fn a_change_between_checks_stops_before_the_next_one_starts() {
    let fx = Fixture::new();
    let group = fx.group();
    let worktree = fx.prepare(&group);
    let mark = fx.repo.root.join("next-started");
    // The second check would restore the file, so start and end agree.
    let checks = vec![
        sh("generate", "echo b0 > b.txt"),
        sh("restore", "echo b1 > b.txt; touch \"$MARK\""),
    ];
    let mut req = requirements(checks);
    req.environment
        .push(("MARK".into(), mark.display().to_string()));
    let inputs = bind(&applied(&group, &worktree, "agent:a"), &worktree, req);
    assert!(matches!(
        run(&worktree, &inputs, &fx.artifacts(), &AtomicBool::new(false)),
        Err(Error::TreeChanged)
    ));
    assert!(!mark.exists(), "the next check started on a changed tree");
}

#[test]
fn a_probe_that_changes_the_candidate_runs_no_check() {
    let fx = Fixture::new();
    let group = fx.group();
    let worktree = fx.prepare(&group);
    let mark = fx.repo.root.join("check-started");
    let mut req = requirements(vec![sh("check", "touch \"$MARK\"")]);
    req.toolchain = Toolchain::new(sh("probe", "echo b0 > b.txt; echo tool 1.0"), "tool 1.0")
        .expect("toolchain");
    req.environment
        .push(("MARK".into(), mark.display().to_string()));
    let inputs = bind(&applied(&group, &worktree, "agent:a"), &worktree, req);
    assert!(matches!(
        run(&worktree, &inputs, &fx.artifacts(), &AtomicBool::new(false)),
        Err(Error::TreeChanged)
    ));
    assert!(
        !mark.exists(),
        "a check started after the probe changed the tree"
    );
}

#[test]
fn an_overlong_toolchain_probe_is_not_compared_as_a_prefix() {
    let fx = Fixture::new();
    let group = fx.group();
    let worktree = fx.prepare(&group);
    let mut req = requirements(standard());
    req.toolchain = Toolchain::new(sh("probe", "echo tool 1.0 WRONG"), "tool 1.0").expect("t");
    req.max_log_bytes = 8;
    let inputs = bind(&applied(&group, &worktree, "agent:a"), &worktree, req);
    assert!(matches!(
        run(&worktree, &inputs, &fx.artifacts(), &AtomicBool::new(false)),
        Err(Error::Mismatch(Field::Toolchain))
    ));
}

#[test]
fn an_exit_after_the_timeout_is_not_a_pass() {
    let fx = Fixture::new();
    let group = fx.group();
    let worktree = fx.prepare(&group);
    let late = Check::new(
        "late",
        &["sh", "-c", "sleep 0.05"],
        Duration::from_millis(1),
    )
    .expect("check");
    let inputs = bind(
        &applied(&group, &worktree, "agent:a"),
        &worktree,
        requirements(vec![late]),
    );
    let evidence = validate(&worktree, &inputs, &fx.artifacts());
    assert_eq!(statuses(&evidence), vec![Status::TimedOut]);
}
