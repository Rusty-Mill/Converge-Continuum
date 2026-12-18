//! The port to the hosting provider's pull requests, checks and reviews.
//!
//! Read only. Converge never merges through the provider: the branch moves
//! only by the Git compare-and-swap in `continuum-promotion`.

use continuum_kernel::GitObjectId;
use continuum_ports::RepositoryId;
use std::fmt;

use crate::model::{CheckRun, Pull, PullNumber, Review};

/// A provider read failed. Reads have no side effects, so nothing is
/// ambiguous: retry or give up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostingError(pub String);

impl fmt::Display for HostingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "hosting: {}", self.0)
    }
}

impl std::error::Error for HostingError {}

/// One repository's pull requests on a hosting provider.
pub trait Hosting {
    /// The repository this adapter serves.
    fn repository(&self) -> &RepositoryId;
    fn pull(&mut self, number: PullNumber) -> Result<Pull, HostingError>;
    /// Every check run reported for exactly `commit`.
    fn checks(&mut self, commit: &GitObjectId) -> Result<Vec<CheckRun>, HostingError>;
    /// Every submitted review of the pull request, in any order.
    fn reviews(&mut self, number: PullNumber) -> Result<Vec<Review>, HostingError>;
}
