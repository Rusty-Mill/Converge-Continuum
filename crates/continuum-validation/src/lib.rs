//! Validation and evidence gate for one exact integration candidate.
//!
//! [`Inputs::bind`] fixes everything a validation run depends on: the applied
//! attempt and the exact candidate it produced (repository, base, closure,
//! members, tree), the lock file, the toolchain, the complete environment, the
//! policy, the scope and the required checks. [`run`] executes the checks,
//! bounded, in the candidate's disposable worktree and returns immutable
//! [`Evidence`] only once every log is durable. [`gate`] is pure: it refuses
//! unless complete evidence for exactly the required inputs shows every check
//! passed and every log is intact. Passing is technical readiness, never
//! authorization. See `docs/validation-v1.md`.
//!
//! [`EvidenceStore`] records complete evidence in the shared journal, logs
//! first, and reuses it only for byte-identical inputs. [`obtain`] runs each
//! key at most once among equivalent requests in flight ([`Coalescer`]).
//! See `docs/validation-evidence-v1.md`.
#![forbid(unsafe_code)]

mod coalesce;
mod evidence;
mod gate;
mod inputs;
mod run;
mod store;
mod tree;

pub use continuum_usage::{PeakKind, Reading, Unmeasured, Usage};

pub use coalesce::{Coalescer, Follow, Lead, ObtainError, Obtained, Turn, obtain};
pub use evidence::{Artifacts, CheckResult, Evidence, FsArtifacts, LogRef, Status};
pub use gate::{Ready, Refusal, gate};
pub use inputs::{
    Check, Field, Inputs, Lock, MAX_TEXT_BYTES, Policy, Requirements, Scope, Toolchain,
    VALIDATION_SCHEMA, ValidationKey,
};
pub use run::run;
pub use store::{EVIDENCE_KIND, EVIDENCE_SCHEMA, EvidenceStore, JournalLogs, Recorded, StoreError};

use continuum_store::durable::FsError;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

/// Why inputs could not be bound or a run produced no evidence.
#[derive(Debug)]
pub enum Error {
    /// A requirement is malformed.
    Invalid(&'static str),
    /// The attempt did not apply, so there is no candidate to validate.
    NotApplied,
    /// The attempt, candidate, lock or toolchain differs from the inputs.
    Mismatch(Field),
    /// The run was canceled before any check started.
    Canceled,
    /// A check's process could not be started or waited for.
    Spawn {
        check: String,
        source: io::Error,
    },
    Io {
        op: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    Store(FsError),
    /// A check changed the candidate's files; its results describe another tree.
    TreeChanged,
    /// A `git` process failed while reading the worktree.
    Git {
        args: String,
        stderr: String,
    },
    /// A stored log under a digest holds other bytes.
    CorruptArtifact(PathBuf),
}

impl Error {
    pub(crate) fn io(op: &'static str, path: &Path, source: io::Error) -> Self {
        Self::Io {
            op,
            path: path.to_path_buf(),
            source,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(what) => write!(f, "validation: invalid {what}"),
            Self::NotApplied => f.write_str("validation: attempt did not apply"),
            Self::Mismatch(field) => write!(f, "validation: {field:?} differs from the inputs"),
            Self::Canceled => f.write_str("validation: canceled"),
            Self::Spawn { check, source } => write!(f, "validation: running {check}: {source}"),
            Self::Io { op, path, source } => {
                write!(f, "validation: {op} {}: {source}", path.display())
            }
            Self::Store(source) => write!(f, "validation: {source}"),
            Self::TreeChanged => f.write_str("validation: a check changed the candidate"),
            Self::Git { args, stderr } => write!(f, "validation: git {args}: {stderr}"),
            Self::CorruptArtifact(path) => {
                write!(f, "validation: stored log {} is corrupt", path.display())
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Spawn { source, .. } | Self::Io { source, .. } => Some(source),
            Self::Store(source) => Some(source),
            _ => None,
        }
    }
}

impl From<FsError> for Error {
    fn from(error: FsError) -> Self {
        Self::Store(error)
    }
}
