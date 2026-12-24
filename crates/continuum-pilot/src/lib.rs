//! Stage 2 pilot preflight: which of the pull requests a person named could
//! Converge land now, and what holds the others. See `docs/pilot-v1.md`.
//!
//! Nothing here merges. [`ReadOnly`] refuses the one write the GitHub adapter
//! has, and there is no journal, grant or permit to promote with.
#![forbid(unsafe_code)]

mod plan;
mod preflight;

pub use plan::{Plan, PlanError};
pub use preflight::{Block, Finding, ReadOnly, preflight, render};
