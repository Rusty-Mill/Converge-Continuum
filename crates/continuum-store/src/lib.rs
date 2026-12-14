//! Append-only store for immutable published changes.
//!
//! Holds only canonical change manifests; source content stays in Git. This is
//! not the authoritative event/projection store. See `docs/change-store-v1.md`.
#![forbid(unsafe_code)]

pub mod durable;
mod local;

pub use local::{IntegrityReport, LocalChangeStore, Reference};

use continuum_kernel::{ChangeId, PublishedChange};
use std::{fmt, io, path::PathBuf};

/// Outcome of a successful publish. Both mean the exact bytes are durably stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Publication {
    Created,
    AlreadyPresent,
}

/// Storage port: publish-once writes and verified reads keyed by change identity.
/// There is no update or delete operation.
pub trait ChangeStore {
    /// Durably store `change` once. Every parent and dependency must already be stored.
    fn publish(&self, change: &PublishedChange) -> Result<Publication, StoreError>;
    /// Read and verify the change with `id`; `None` when it was never published here.
    fn get(&self, id: &ChangeId) -> Result<Option<PublishedChange>, StoreError>;
}

#[derive(Debug)]
pub enum StoreError {
    Io {
        op: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    /// Stored bytes do not verify against their identity. Never repaired in place.
    Corrupt {
        id: ChangeId,
        reason: continuum_kernel::Error,
    },
    /// Stored bytes verify but differ from the bytes being published under the same ID.
    IdentityCollision { id: ChangeId },
    /// A parent or dependency is not stored, so publishing would dangle a reference.
    MissingReference { change: ChangeId, missing: ChangeId },
    /// The directory is not a schema-1 change store.
    UnsupportedLayout { path: PathBuf },
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { op, path, source } => {
                write!(f, "change store: {op} {}: {source}", path.display())
            }
            Self::Corrupt { id, reason } => write!(f, "change store: {id} is corrupt: {reason}"),
            Self::IdentityCollision { id } => {
                write!(f, "change store: different bytes stored for {id}")
            }
            Self::MissingReference { change, missing } => {
                write!(f, "change store: {change} references unstored {missing}")
            }
            Self::UnsupportedLayout { path } => {
                write!(f, "change store: unsupported layout at {}", path.display())
            }
        }
    }
}

impl From<durable::FsError> for StoreError {
    fn from(e: durable::FsError) -> Self {
        let durable::FsError { op, path, source } = e;
        Self::Io { op, path, source }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Corrupt { reason, .. } => Some(reason),
            _ => None,
        }
    }
}
