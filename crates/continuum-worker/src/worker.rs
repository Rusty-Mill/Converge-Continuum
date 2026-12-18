//! The replaceable worker interface and the local worker.

use continuum_coordinator::{Lease, Name};
use continuum_validation::{Evidence, FsArtifacts};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::{fmt, io};

use crate::task::{Capabilities, Task};

/// One attempt handed to a worker.
///
/// It carries no journal, coordinator or promotion handle: a worker can only
/// return evidence, and the pool decides what to record and report.
#[derive(Clone, Debug)]
pub struct Assignment {
    /// The attempt this run belongs to. Informational: the pool checks it.
    pub lease: Lease,
    pub task: Arc<Task>,
    /// A fresh, empty directory for this attempt only. The pool deletes it
    /// once the attempt is settled.
    pub workspace: PathBuf,
    /// Where the run must write its logs: an [`FsArtifacts`] directory inside
    /// `workspace`. The pool reads and verifies them from here.
    pub logs: PathBuf,
}

/// Why a worker returned no evidence.
#[derive(Debug)]
pub enum WorkerError {
    /// The candidate could not be materialized.
    Prepare(continuum_worktree::Error),
    /// The run produced no evidence (mismatch, cancel, spawn or I/O failure).
    Run(continuum_validation::Error),
    /// The disposable candidate could not be removed.
    Cleanup(continuum_worktree::Error),
    Io {
        op: &'static str,
        path: PathBuf,
        source: io::Error,
    },
}

impl WorkerError {
    /// Short reason recorded on the failed attempt.
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Prepare(_) => "prepare-failed",
            Self::Run(continuum_validation::Error::Canceled) => "canceled",
            Self::Run(continuum_validation::Error::TreeChanged) => "tree-changed",
            Self::Run(continuum_validation::Error::Mismatch(_)) => "input-mismatch",
            Self::Run(_) => "run-failed",
            Self::Cleanup(_) => "cleanup-failed",
            Self::Io { .. } => "workspace-io",
        }
    }
}

impl fmt::Display for WorkerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Prepare(e) => write!(f, "worker: prepare: {e}"),
            Self::Run(e) => write!(f, "worker: run: {e}"),
            Self::Cleanup(e) => write!(f, "worker: cleanup: {e}"),
            Self::Io { op, path, source } => {
                write!(f, "worker: {op} {}: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for WorkerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Prepare(e) | Self::Cleanup(e) => Some(e),
            Self::Run(e) => Some(e),
            Self::Io { source, .. } => Some(source),
        }
    }
}

/// Something that runs assignments. The pool holds it behind an `Arc` and calls
/// it from its own thread per attempt, so a run that panics loses nothing but
/// that attempt. Implementations decide where the work happens; the pool only
/// sees the evidence.
pub trait Worker: Send + Sync {
    /// Stable name, used in leases. Unique within a pool.
    fn name(&self) -> &Name;

    fn capabilities(&self) -> Capabilities;

    /// Run `assignment` until done or until `cancel` is set.
    fn execute(
        &self,
        assignment: &Assignment,
        cancel: &AtomicBool,
    ) -> Result<Evidence, WorkerError>;
}

/// A worker on this machine: a fresh Git worktree for the candidate inside the
/// attempt's workspace, the bounded `continuum-validation` runner, then the
/// worktree removed. It reads the repository's objects and never writes refs,
/// the main work tree or its index.
#[derive(Debug)]
pub struct LocalWorker {
    name: Name,
    repo: PathBuf,
    capabilities: Capabilities,
}

impl LocalWorker {
    /// A worker over the authoritative repository at `repo`.
    pub fn new(name: Name, repo: &Path, capabilities: Capabilities) -> Self {
        Self {
            name,
            repo: repo.to_path_buf(),
            capabilities,
        }
    }
}

impl Worker for LocalWorker {
    fn name(&self) -> &Name {
        &self.name
    }

    fn capabilities(&self) -> Capabilities {
        self.capabilities
    }

    fn execute(
        &self,
        assignment: &Assignment,
        cancel: &AtomicBool,
    ) -> Result<Evidence, WorkerError> {
        let logs = FsArtifacts::open(&assignment.logs).map_err(|e| WorkerError::Io {
            op: e.op,
            path: e.path,
            source: e.source,
        })?;
        let worktree = continuum_worktree::prepare(
            &self.repo,
            &assignment.workspace,
            &assignment.task.closure,
        )
        .map_err(WorkerError::Prepare)?;
        let ran = continuum_validation::run(&worktree, &assignment.task.inputs, &logs, cancel);
        let removed = worktree.remove();
        let evidence = ran.map_err(WorkerError::Run)?;
        removed.map_err(WorkerError::Cleanup)?;
        Ok(evidence)
    }
}
