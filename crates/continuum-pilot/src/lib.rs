//! The stage 2 pilot: which of the pull requests a person named could Converge
//! land now, and landing one of them. See `docs/pilot-v1.md`.
//!
//! [`preflight`] and [`Runner::dry_run`] write nothing. [`Runner::land`] is the only
//! way to the one write the GitHub adapter has: for a [`Plan`] that its signer
//! signed and an administrator activated ([`Signed`]), and with a grant for one
//! exact head.
#![forbid(unsafe_code)]

mod land;
#[cfg(test)]
mod land_tests;
mod plan;
mod preflight;
mod runner;
#[cfg(test)]
mod runner_tests;
mod site;

pub use land::{Book, LandError};
pub use plan::{Plan, PlanError};
pub use preflight::{Block, Finding, ReadOnly, preflight, render};
pub use runner::{Runner, Tools};
pub use site::{SignError, Signed, Site};
