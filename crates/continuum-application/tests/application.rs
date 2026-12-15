//! The application state machine: identity, stale-base rejection, retries.

use continuum_application::*;
use continuum_closure::{Closure, Target, resolve};
use continuum_kernel::{
    Annotations, ChangeId, Dependency, DependencyKind, FileMode, FileState, GitBase, GitObjectId,
    GitPath, Modification, Provenance, PublishedChange, WorkingChange,
};
use continuum_ports::{EvidenceRef, Principal};
use continuum_store::{ChangeStore, Publication, StoreError};
use std::collections::BTreeMap;
use std::sync::Mutex;

const MILL: &str = "repo:mill";

#[derive(Default)]
struct Memory(Mutex<BTreeMap<ChangeId, PublishedChange>>);
impl ChangeStore for Memory {
    fn publish(&self, change: &PublishedChange) -> Result<Publication, StoreError> {
        let mut map = self.0.lock().expect("lock");
        map.insert(change.id().clone(), change.clone());
        Ok(Publication::Created)
    }
    fn get(&self, id: &ChangeId) -> Result<Option<PublishedChange>, StoreError> {
        Ok(self.0.lock().expect("lock").get(id).cloned())
    }
}

fn commit(byte: u8) -> GitObjectId {
    GitObjectId::Sha1([byte; 20])
}

fn change(blob: u8, path: &str, dependencies: Vec<Dependency>) -> PublishedChange {
    WorkingChange {
        base: GitBase {
            repository: MILL.into(),
            revision: commit(0x11),
            tree: commit(0x22),
        },
        modifications: vec![Modification {
            path: GitPath::new(path.as_bytes().to_vec()).expect("path"),
            before: None,
            after: Some(FileState {
                mode: FileMode::Regular,
                object: commit(blob),
            }),
        }],
        parents: vec![],
        dependencies,
        provenance: Provenance {
            actor: "agent:application-test".into(),
            work_items: vec!["mill:906".into()],
        },
        annotations: Annotations::default(),
    }
    .publish()
    .expect("publish")
}

/// `b` requires `a`; closures over `b` at any target revision.
struct Fixture {
    store: Memory,
    a: PublishedChange,
    b: PublishedChange,
    c: PublishedChange,
}

fn fixture() -> Fixture {
    let a = change(1, "src/a.rs", vec![]);
    let required = Dependency {
        change: a.id().clone(),
        kind: DependencyKind::Required,
    };
    let b = change(2, "src/b.rs", vec![required]);
    let c = change(3, "src/c.rs", vec![]);
    let store = Memory::default();
    for published in [&a, &b, &c] {
        store.publish(published).expect("store");
    }
    Fixture { store, a, b, c }
}

fn closure(f: &Fixture, roots: &[&PublishedChange], at: u8) -> Closure {
    let target = Target {
        repository: MILL.into(),
        revision: commit(at),
    };
    let roots: Vec<ChangeId> = roots.iter().map(|c| c.id().clone()).collect();
    resolve(&f.store, &target, &roots).expect("closure")
}

fn strategy() -> Strategy {
    Strategy::new("exact-path", "git version 2.43.0").expect("strategy")
}

fn actor() -> Principal {
    Principal::new("agent:applier").expect("principal")
}

fn applied() -> Report {
    Report::Applied {
        tree: commit(0x99),
        evidence: vec![EvidenceRef([5; 32])],
    }
}

fn policy(max: u32) -> RetryPolicy {
    RetryPolicy::new(max).expect("policy")
}

#[test]
fn identity_is_derived_from_every_input() {
    let f = fixture();
    let on_11 = closure(&f, &[&f.b], 0x11);
    let first = Attempt::begin(&on_11, strategy(), actor());
    assert_eq!(first.id(), Attempt::begin(&on_11, strategy(), actor()).id());
    let other_tool = Strategy::new("exact-path", "git version 2.44.0").expect("strategy");
    assert_ne!(first.id(), Attempt::begin(&on_11, other_tool, actor()).id());
    let other_actor = Principal::new("agent:other").expect("principal");
    assert_ne!(
        first.id(),
        Attempt::begin(&on_11, strategy(), other_actor).id()
    );
    let on_12 = closure(&f, &[&f.b], 0x12);
    assert_ne!(first.id(), Attempt::begin(&on_12, strategy(), actor()).id());
    assert!(
        first
            .id()
            .to_string()
            .starts_with("cc-application:v1:sha256:")
    );
}

#[test]
fn an_applied_record_keeps_exact_inputs_and_result() {
    let f = fixture();
    let on_11 = closure(&f, &[&f.b], 0x11);
    let attempt = Attempt::begin(&on_11, strategy(), actor());
    let id = attempt.id().clone();
    let app = attempt.finish(&commit(0x11), applied()).expect("finish");
    assert_eq!(app.id(), &id);
    assert_eq!(app.repository(), MILL);
    assert_eq!(app.closure(), on_11.id());
    assert_eq!(app.members(), [f.a.id().clone(), f.b.id().clone()]);
    assert_eq!(app.expected_base(), &commit(0x11));
    assert_eq!(app.strategy().tool(), "git version 2.43.0");
    assert_eq!(app.actor(), &actor());
    assert_eq!((app.attempt(), app.retry_of()), (1, None));
    assert_eq!(
        app.outcome(),
        &Outcome::Applied {
            tree: commit(0x99),
            evidence: vec![EvidenceRef([5; 32])]
        }
    );
}

