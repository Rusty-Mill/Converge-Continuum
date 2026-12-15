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

use continuum_git::{Error as GitError, ObjectFormat, ObjectKind, ObjectReader};

/// In-memory Git object database (SHA-1) for tests. Blobs are kind-only: the
/// classifier never reads blob contents.
#[derive(Default)]
pub struct MemoryGit {
    objects: BTreeMap<GitObjectId, (ObjectKind, Vec<u8>)>,
}

impl MemoryGit {
    /// Load `kind hex-id hex-bytes` lines (`-` bytes for a kind-only blob).
    pub fn load(text: &str) -> Self {
        let mut git = Self::default();
        for line in text.lines().filter(|l| !l.starts_with('#')) {
            let mut cols = line.split(' ');
            let (kind, id, data) = (cols.next(), cols.next(), cols.next());
            let kind = match kind.expect("kind") {
                "blob" => ObjectKind::Blob,
                "tree" => ObjectKind::Tree,
                "commit" => ObjectKind::Commit,
                other => panic!("kind {other}"),
            };
            let id = GitObjectId::from_hex(1, id.expect("id")).expect("sha1");
            let bytes = match data.expect("data") {
                "-" => Vec::new(),
                hex => (0..hex.len())
                    .step_by(2)
                    .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("hex"))
                    .collect(),
            };
            git.objects.insert(id, (kind, bytes));
        }
        git
    }

    pub fn blob(&mut self, id: &GitObjectId) {
        self.objects
            .insert(id.clone(), (ObjectKind::Blob, Vec::new()));
    }

    fn put(&mut self, kind: ObjectKind, bytes: Vec<u8>) -> GitObjectId {
        let id = ObjectFormat::Sha1.object_id(kind, &bytes);
        self.objects.insert(id.clone(), (kind, bytes));
        id
    }

    /// Build the tree holding exactly `files` (path, state); returns its ID.
    pub fn tree(&mut self, files: &[(&[u8], &FileState)]) -> GitObjectId {
        let mut entries: BTreeMap<Vec<u8>, (bool, Vec<u8>, GitObjectId)> = BTreeMap::new();
        let mut dirs: BTreeMap<Vec<u8>, Vec<(&[u8], &FileState)>> = BTreeMap::new();
        for (path, state) in files {
            match path.iter().position(|b| *b == b'/') {
                Some(at) => dirs
                    .entry(path[..at].to_vec())
                    .or_default()
                    .push((&path[at + 1..], state)),
                None => {
                    let mode: &[u8] = match state.mode {
                        FileMode::Regular => b"100644",
                        FileMode::Executable => b"100755",
                        FileMode::Symlink => b"120000",
                        FileMode::Gitlink => b"160000",
                    };
                    if state.mode != FileMode::Gitlink {
                        self.blob(&state.object);
                    }
                    entries.insert(path.to_vec(), (false, mode.to_vec(), state.object.clone()));
                }
            }
        }
        for (name, inner) in dirs {
            let id = self.tree(&inner);
            let mut key = name.clone();
            key.push(b'/');
            entries.insert(key, (true, b"40000".to_vec(), id));
        }
        // Git orders entries by name, comparing a directory as `name/`.
        let mut bytes = Vec::new();
        for (key, (is_dir, mode, id)) in entries {
            let name = if is_dir {
                &key[..key.len() - 1]
            } else {
                &key[..]
            };
            bytes.extend_from_slice(&mode);
            bytes.push(b' ');
            bytes.extend_from_slice(name);
            bytes.push(0);
            bytes.extend_from_slice(id.as_bytes());
        }
        self.put(ObjectKind::Tree, bytes)
    }

    pub fn commit(&mut self, tree: &GitObjectId) -> GitObjectId {
        let hex: String = tree.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
        let body = format!(
            "tree {hex}\nauthor A <a@example> 0 +0000\ncommitter A <a@example> 0 +0000\n\nresult\n"
        );
        self.put(ObjectKind::Commit, body.into_bytes())
    }
}

impl ObjectReader for MemoryGit {
    fn format(&self) -> ObjectFormat {
        ObjectFormat::Sha1
    }
    fn read(&mut self, id: &GitObjectId) -> Result<Option<(ObjectKind, Vec<u8>)>, GitError> {
        Ok(self.objects.get(id).cloned())
    }
    fn kind(&mut self, id: &GitObjectId) -> Result<Option<ObjectKind>, GitError> {
        Ok(self.objects.get(id).map(|(kind, _)| *kind))
    }
}
