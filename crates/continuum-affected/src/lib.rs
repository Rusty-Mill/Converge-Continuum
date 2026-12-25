//! Conservative affected-scope validation plans for Cargo workspaces.
//! See `docs/affected-scope-v1.md`.
//!
//! [`plan`] turns `continuum-deps` [`Evidence`](continuum_deps::Evidence) for
//! one change, bound to its pinned base and result revisions, into the members
//! whose checks must run, or a full-workspace fallback whenever the analysis
//! is unknown or incomplete. [`checks`] expands a plan into one
//! `continuum-validation` check per member and template, so an affected run is
//! a subset of exactly the checks a full run has, and [`compare`] measures an
//! affected run against a full one: missed failures, disagreements and work
//! saved. No I/O: Cargo and Git are read by `continuum-deps`, and checks run on
//! `continuum-worker` workers. The plan selects; it never decides readiness.
#![forbid(unsafe_code)]

mod checks;
mod compare;
mod inert;
mod plan;

pub use checks::{ChecksError, Template, checks};
pub use compare::{Comparison, Refusal, compare};
pub use inert::{Inert, InvalidFolder};
pub use plan::{Fallback, PLAN_SCHEMA, Plan, Selection, Why, plan, plan_ignoring};
