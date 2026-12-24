//! The stage 2 pilot: which of the pull requests a person named could Converge
//! land now, and landing one of them. See `docs/pilot-v1.md`.
//!
//! [`preflight`] and [`check`] cannot write: [`ReadOnly`] refuses the one write
//! the GitHub adapter has. [`land`] is the only way to it, inside the bounds of
//! a [`Plan`] and with a grant for one exact head.
#![forbid(unsafe_code)]

mod land;
mod plan;
mod preflight;

pub use land::{Book, LandError, Validated, check, land};
pub use plan::{Plan, PlanError};
pub use preflight::{Block, Finding, ReadOnly, preflight, render};
