//! Published changes and closures shared by the application tests.
// Each test binary uses a different subset.
#![allow(dead_code)]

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

pub const MILL: &str = "repo:mill";

#[derive(Default)]
pub struct Memory(Mutex<BTreeMap<ChangeId, PublishedChange>>);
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

pub fn commit(byte: u8) -> GitObjectId {
    GitObjectId::Sha1([byte; 20])
}

pub fn change(blob: u8, path: &str, dependencies: Vec<Dependency>) -> PublishedChange {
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
pub struct Fixture {
    pub store: Memory,
    pub a: PublishedChange,
    pub b: PublishedChange,
    pub c: PublishedChange,
}

pub fn fixture() -> Fixture {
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

pub fn closure(f: &Fixture, roots: &[&PublishedChange], at: u8) -> Closure {
    let target = Target {
        repository: MILL.into(),
        revision: commit(at),
    };
    let roots: Vec<ChangeId> = roots.iter().map(|c| c.id().clone()).collect();
    resolve(&f.store, &target, &roots).expect("closure")
}

pub fn strategy() -> Strategy {
    Strategy::new("exact-path", "git version 2.43.0").expect("strategy")
}

pub fn actor() -> Principal {
    Principal::new("agent:applier").expect("principal")
}

pub fn applied() -> Report {
    Report::Applied {
        tree: commit(0x99),
        evidence: vec![EvidenceRef([5; 32])],
    }
}

pub fn policy(max: u32) -> RetryPolicy {
    RetryPolicy::new(max).expect("policy")
}

/// A conflict of `b` at `path`.
pub fn conflict(f: &Fixture, path: &[u8]) -> Conflict {
    Conflict {
        change: f.b.id().clone(),
        path: GitPath::new(path.to_vec()).expect("path"),
    }
}
