//! Intelligence API: read-only questions about changes, answered with provenance.

use continuum_kernel::ChangeId;

use crate::{Answer, AuthContext, ContractVersion, PortError, RepositoryId};

/// A read-only question about one change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IntelQuery {
    /// Interfaces the change reaches and changes depending on it.
    Impact(ChangeId),
    /// Changes the change depends on.
    Dependencies(ChangeId),
    /// Classified conflicts between the change and its concurrent changes.
    Conflicts(ChangeId),
}

/// Pairwise conflict class, one per `continuum_conflict::Kind`. A pair may carry
/// several classes; each is its own [`Finding::Conflict`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ConflictClass {
    Independent,
    StructuralDependency,
    Structural,
    Dependency,
    SemanticRisk,
    /// Something the analysis needed was unavailable or unattributable.
    Unknown,
}

/// One answer item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Finding {
    /// A file, symbol, component or test the change reaches, by stable name.
    Interface(String),
    /// A change depending on the queried one.
    Dependent(ChangeId),
    /// A change the queried one depends on.
    Upstream(ChangeId),
    /// A classified pair with the queried change.
    Conflict {
        with: ChangeId,
        class: ConflictClass,
    },
}

/// Findings in a stable order. `complete` is false when a budget cut them short,
/// something was withheld from this caller, or something could not be determined.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IntelPage {
    pub findings: Vec<Finding>,
    pub complete: bool,
}

/// Read-only intelligence. Answers are scoped to what the caller may read.
pub trait IntelligencePort {
    fn contract(&self) -> ContractVersion;

    /// Answer `query` within `repository`. Needs `ReadIntelligence` there. The answer
    /// names the revision it speaks for; a repeated query on unchanged state repeats it.
    fn query(
        &self,
        auth: &AuthContext,
        repository: &RepositoryId,
        query: &IntelQuery,
    ) -> Result<Answer<IntelPage>, PortError>;
}
