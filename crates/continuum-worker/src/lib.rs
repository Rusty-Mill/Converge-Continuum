//! Local validation workers for Converge Continuum. See `docs/worker-v1.md`.
//!
//! A [`Pool`] is one coordinator (`continuum-coordinator`) and a small set of
//! [`Worker`]s. The pool claims queued jobs, hands each attempt to an idle
//! worker on its own thread, and settles the result: it records complete,
//! exact, intact evidence (`continuum-validation`) and reports the attempt to
//! the coordinator. Workers never touch the journal or the coordinator and hold
//! no promotion credential. [`LocalWorker`] materializes the candidate in a
//! fresh disposable worktree (`continuum-worktree`) and runs the bounded
//! validation runner there.
#![forbid(unsafe_code)]

mod pool;
mod report;
mod task;
mod worker;

pub use pool::{Config, MAX_WORKERS, Pool, Progress, Settled, WORK};
pub use report::{REPORT_SCHEMA, WorkerReport};
pub use task::{Capabilities, Task};
pub use worker::{Assignment, LocalWorker, Worker, WorkerError};

use continuum_coordinator::CoordinatorError;
use continuum_journal::ArtifactError;
use continuum_validation::StoreError;
use std::path::PathBuf;
use std::{fmt, io};

/// Pool failure. Attempt failures are not errors: they are [`Settled::Failed`].
#[derive(Debug)]
pub enum PoolError {
    /// The pool's settings are invalid.
    Config(&'static str),
    /// No worker in the pool admits the task. Nothing was written.
    Unserved,
    /// The task's lease would exceed the coordinator's longest. Nothing was written.
    TooLong {
        ms: u64,
    },
    Coordinator(CoordinatorError),
    Store(StoreError),
    Artifact(ArtifactError),
    Io {
        op: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    /// A bug: a derived value broke its own bounds.
    Invariant(&'static str),
}

impl From<CoordinatorError> for PoolError {
    fn from(e: CoordinatorError) -> Self {
        Self::Coordinator(e)
    }
}

impl fmt::Display for PoolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(why) => write!(f, "worker pool: {why}"),
            Self::Unserved => f.write_str("worker pool: no worker admits this task"),
            Self::TooLong { ms } => write!(f, "worker pool: a {ms} ms lease is too long"),
            Self::Coordinator(e) => write!(f, "worker pool: {e}"),
            Self::Store(e) => write!(f, "worker pool: {e}"),
            Self::Artifact(e) => write!(f, "worker pool: {e}"),
            Self::Io { op, path, source } => {
                write!(f, "worker pool: {op} {}: {source}", path.display())
            }
            Self::Invariant(why) => write!(f, "worker pool: {why}"),
        }
    }
}

impl std::error::Error for PoolError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Coordinator(e) => Some(e),
            Self::Store(e) => Some(e),
            Self::Artifact(e) => Some(e),
            Self::Io { source, .. } => Some(source),
            Self::Config(_) | Self::Unserved | Self::TooLong { .. } | Self::Invariant(_) => None,
        }
    }
}
