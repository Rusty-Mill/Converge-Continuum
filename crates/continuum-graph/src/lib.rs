//! Derived, disposable graph projection over immutable Converge inputs. Pure, no I/O.
//!
//! The graph is never source, transaction or work authority: it is a deterministic
//! function of the [`Fact`]s applied to it, and can always be rebuilt from them.
//! See `docs/graph-v1.md` for the contract.
#![forbid(unsafe_code)]

mod fact;
mod index;
mod schema;

pub use fact::{Fact, FactKey, Observation, ObservedEdge};
pub use index::{Applied, Direction, Graph, Origin, Reached, Traversal, TraversalLimits};
pub use schema::{Basis, Edge, EdgeKind, Key, NodeId, NodeKind, SchemaError};