#[test]
fn a_stale_base_is_rejected_whatever_the_applier_reports() {
    let f = fixture();
    let attempt = Attempt::begin(&closure(&f, &[&f.b], 0x11), strategy(), actor());
    let app = attempt.finish(&commit(0x12), applied()).expect("finish");
    assert_eq!(
        app.outcome(),
        &Outcome::StaleBase {
            actual: commit(0x12)
        }
    );
}

#[test]
fn a_retry_is_a_new_identity_over_the_same_source_changes() {
    let f = fixture();
    let before: Vec<Vec<u8>> = [&f.a, &f.b].map(|c| c.canonical_bytes().to_vec()).to_vec();
    let first = Attempt::begin(&closure(&f, &[&f.b], 0x11), strategy(), actor())
        .finish(&commit(0x12), applied())
        .expect("stale");
    let on_12 = closure(&f, &[&f.b], 0x12);
    let retry = first.retry(policy(3), &on_12, actor()).expect("retry");
    assert_ne!(retry.id(), first.id());
    assert_eq!(retry.expected_base(), &commit(0x12));
    let second = retry.finish(&commit(0x12), applied()).expect("finish");
    assert_eq!((second.attempt(), second.retry_of()), (2, Some(first.id())));
    assert_eq!(second.members(), first.members());
    let stored = |c: &PublishedChange| {
        f.store
            .get(c.id())
            .expect("get")
            .expect("stored")
            .canonical_bytes()
            .to_vec()
    };
    assert_eq!(
        [&f.a, &f.b].map(stored).to_vec(),
        before,
        "source bytes never change"
    );
    assert!(matches!(second.outcome(), Outcome::Applied { .. }));
}

#[test]
fn retries_are_refused_when_they_cannot_help() {
    let f = fixture();
    let on_11 = closure(&f, &[&f.b], 0x11);
    let on_12 = closure(&f, &[&f.b], 0x12);
    let finish = |report: Report| {
        Attempt::begin(&on_11, strategy(), actor())
            .finish(&commit(0x11), report)
            .expect("finish")
    };
    let done = finish(applied());
    assert_eq!(
        done.retry(policy(3), &on_12, actor()),
        Err(Error::AlreadyApplied)
    );

    let conflict = Conflict {
        change: f.b.id().clone(),
        path: GitPath::new(*b"src/b.rs").expect("path"),
    };
    let conflicted = finish(Report::Conflicted(vec![conflict]));
    assert_eq!(
        conflicted.retry(policy(3), &on_11, actor()),
        Err(Error::SameBase)
    );
    assert!(conflicted.retry(policy(3), &on_12, actor()).is_ok());
    assert_eq!(
        conflicted.retry(policy(1), &on_12, actor()),
        Err(Error::AttemptsExhausted { max: 1 })
    );
    let wider = closure(&f, &[&f.b, &f.c], 0x12);
    assert_eq!(
        conflicted.retry(policy(3), &wider, actor()),
        Err(Error::MembersChanged)
    );

    let failed = finish(Report::Failed("git exited 128".into()));
    assert!(
        failed.retry(policy(3), &on_11, actor()).is_ok(),
        "a failure may retry in place"
    );
}

#[test]
fn attempts_chain_until_the_policy_is_spent() {
    let f = fixture();
    let on_11 = closure(&f, &[&f.b], 0x11);
    let mut app = Attempt::begin(&on_11, strategy(), actor())
        .finish(&commit(0x11), Report::Failed("transient".into()))
        .expect("finish");
    for expected in 2..=3 {
        let next = app.retry(policy(3), &on_11, actor()).expect("retry");
        let previous = app.id().clone();
        app = next
            .finish(&commit(0x11), Report::Failed("transient".into()))
            .expect("finish");
        assert_eq!((app.attempt(), app.retry_of()), (expected, Some(&previous)));
    }
    assert_eq!(
        app.retry(policy(3), &on_11, actor()),
        Err(Error::AttemptsExhausted { max: 3 })
    );
}

#[test]
fn reports_are_validated() {
    let f = fixture();
    let on_11 = closure(&f, &[&f.b], 0x11);
    let begin = || Attempt::begin(&on_11, strategy(), actor());
    assert_eq!(
        begin().finish(&commit(0x11), Report::Conflicted(vec![])),
        Err(Error::NoConflicts)
    );
    assert_eq!(
        begin().finish(&commit(0x11), Report::Failed(String::new())),
        Err(Error::InvalidText("failure reason"))
    );
    let path = |p: &[u8]| GitPath::new(p.to_vec()).expect("path");
    let conflict = |p: &[u8]| Conflict {
        change: f.b.id().clone(),
        path: path(p),
    };
    let app = begin()
        .finish(
            &commit(0x11),
            Report::Conflicted(vec![conflict(b"z"), conflict(b"a"), conflict(b"z")]),
        )
        .expect("finish");
    assert_eq!(
        app.outcome(),
        &Outcome::Conflicted(vec![conflict(b"a"), conflict(b"z")])
    );
    assert!(Strategy::new("", "git").is_err());
    assert!(Strategy::new("exact", "git\n2.43").is_err());
    assert!(RetryPolicy::new(0).is_none());
}
