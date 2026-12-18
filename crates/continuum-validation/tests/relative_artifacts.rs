//! A relative artifact directory resolves against the caller's directory, not
//! the worktree Git runs in. Its own test binary, holding one test, because it
//! changes the process's current directory: do not add a second `#[test]` here.
#[path = "../../continuum-worktree/tests/support/mod.rs"]
mod support;

use continuum_application::{Attempt, Report, Strategy};
use continuum_closure::resolve;
use continuum_ports::Principal;
use continuum_validation::{
    Check, FsArtifacts, Inputs, Lock, Policy, Requirements, Scope, Toolchain, gate, run,
};
use continuum_worktree::prepare;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use support::{Memory, Repo, put};

#[test]
fn a_relative_artifact_directory_resolves_against_the_caller() {
    let repo = Repo::new();
    let m0 = repo.commit(None, &[put("100644", "Cargo.lock", b"lock\n")]);
    let feature = repo.commit(Some(&m0), &[put("100644", "new.txt", b"n\n")]);
    repo.set_main(&m0);
    let change = repo.change(&feature, &[]);
    let closure = resolve(
        &Memory::with(&[&change]),
        &repo.target(&m0),
        &[change.id().clone()],
    )
    .expect("closure");
    let worktree = prepare(&repo.dir(), &repo.scratch(), &closure).expect("prepare");
    let candidate = worktree.candidate();
    let application = Attempt::begin(
        &closure,
        Strategy::new("exact-path", "git").expect("strategy"),
        Principal::new("agent:a").expect("principal"),
    )
    .finish(
        &candidate.base_revision,
        Report::Applied {
            tree: candidate.tree.clone(),
            evidence: Vec::new(),
        },
    )
    .expect("finish");
    let check = |script: &str| {
        Check::new("c", &["sh", "-c", script], Duration::from_secs(10)).expect("check")
    };
    let requirements = Requirements {
        toolchain: Toolchain::new(check("echo t"), "t").expect("toolchain"),
        tools: Vec::new(),
        environment: vec![("PATH".into(), std::env::var("PATH").expect("PATH"))],
        policy: Policy::new("default", "1").expect("policy"),
        scope: Scope::Full,
        checks: vec![check("test -f new.txt")],
        max_log_bytes: 4096,
    };
    let lock = Lock::of("Cargo.lock", b"lock\n").expect("lock");
    let inputs = Inputs::bind(&application, candidate, lock, requirements).expect("bind");

    std::env::set_current_dir(&repo.root).expect("chdir");
    let artifacts = FsArtifacts::open(Path::new("artifacts")).expect("artifacts");
    assert!(artifacts.dir().is_absolute());
    let evidence = run(&worktree, &inputs, &artifacts, &AtomicBool::new(false)).expect("run");
    assert!(gate(&inputs, Some(&evidence), &artifacts).is_ok());
    assert!(!worktree.path().join("artifacts").exists());
}
