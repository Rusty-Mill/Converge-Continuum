//! Development-intelligence telemetry for Converge Continuum. See `docs/telemetry-v1.md`.
//!
//! Read-only projections turn the authoritative journal ([`live`]) and pinned
//! #991 history datasets ([`history`]) and mainline outcomes after integration
//! ([`mainline`]) into typed [`model::Observation`]s, each
//! with its source events or record, clock, revision and explicit missingness.
//! A [`model::Snapshot`] is bounded and records the analyzer and configuration
//! that produced it. [`findings`] derives advisory, evidence-citing bottleneck
//! findings that keep observations apart from hypotheses. Nothing here writes
//! to the journal, reads artifacts or logs, or changes any policy.
#![forbid(unsafe_code)]

mod cost;
pub mod findings;
pub mod history;
pub mod live;
pub mod mainline;
pub mod model;
pub mod report;

use continuum_coordinator::CoordinatorError;
use continuum_journal::JournalError;
use continuum_promotion::PromotionError;
use continuum_validation::StoreError;
use std::{fmt, io, path::PathBuf};

/// Telemetry failure. Nothing is ever written, so no failure leaves partial state.
#[derive(Debug)]
pub enum TelemetryError {
    Journal(JournalError),
    /// The coordinator could not re-check the journal's events.
    Coordinator(CoordinatorError),
    /// The recorded application attempts could not be read.
    Applications(continuum_application::StoreError),
    /// The recorded integration groups could not be read.
    Groups(continuum_group::StoreError),
    /// The recorded promotions could not be read.
    Promotion(PromotionError),
    /// The recorded validation evidence could not be read.
    Evidence(StoreError),
    History(continuum_history::dataset::Error),
    Io {
        path: PathBuf,
        source: io::Error,
    },
}

impl From<JournalError> for TelemetryError {
    fn from(e: JournalError) -> Self {
        Self::Journal(e)
    }
}

impl From<CoordinatorError> for TelemetryError {
    fn from(e: CoordinatorError) -> Self {
        Self::Coordinator(e)
    }
}

impl From<continuum_application::StoreError> for TelemetryError {
    fn from(e: continuum_application::StoreError) -> Self {
        Self::Applications(e)
    }
}

impl From<continuum_group::StoreError> for TelemetryError {
    fn from(e: continuum_group::StoreError) -> Self {
        Self::Groups(e)
    }
}

impl From<PromotionError> for TelemetryError {
    fn from(e: PromotionError) -> Self {
        Self::Promotion(e)
    }
}

impl From<StoreError> for TelemetryError {
    fn from(e: StoreError) -> Self {
        Self::Evidence(e)
    }
}

impl From<continuum_history::dataset::Error> for TelemetryError {
    fn from(e: continuum_history::dataset::Error) -> Self {
        Self::History(e)
    }
}

impl fmt::Display for TelemetryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Journal(e) => write!(f, "telemetry: {e}"),
            Self::Coordinator(e) => write!(f, "telemetry: {e}"),
            Self::Applications(e) => write!(f, "telemetry: {e}"),
            Self::Groups(e) => write!(f, "telemetry: {e}"),
            Self::Promotion(e) => write!(f, "telemetry: {e}"),
            Self::Evidence(e) => write!(f, "telemetry: {e}"),
            Self::History(e) => write!(f, "telemetry: {e}"),
            Self::Io { path, source } => write!(f, "telemetry: {}: {source}", path.display()),
        }
    }
}

impl std::error::Error for TelemetryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Journal(e) => Some(e),
            Self::Coordinator(e) => Some(e),
            Self::Applications(e) => Some(e),
            Self::Groups(e) => Some(e),
            Self::Promotion(e) => Some(e),
            Self::Evidence(e) => Some(e),
            Self::History(e) => Some(e),
            Self::Io { source, .. } => Some(source),
        }
    }
}
