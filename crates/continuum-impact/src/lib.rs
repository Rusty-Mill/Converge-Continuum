//! Explainable, deterministic impact and integration-order queries. Pure, read-only.
//!
//! Dependency answers come only from an authoritative resolved [`Closure`] (#984);
//! the derived [`Graph`] (#900) is used for impact and relatedness, never to stand
//! in for dependency resolution. No answer authorizes promotion. See
//! `docs/impact-queries-v1.md`.
#![forbid(unsafe_code)]

mod closure;
mod graph;

pub use closure::{CandidateOrder, Dependencies, OrderStep, Overlap, dependencies, order};
pub use graph::{Impact, Reason, Related, Relatedness, Relation, impact, related};

use continuum_closure::Target;
use continuum_graph::{Basis, Edge, Key, NodeId};
use continuum_kernel::ChangeId;
use std::fmt;

/// Query failures. Nothing is ever written or resolved on any path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueryError {
    /// The change is not a member of the closure queried.
    NotAMember(ChangeId),
    /// The target's repository key is not a valid graph key.
    InvalidTarget,
    /// The queried change is based in another repository than the target.
    RepositoryMismatch,
}
impl fmt::Display for QueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAMember(id) => write!(f, "impact: {id} is not a closure member"),
            Self::InvalidTarget => write!(f, "impact: invalid target repository"),
            Self::RepositoryMismatch => write!(f, "impact: change is in another repository"),
        }
    }
}
impl std::error::Error for QueryError {}

/// How current an edge is relative to the query's target revision.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Freshness {
    /// Bound into an immutable identity; true of the change at any revision.
    Declared,
    /// Observed at exactly the target revision.
    Current,
    /// Observed only at other revisions; names the lowest such revision by node
    /// identity (not by time: the graph holds no commit dates).
    Stale(NodeId),
}

/// One edge of an explanation, with its strongest basis and its freshness.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Step {
    pub edge: Edge,
    pub basis: Basis,
    pub freshness: Freshness,
}

/// A node an impact query reached, with the path that explains it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    pub node: NodeId,
    pub path: Vec<Step>,
}

/// Something a query could not determine. Reported, never guessed.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Unknown {
    /// The change has no fact in the graph (not projected yet).
    NotInGraph(ChangeId),
    /// No observation says which component owns this touched file.
    Unowned(NodeId),
    /// No test is observed covering this touched file, its symbols or its owners.
    Uncovered(NodeId),
    /// The node is only referenced; no fact describes it (for example an unstored change).
    Unmaterialized(NodeId),
    /// Pairwise interaction of closure members was not assessed (conflict
    /// classification, #902, is not an input to this schema).
    InteractionUnassessed,
}

/// The target revision as a graph node, for freshness comparisons.
fn revision_node(target: &Target) -> Result<NodeId, QueryError> {
    let repository = Key::new(target.repository.clone()).map_err(|_| QueryError::InvalidTarget)?;
    Ok(NodeId::Revision {
        repository,
        commit: target.revision.clone(),
    })
}
