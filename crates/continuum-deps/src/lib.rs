//! Structural and file-level dependency evidence for canonical changes.
//!
//! Cargo metadata is observed at pinned base and result revisions, and each
//! exact path transition of a change is attributed to workspace members, then
//! propagated along reverse dependencies. Every fact carries its revision, the
//! analyzer and its arguments, and an observed, inferred or unknown status.
//! Evidence is derived and disposable: Git stays the source authority, and this
//! crate selects no tests and runs no builds. See `docs/dependency-evidence-v1.md`.
#![forbid(unsafe_code)]

mod attribute;
mod cargo;
mod graph;
mod metadata;
mod model;

pub use attribute::{Evidence, Impact, PathClass, PathEvidence, Reason, Side, attribute};
pub use cargo::CargoMetadata;
pub use graph::{
    COMPONENT_SOURCE, OWNERSHIP_SOURCE, component_observations, ownership_observations,
};
pub use metadata::parse_metadata;
pub use model::{
    Analyzer, Declared, DepKind, Edge, Metadata, Package, Snapshot, Source, Status, Target,
    Workspace,
};

use std::fmt;

/// Failures are explicit; malformed analyzer output never panics.
#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    /// A `git` query failed.
    Git(String),
    /// Cargo's output is not the documented format-version 1 JSON.
    Metadata(String),
    /// Cargo reported a path that is not valid UTF-8.
    NonUtf8Path,
    /// The checkout's `HEAD` is not the pinned revision.
    RevisionMismatch {
        expected: String,
        actual: String,
    },
    /// The checkout has changes or untracked files (as `git status` lists them).
    DirtyCheckout(String),
    /// The checkout changed while Cargo ran.
    CheckoutModified,
    /// A path Cargo reported is not a valid Git tree path.
    Path(continuum_kernel::Error),
    /// Evidence does not fit the graph schema.
    Graph(continuum_graph::SchemaError),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "dependency evidence: io: {error}"),
            Self::Git(message) => write!(f, "dependency evidence: git: {message}"),
            Self::Metadata(message) => write!(f, "dependency evidence: {message}"),
            Self::NonUtf8Path => write!(f, "dependency evidence: non-UTF-8 path from cargo"),
            Self::RevisionMismatch { expected, actual } => write!(
                f,
                "dependency evidence: checkout is at {actual}, expected {expected}"
            ),
            Self::DirtyCheckout(status) => {
                write!(f, "dependency evidence: checkout is not clean:\n{status}")
            }
            Self::CheckoutModified => {
                write!(f, "dependency evidence: checkout changed while cargo ran")
            }
            Self::Path(error) => write!(f, "dependency evidence: path: {error}"),
            Self::Graph(error) => write!(f, "dependency evidence: {error}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Path(error) => Some(error),
            Self::Graph(error) => Some(error),
            _ => None,
        }
    }
}

impl From<continuum_graph::SchemaError> for Error {
    fn from(error: continuum_graph::SchemaError) -> Self {
        Self::Graph(error)
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}
