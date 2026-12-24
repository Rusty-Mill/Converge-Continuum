//! What a host lets callers run, and how a task name at a revision becomes a
//! pool [`Task`].

use continuum_application::{Attempt, Report, Strategy};
use continuum_closure::{Target, resolve};
use continuum_git::{GitCli, hex, import_commit, read_file};
use continuum_kernel::{ChangeId, GitPath, PublishedChange};
use continuum_ports::{Limits, Principal, RepositoryId, SourceRevision, TaskName};
use continuum_store::{ChangeStore, Publication, StoreError};
use continuum_validation::{Inputs, Lock, Requirements};
use continuum_worktree::plan_candidate;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::{fmt, io};

use crate::task::{Admission, Task};

/// Who applied a revision to its parent. Fixed, not the submitter, so equal
/// tasks from different callers are one pool job.
const ACTOR: &str = "continuum-worker:catalog";
const STRATEGY: &str = "exact-path";

/// One task a host registers: everything but the revision it runs at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Definition {
    /// The commands, toolchain, environment and policy. A caller chooses none
    /// of them.
    pub requirements: Requirements,
    /// Path of the dependency lock file, read at the submitted revision.
    pub lock: String,
    /// How the pool schedules it. `needs` must be empty: a definition is not
    /// tied to other jobs.
    pub admission: Admission,
    /// The least a caller must allow. A submission with smaller limits is
    /// refused; the limits are not enforced on the running processes.
    pub needs: Limits,
}

/// Why a definition was not registered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CatalogError {
    /// The name is taken. Definitions are never replaced silently.
    Duplicate(TaskName),
    /// The lock path is not a relative path inside the repository.
    LockPath(String),
    /// The admission names prerequisite jobs.
    Prerequisites,
}

impl fmt::Display for CatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Duplicate(name) => write!(f, "catalog: task {name} is already registered"),
            Self::LockPath(path) => write!(f, "catalog: invalid lock path {path:?}"),
            Self::Prerequisites => f.write_str("catalog: a definition cannot name prerequisites"),
        }
    }
}

impl std::error::Error for CatalogError {}

/// The tasks a host serves for one repository, by name.
#[derive(Clone, Debug)]
pub struct Catalog {
    repository: RepositoryId,
    repo: PathBuf,
    tasks: BTreeMap<TaskName, (GitPath, Definition)>,
}

/// Why a name at a revision gave no task. Nothing was written either way.
#[derive(Debug)]
pub(crate) enum Unresolved {
    /// The request cannot be served as stated.
    Refused(String),
    /// The repository could not be read.
    Unavailable(String),
}

impl Catalog {
    /// An empty catalog for `repository`, whose Git repository is at `repo`:
    /// the one the pool's workers run on.
    pub fn new(repository: RepositoryId, repo: &Path) -> Self {
        Self {
            repository,
            repo: repo.to_path_buf(),
            tasks: BTreeMap::new(),
        }
    }

    /// Serve `definition` as `name`.
    pub fn register(&mut self, name: TaskName, definition: Definition) -> Result<(), CatalogError> {
        if self.tasks.contains_key(&name) {
            return Err(CatalogError::Duplicate(name));
        }
        if !definition.admission.needs.is_empty() {
            return Err(CatalogError::Prerequisites);
        }
        let path = GitPath::new(definition.lock.as_bytes())
            .ok()
            .filter(|_| Lock::of(&definition.lock, b"").is_ok())
            .ok_or_else(|| CatalogError::LockPath(definition.lock.clone()))?;
        self.tasks.insert(name, (path, definition));
        Ok(())
    }

    /// The pool task for `name` at `at`: the revision as one change on its first
    /// parent, so the candidate is exactly the revision's tree, under the
    /// registered requirements. Reads the repository; writes nothing.
    pub(crate) fn resolve(
        &self,
        at: &SourceRevision,
        name: &TaskName,
        limits: Limits,
    ) -> Result<(Task, Admission), Unresolved> {
        let (path, definition) = self
            .tasks
            .get(name)
            .filter(|_| at.repository == self.repository)
            .ok_or_else(|| {
                Unresolved::Refused(format!("task {name} is not offered on {}", at.repository))
            })?;
        let needs = definition.needs;
        if limits.cpu_seconds() < needs.cpu_seconds() || limits.memory_mib() < needs.memory_mib() {
            return Err(Unresolved::Refused(format!(
                "task {name} needs at least {} cpu_seconds and {} memory_mib",
                needs.cpu_seconds(),
                needs.memory_mib()
            )));
        }
        let mut git = GitCli::open(&self.repo).map_err(git_error)?;
        let imported = import_commit(&mut git, self.repository.as_str(), &at.revision, &[])
            .map_err(git_error)?;
        let lock = read_file(&mut git, &imported.source.result_tree, path)
            .map_err(git_error)?
            .ok_or_else(|| {
                Unresolved::Refused(format!(
                    "revision {} has no lock file {}",
                    hex(&at.revision),
                    definition.lock
                ))
            })?;
        let change = imported.change.publish().map_err(refused)?;
        let target = Target {
            repository: self.repository.as_str().to_owned(),
            revision: change.manifest().base().revision.clone(),
        };
        let root = change.id().clone();
        let closure = resolve(&Single(change), &target, &[root]).map_err(refused)?;
        let candidate = plan_candidate(&self.repo, &closure).map_err(|e| match e {
            continuum_worktree::Error::Read(e) => git_error(e),
            e @ (continuum_worktree::Error::Io(_) | continuum_worktree::Error::Command { .. }) => {
                Unresolved::Unavailable(e.to_string())
            }
            e => refused(e),
        })?;
        let strategy = Strategy::new(STRATEGY, candidate.git_version.as_str()).map_err(refused)?;
        let actor = Principal::new(ACTOR).map_err(refused)?;
        let application = Attempt::begin(&closure, strategy, actor)
            .finish(
                &candidate.base_revision,
                Report::Applied {
                    tree: candidate.tree.clone(),
                    evidence: Vec::new(),
                },
            )
            .map_err(refused)?;
        let lock = Lock::of(&definition.lock, &lock).map_err(refused)?;
        let inputs = Inputs::bind(
            &application,
            &candidate,
            lock,
            definition.requirements.clone(),
        )
        .map_err(refused)?;
        Ok((Task { closure, inputs }, definition.admission.clone()))
    }
}

fn refused(e: impl fmt::Display) -> Unresolved {
    Unresolved::Refused(e.to_string())
}

/// Failing to read is the host's trouble; what was read being unusable is the
/// request's.
fn git_error(e: continuum_git::Error) -> Unresolved {
    use continuum_git::Error;
    match e {
        Error::Io(_) | Error::Git(_) | Error::CorruptObject(_) => {
            Unresolved::Unavailable(e.to_string())
        }
        e => refused(e),
    }
}

/// A read-only store holding the one change a revision is.
struct Single(PublishedChange);

impl ChangeStore for Single {
    fn publish(&self, _: &PublishedChange) -> Result<Publication, StoreError> {
        Err(StoreError::Io {
            op: "publish to a read-only view",
            path: PathBuf::new(),
            source: io::ErrorKind::Unsupported.into(),
        })
    }

    fn get(&self, id: &ChangeId) -> Result<Option<PublishedChange>, StoreError> {
        Ok((self.0.id() == id).then(|| self.0.clone()))
    }
}
