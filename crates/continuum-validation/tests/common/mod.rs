//! Shared fixture: a mainline with a lock file and two independent changes,
//! their candidates, and requirements whose checks need both changes.
#![allow(dead_code)]

#[path = "../../../continuum-worktree/tests/support/mod.rs"]
pub mod support;

use continuum_application::{Application, Attempt, Report, Strategy};
use continuum_closure::{Closure, resolve};
use continuum_ports::Principal;
use continuum_validation::{
    Check, Evidence, FsArtifacts, Inputs, Lock, Policy, Requirements, Scope, Toolchain, run,
};
use continuum_worktree::{CandidateWorktree, prepare};
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use support::{Memory, Repo, put};

pub const LOCK: &[u8] = b"# lock v1\n";
pub const SECOND: Duration = Duration::from_secs(1);

/// A mainline with a lock file, two independent changes and their candidates.
pub struct Fixture {
    pub repo: Repo,
    pub main: String,
    pub a: continuum_kernel::PublishedChange,
    pub b: continuum_kernel::PublishedChange,
}

impl Fixture {
    pub fn new() -> Self {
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

    pub fn closure(&self, at: &str, members: &[&continuum_kernel::PublishedChange]) -> Closure {
        let ids: Vec<_> = members.iter().map(|c| c.id().clone()).collect();
        resolve(&Memory::with(members), &self.repo.target(at), &ids).expect("closure")
    }

    pub fn group(&self) -> Closure {
        self.closure(&self.main, &[&self.a, &self.b])
    }

    pub fn prepare(&self, closure: &Closure) -> CandidateWorktree {
        prepare(&self.repo.dir(), &self.repo.scratch(), closure).expect("prepare")
    }

    pub fn artifacts(&self) -> FsArtifacts {
        FsArtifacts::open(&self.repo.root.join("artifacts")).expect("artifacts")
    }
}

pub fn applied(closure: &Closure, worktree: &CandidateWorktree, actor: &str) -> Application {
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

pub fn sh(name: &str, script: &str) -> Check {
    Check::new(name, &["sh", "-c", script], 10 * SECOND).expect("check")
}

pub fn requirements(checks: Vec<Check>) -> Requirements {
    Requirements {
        toolchain: Toolchain::new(sh("probe", "echo tool 1.0"), "tool 1.0").expect("toolchain"),
        tools: Vec::new(),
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
pub fn standard() -> Vec<Check> {
    vec![
        sh("build", "grep -q a1 a.txt && echo built"),
        sh("combined", "grep -q a1 a.txt && grep -q b1 b.txt"),
    ]
}

pub fn bind(application: &Application, worktree: &CandidateWorktree, req: Requirements) -> Inputs {
    let lock = Lock::of("Cargo.lock", LOCK).expect("lock");
    Inputs::bind(application, worktree.candidate(), lock, req).expect("bind")
}

pub fn validate(
    worktree: &CandidateWorktree,
    inputs: &Inputs,
    artifacts: &FsArtifacts,
) -> Evidence {
    run(worktree, inputs, artifacts, &AtomicBool::new(false)).expect("run")
}
