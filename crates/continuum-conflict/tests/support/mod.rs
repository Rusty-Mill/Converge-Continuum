//! Shared helpers: an in-memory change store and small change builders.
#![allow(dead_code)]

use continuum_closure::Target;
use continuum_kernel::*;
use continuum_store::{ChangeStore, Publication, StoreError};
use std::{collections::BTreeMap, sync::Mutex};

/// In-memory port with no reference checks, so tests can model missing changes.
#[derive(Default)]
pub struct Memory(Mutex<BTreeMap<ChangeId, PublishedChange>>);
impl Memory {
    pub fn with(changes: &[&PublishedChange]) -> Self {
        let memory = Self::default();
        for change in changes {
            memory
                .0
                .lock()
                .expect("lock")
                .insert(change.id().clone(), (*change).clone());
        }
        memory
    }
}
impl ChangeStore for Memory {
    fn publish(&self, change: &PublishedChange) -> Result<Publication, StoreError> {
        self.0
            .lock()
            .expect("lock")
            .insert(change.id().clone(), change.clone());
        Ok(Publication::Created)
    }
    fn get(&self, id: &ChangeId) -> Result<Option<PublishedChange>, StoreError> {
        Ok(self.0.lock().expect("lock").get(id).cloned())
    }
}

pub fn state(object: GitObjectId) -> Option<FileState> {
    Some(FileState {
        mode: FileMode::Regular,
        object,
    })
}

/// Publish a change against `base` with exact transitions and dependencies.
pub fn publish(
    repository: &str,
    base: (GitObjectId, GitObjectId),
    modifications: Vec<Modification>,
    dependencies: Vec<Dependency>,
    actor: &str,
) -> PublishedChange {
    WorkingChange {
        base: GitBase {
            repository: repository.into(),
            revision: base.0,
            tree: base.1,
        },
        modifications,
        parents: vec![],
        dependencies,
        provenance: Provenance {
            actor: actor.into(),
            work_items: vec!["mill:902".into()],
        },
        annotations: Annotations::default(),
    }
    .publish()
    .expect("valid change")
}

pub fn target(repository: &str, revision: GitObjectId) -> Target {
    Target {
        repository: repository.into(),
        revision,
    }
}
