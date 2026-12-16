//! Deterministic integration planner: turn eligible transaction versions into
//! reviewable integration-group proposals for one branch. See
//! `docs/integration-planner-v1.md`.
//!
//! A plan is a recommendation. It pins every proposal's group, base, closure,
//! candidate order, candidate tree and combined checks, and states what blocks
//! the rest, where proposals contend, and what was not assessed. It grants no
//! permission to integrate, and it writes nothing.
#![forbid(unsafe_code)]

mod plan;

pub use plan::{Block, Blocked, Contention, Error, Plan, Proposal, plan};
