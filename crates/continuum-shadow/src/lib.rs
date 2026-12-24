//! Stage 1 shadow mode: what Converge would have done with real pull requests.
//! See `docs/shadow-v1.md`.
//!
//! [`intake`] reads pull requests with GET requests only, [`mirror`] fetches
//! their commits into a private bare repository, [`engine`] imports, plans and
//! validates each one in Converge's own worktrees and decides whether it would
//! have been promoted, and [`record`] keeps one line per decision. [`report`]
//! summarizes the records. Nothing here can write to the observed repository:
//! no code pushes, no GitHub request is anything but a GET, and the crates that
//! promote or merge are not dependencies.
#![forbid(unsafe_code)]

pub mod engine;
pub mod intake;
pub mod mirror;
pub mod record;
pub mod report;
mod warm;

use std::fmt;

/// A failed step and its cause.
#[derive(Debug)]
pub struct Error {
    pub step: &'static str,
    pub source: Box<dyn std::error::Error + Send + Sync>,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.step, self.source)
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

/// Name the step a failure happened in.
pub(crate) trait Step<T> {
    fn step(self, step: &'static str) -> Result<T, Error>;
}

impl<T, E: Into<Box<dyn std::error::Error + Send + Sync>>> Step<T> for Result<T, E> {
    fn step(self, step: &'static str) -> Result<T, Error> {
        self.map_err(|e| Error {
            step,
            source: e.into(),
        })
    }
}
