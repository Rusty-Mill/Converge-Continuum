//! Local validation workers for Converge Continuum. See `docs/worker-v1.md`.
//!
//! A [`Pool`] is one coordinator (`continuum-coordinator`) and a small set of
//! [`Worker`]s. The pool admits jobs through the deterministic scheduler
//! (`continuum-scheduler`), journaling each decision it acts on, claims each
//! admitted job, hands the attempt to an idle worker on its own thread, and
//! settles the result: it records complete,
//! exact, intact evidence (`continuum-validation`) and reports the attempt to
//! the coordinator. Workers never touch the journal or the coordinator and hold
//! no promotion credential. [`LocalWorker`] materializes the candidate in a
//! fresh disposable worktree (`continuum-worktree`) and runs the bounded
//! validation runner there.
#![forbid(unsafe_code)]

mod pool;
mod record;
mod report;
mod task;
mod worker;

pub use pool::{Config, MAX_WORKERS, Pool, Progress, Settled, WORK};
pub use record::{Ending, RECORD_SCHEMA, Record, Scheduled, records};
pub use report::{REPORT_SCHEMA, WorkerReport};
pub use task::{Admission, Capabilities, Task};
pub use worker::{Assignment, LocalWorker, Worker, WorkerError};

/// Scheduler types in this crate's API: [`Config::policy`] and [`Admission`].
pub use continuum_scheduler::{Lock, Policy, Priority, Resources, Workstream};

use continuum_coordinator::{CoordinatorError, Name};
use continuum_journal::{ArtifactError, JournalError};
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
    /// The scheduler refused the task (for example `Saturated`: backpressure,
    /// submit again later). Nothing was written.
    Scheduler(continuum_scheduler::Error),
    Coordinator(CoordinatorError),
    /// The job is already recorded as integrated by another promotion.
    AlreadyIntegrated {
        by: Name,
    },
    Journal(JournalError),
    /// A scheduler record in the journal does not decode.
    Record {
        seq: u64,
        why: &'static str,
    },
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
            Self::Scheduler(e) => write!(f, "worker pool: scheduler: {e}"),
            Self::Coordinator(e) => write!(f, "worker pool: {e}"),
            Self::AlreadyIntegrated { by } => {
                write!(f, "worker pool: the job was already integrated by {by}")
            }
            Self::Journal(e) => write!(f, "worker pool: {e}"),
            Self::Record { seq, why } => {
                write!(f, "worker pool: scheduler record at seq {seq}: {why}")
            }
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
            Self::Scheduler(e) => Some(e),
            Self::Coordinator(e) => Some(e),
            Self::Journal(e) => Some(e),
            Self::Store(e) => Some(e),
            Self::Artifact(e) => Some(e),
            Self::Io { source, .. } => Some(source),
            Self::Config(_)
            | Self::Unserved
            | Self::TooLong { .. }
            | Self::AlreadyIntegrated { .. }
            | Self::Record { .. }
            | Self::Invariant(_) => None,
        }
    }
}
