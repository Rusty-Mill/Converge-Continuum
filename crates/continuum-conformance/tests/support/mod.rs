//! Shared harness: scratch directories, fixture drafts, and the publication routes
//! every invariant runs through.
#![allow(dead_code)]

use continuum_api::{ApiError, ChangeApi, IdempotencyKey, LocalCommandLog, LogError};
use continuum_kernel::{
    Annotations, ChangeId, Dependency, DependencyKind, FileMode, FileState, GitBase, GitObjectId,
    GitPath, Modification, Provenance, PublishedChange, WorkingChange,
};
use continuum_store::{ChangeStore, LocalChangeStore, Publication, StoreError};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

static NEXT: AtomicUsize = AtomicUsize::new(0);

/// A unique scratch directory removed on drop.
pub struct Scratch(PathBuf);

impl Scratch {
    pub fn new(name: &str) -> Self {
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("cc-conformance-{name}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch dir");
        Self(dir)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The ways a change reaches durable storage. Every invariant runs through each.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// `ChangeStore::publish` on `LocalChangeStore`.
    Store,
    /// `ChangeApi::publish` with an idempotency key, over the same store plus
    /// `LocalCommandLog`.
    Api,
}

pub const ROUTES: [Route; 2] = [Route::Store, Route::Api];

impl Route {
    pub fn name(self) -> &'static str {
        match self {
            Self::Store => "store",
            Self::Api => "api",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        ROUTES.into_iter().find(|r| r.name() == name)
    }
}

/// Route-independent failure classes the invariants assert on.
#[derive(Debug, PartialEq, Eq)]
pub enum Rejection {
    /// A parent or dependency is not stored.
    Missing(ChangeId),
    /// Stored bytes for this ID fail verification.
    Corrupt(ChangeId),
    /// A command-log binding record fails verification (API route only).
    LogCorrupt,
    /// The idempotency key already names a different change (API route only).
    KeyConflict,
    Other(String),
}

fn classify_store(error: StoreError) -> Rejection {
    match error {
        StoreError::MissingReference { missing, .. } => Rejection::Missing(missing),
        StoreError::Corrupt { id, .. } => Rejection::Corrupt(id),
        other => Rejection::Other(other.to_string()),
    }
}

fn classify_api(error: ApiError) -> Rejection {
    match error {
        ApiError::Store(e) => classify_store(e),
        ApiError::Log(LogError::Corrupt { .. }) => Rejection::LogCorrupt,
        ApiError::KeyConflict { .. } => Rejection::KeyConflict,
        other => Rejection::Other(other.to_string()),
    }
}

/// One opened publication route over `<root>/store` (and `<root>/log`).
pub enum Publisher {
    Store(LocalChangeStore),
    Api(ChangeApi<LocalChangeStore, LocalCommandLog>),
}

impl Publisher {
    /// Open (or reopen, modelling a restart) the route's adapters under `root`.
    pub fn open(route: Route, root: &Path) -> Self {
        let store = LocalChangeStore::open(root.join("store")).expect("open store");
        match route {
            Route::Store => Self::Store(store),
            Route::Api => {
                let log = LocalCommandLog::open(root.join("log")).expect("open log");
                Self::Api(ChangeApi::new(store, log))
            }
        }
    }

    /// Publish `draft`. The API route keys each command by the draft's identity,
    /// so a retry of the same content is a replay of the same command.
    pub fn publish(&self, draft: &WorkingChange) -> Result<Publication, Rejection> {
        self.publish_receipt(draft)
            .map(|(_, publication)| publication)
    }

    /// `publish`, also returning the ID the route itself reports.
    pub fn publish_receipt(
        &self,
        draft: &WorkingChange,
    ) -> Result<(ChangeId, Publication), Rejection> {
        let change = draft.publish().expect("valid draft");
        match self {
            Self::Store(store) => store
                .publish(&change)
                .map(|publication| (change.id().clone(), publication))
                .map_err(classify_store),
            Self::Api(api) => api
                .publish(&route_key(change.id()), draft)
                .map(|receipt| (receipt.id, receipt.publication))
                .map_err(classify_api),
        }
    }

    /// Read and verify `id`; `None` when it was never stored.
    pub fn get(&self, id: &ChangeId) -> Result<Option<PublishedChange>, Rejection> {
        match self {
            Self::Store(store) => store.get(id).map_err(classify_store),
            Self::Api(api) => match api.get(id) {
                Ok(change) => Ok(Some(change)),
                Err(ApiError::UnknownChange(_)) => Ok(None),
                Err(e) => Err(classify_api(e)),
            },
        }
    }
}

/// The idempotency key the API route uses for the change `id`.
pub fn route_key(id: &ChangeId) -> IdempotencyKey {
    IdempotencyKey::new(id.to_string()).expect("key")
}

/// A raw command-log view on the same directory as the API route's log.
pub fn raw_log(root: &Path) -> LocalCommandLog {
    LocalCommandLog::open(root.join("log")).expect("open log")
}

/// A raw store view on the same directory, for inspecting and damaging objects.
pub fn raw_store(root: &Path) -> LocalChangeStore {
    LocalChangeStore::open(root.join("store")).expect("open store")
}

pub fn id_of(draft: &WorkingChange) -> ChangeId {
    draft.publish().expect("valid draft").id().clone()
}

/// A deterministic draft distinguished by `seed`, with awkward but valid paths.
pub fn draft(seed: u32, parents: &[&ChangeId], deps: &[&ChangeId]) -> WorkingChange {
    let mut object = [0u8; 20];
    object[..4].copy_from_slice(&seed.to_be_bytes());
    object[19] = 0x5a;
    WorkingChange {
        base: GitBase {
            repository: "repo:conformance".into(),
            revision: GitObjectId::Sha1([0x11; 20]),
            tree: GitObjectId::Sha1([0x22; 20]),
        },
        modifications: vec![
            Modification {
                path: GitPath::new(*b"bin/\xff\n name").expect("path"),
                before: None,
                after: Some(FileState {
                    mode: FileMode::Regular,
                    object: GitObjectId::Sha1(object),
                }),
            },
            Modification {
                path: GitPath::new(*b"-dash/ space").expect("path"),
                before: Some(FileState {
                    mode: FileMode::Regular,
                    object: GitObjectId::Sha1([0x33; 20]),
                }),
                after: Some(FileState {
                    mode: FileMode::Executable,
                    object: GitObjectId::Sha1([0x33; 20]),
                }),
            },
        ],
        parents: parents.iter().map(|p| (*p).clone()).collect(),
        dependencies: deps
            .iter()
            .map(|d| Dependency {
                change: (*d).clone(),
                kind: DependencyKind::Required,
            })
            .collect(),
        provenance: Provenance {
            actor: "agent:conformance".into(),
            work_items: vec!["mill:#898".into()],
        },
        annotations: Annotations::default(),
    }
}

/// Drafts `0..count`, each a child of the previous one.
pub fn chain(count: u32) -> Vec<WorkingChange> {
    let mut out: Vec<WorkingChange> = Vec::new();
    for seed in 0..count {
        let parent = out.last().map(id_of);
        out.push(draft(seed, parent.as_ref().as_slice(), &[]));
    }
    out
}
