//! Typed contracts for the five core interface boundaries: Change, Intelligence,
//! Execution, Integration and Event.
//!
//! Each boundary is a synchronous, object-safe trait. Every call takes an
//! [`AuthContext`]; every mutation takes an [`IdempotencyKey`]; versioned writes
//! take an [`ExpectedVersion`]; answers name their source revision and evidence.
//! [`compat`] is the compatibility suite any implementation must pass.
//!
//! See `docs/ports-v1.md` for the rules this crate encodes.
#![forbid(unsafe_code)]

#[macro_use]
mod common;
mod change;
pub mod compat;
mod event;
mod execution;
mod integration;
mod intel;

pub use change::{
    Branch, ChangePort, CheckName, Defined, MAX_TRANSACTION_CHANGES, MAX_TRANSACTION_ENTRIES,
    PolicyRef, Publication, TransactionDefinition, TransactionId, TransactionPort,
};
pub use common::{
    Answer, Applied, AuthContext, CONTRACT, ContractVersion, EvidenceRef, ExpectedVersion,
    IdempotencyKey, MAX_KEY_BYTES, Permission, PortError, Principal, RepositoryId, SourceRevision,
    Subject, Version, Versioned,
};
pub use event::{
    Appended, Event, EventKind, EventPage, EventPort, MAX_PAYLOAD, MAX_READ, Recorded, Stream,
    StreamName,
};
pub use execution::{
    ExecutionEvidence, ExecutionPort, Job, JobId, JobSpec, JobState, Limits, Submission, TaskName,
    Verdict,
};
pub use integration::{GroupDefinition, IntegrationPort, MAX_GROUP_MEMBERS, Promotion, Readiness};
pub use intel::{ConflictClass, Finding, IntelPage, IntelQuery, IntelligencePort};
