//! Runtime job coordinator for Converge Continuum. See `docs/coordinator-v1.md`.
//!
//! Jobs move queued -> claimed -> executing -> verified -> integrated, with
//! leases fenced by attempt, bounded retry and cancellation. Every transition is
//! an event in the authoritative journal (`continuum-journal`); this crate keeps
//! no log of its own and rebuilds its state by replay.
#![forbid(unsafe_code)]

mod coordinator;
mod event;
mod machine;
mod model;

pub use coordinator::{Clock, Coordinator, Outcome, SystemClock};
pub use event::{Event, Fence, KIND_PREFIX, SCHEMA};
pub use machine::{Refusal, step};
pub use model::{
    AttemptEnd, Job, JobId, JobSpec, Lease, MAX_ATTEMPTS, MAX_NAME, MAX_TTL, Millis, Name, Phase,
};

use continuum_journal::{InvalidName, JournalError};
use std::fmt;

/// Coordinator failure.
#[derive(Debug)]
pub enum CoordinatorError {
    /// The journal refused or failed. A `VersionConflict` means another writer
    /// moved the job first: the call has re-synced, so retrying re-checks it.
    Journal(JournalError),
    /// The transition breaks a rule. Nothing was written.
    Refused(Refusal),
    /// A derived journal name was invalid (a bug: derived names are bounded).
    Name(InvalidName),
}

impl From<JournalError> for CoordinatorError {
    fn from(e: JournalError) -> Self {
        Self::Journal(e)
    }
}

impl From<Refusal> for CoordinatorError {
    fn from(r: Refusal) -> Self {
        Self::Refused(r)
    }
}

impl fmt::Display for CoordinatorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Journal(e) => write!(f, "coordinator: {e}"),
            Self::Refused(r) => write!(f, "coordinator: refused: {r}"),
            Self::Name(e) => write!(f, "coordinator: {e}"),
        }
    }
}

impl std::error::Error for CoordinatorError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Journal(e) => Some(e),
            Self::Refused(_) => None,
            Self::Name(e) => Some(e),
        }
    }
}
