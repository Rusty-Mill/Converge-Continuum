//! Authoritative event journal, essential projections and content-addressed
//! artifacts for Converge Continuum. See `docs/journal-v1.md`.
//!
//! Git stays the source-object backend; this crate stores Converge's own history
//! and artifacts only. It deletes nothing.
#![forbid(unsafe_code)]

mod artifacts;
mod codec;
mod ids;
mod journal;
mod port;

pub use artifacts::{ArtifactError, ArtifactReader, ArtifactScan, ArtifactStore, Stored};
pub use codec::{
    Command, ENVELOPE_VERSION, ExpectedVersion, MAX_BODY, MAX_EVENTS, MAX_REFS, Malformed,
    NewEvent, RecordedEvent,
};
pub use ids::{ArtifactId, CommandKey, Digest, EventKind, InvalidName, MAX_NAME, StreamId};
pub use journal::{Cursor, IntegrityReport, Journal, Outcome, Receipt, Recovery, ReplayError};
pub use port::JournalEventPort;

use continuum_store::durable::FsError;
use std::{fmt, path::PathBuf};

/// Damage found in a verified part of the journal. The journal is not opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Corruption {
    /// A frame's chained digest does not match and more frames follow it.
    DigestMismatch,
    /// A frame header's length check fails and the bytes are not an unwritten tail.
    HeaderMismatch,
    /// A frame declares a body larger than [`MAX_BODY`].
    Oversized,
    /// A frame verifies but its record does not decode.
    Malformed(Malformed),
    /// A frame's first sequence number is not the one after the previous frame.
    SequenceGap { expected: u64, found: u64 },
    /// A frame's base stream version is not the stream's current version.
    VersionGap {
        stream: StreamId,
        expected: u64,
        found: u64,
    },
    /// Two frames carry the same command key.
    DuplicateKey { key: CommandKey },
}

/// Journal failure.
#[derive(Debug)]
pub enum JournalError {
    Io(FsError),
    Artifact(ArtifactError),
    /// Another `Journal` holds this directory.
    Locked {
        path: PathBuf,
    },
    /// The directory is not a layout-1 journal.
    UnsupportedLayout {
        path: PathBuf,
    },
    /// The frame at byte `offset` is damaged. Nothing is repaired.
    Corrupt {
        offset: u64,
        reason: Corruption,
    },
    /// The command breaks an encoding bound. Nothing was written.
    Invalid(Malformed),
    /// The key is bound to a different request. Nothing was written.
    KeyConflict {
        key: CommandKey,
    },
    /// The stream is not at the expected version. Nothing was written.
    VersionConflict {
        stream: StreamId,
        expected: ExpectedVersion,
        actual: u64,
    },
    /// A referenced artifact is not stored. Nothing was written.
    MissingArtifact {
        id: ArtifactId,
    },
    /// The cursor is not a commit boundary of this journal's history.
    Diverged {
        cursor: Cursor,
    },
    /// An earlier append failed with an unknown outcome; reopen to recover.
    Poisoned,
}

impl From<FsError> for JournalError {
    fn from(e: FsError) -> Self {
        Self::Io(e)
    }
}

impl From<ArtifactError> for JournalError {
    fn from(e: ArtifactError) -> Self {
        match e {
            ArtifactError::Io(e) => Self::Io(e),
            e => Self::Artifact(e),
        }
    }
}

impl fmt::Display for ArtifactError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "artifact store: {e}"),
            Self::Corrupt { id } => write!(f, "artifact store: {id} is corrupt"),
        }
    }
}

impl std::error::Error for ArtifactError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Corrupt { .. } => None,
        }
    }
}

impl fmt::Display for JournalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "journal: {e}"),
            Self::Artifact(e) => write!(f, "journal: {e}"),
            Self::Locked { path } => {
                write!(f, "journal: {} is held by another writer", path.display())
            }
            Self::UnsupportedLayout { path } => {
                write!(f, "journal: {} is not a layout-1 journal", path.display())
            }
            Self::Corrupt { offset, reason } => {
                write!(f, "journal: frame at byte {offset} is corrupt: {reason:?}")
            }
            Self::Invalid(m) => write!(f, "journal: {m}"),
            Self::KeyConflict { key } => {
                write!(f, "journal: key {key} is bound to a different request")
            }
            Self::VersionConflict {
                stream,
                expected,
                actual,
            } => write!(
                f,
                "journal: stream {stream} is at version {actual}, expected {expected:?}"
            ),
            Self::MissingArtifact { id } => write!(f, "journal: {id} is not stored"),
            Self::Diverged { cursor } => write!(
                f,
                "journal: cursor at seq {} is not on this journal's history",
                cursor.seq
            ),
            Self::Poisoned => write!(f, "journal: an append failed; reopen to recover"),
        }
    }
}

impl std::error::Error for JournalError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Artifact(e) => Some(e),
            _ => None,
        }
    }
}
