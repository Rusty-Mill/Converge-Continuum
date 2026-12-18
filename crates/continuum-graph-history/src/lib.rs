//! Graph and impact queries over real repository history.
//!
//! A pinned [`fixture`] records a first-parent mainline of a real repository:
//! every commit's first-parent change and the Cargo metadata at every revision.
//! [`run`] projects it into a [`continuum_graph::Graph`] one revision at a
//! time, checks the incremental graph against a cold rebuild, and asks
//! [`continuum_impact`] about every change at the revision it landed. Only
//! [`capture`] touches Git and Cargo; everything else is pure over the fixture.
//! See `docs/graph-history-v1.md`.
#![forbid(unsafe_code)]

pub mod capture;
pub mod compact;
pub mod fixture;
pub mod report;
pub mod run;

use std::fmt;

/// Every failure names what it was doing; nothing is retried or guessed.
#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    /// A fixture file is missing, malformed or does not match its pin.
    Fixture(String),
    /// Git or Cargo failed during capture.
    Capture(String),
    /// The projection broke an invariant (incremental differs from rebuild,
    /// a direct owner was not reached, ...).
    Check(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "graph history: io: {error}"),
            Self::Fixture(message) => write!(f, "graph history: fixture: {message}"),
            Self::Capture(message) => write!(f, "graph history: capture: {message}"),
            Self::Check(message) => write!(f, "graph history: check failed: {message}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// Lower-case hex SHA-256 of `bytes`.
pub fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
