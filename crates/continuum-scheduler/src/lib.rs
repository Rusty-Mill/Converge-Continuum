//! Deterministic integration-throughput scheduler. See `docs/scheduler-v1.md`.
//!
//! The scheduler decides which ready requests to admit, given explicit
//! per-class resource budgets, prerequisites, exclusive locks, priorities,
//! aging, a starvation bound and a per-workstream share. Every decision carries
//! its rationale. It reuses or shares only evidence whose key is identical.
//!
//! It is pure: no I/O, no clock (callers pass `now`), no randomness, and only
//! ordered collections, so the same calls give the same decisions. It grants
//! no permission: authorization, review and promotion stay with their crates,
//! and work authority stays with Mill Board.
#![forbid(unsafe_code)]

mod model;
mod schedule;

pub use model::{
    Class, Error, EvidenceKey, Lock, MAX_NAME, Millis, Policy, Priority, Request, RequestId,
    Resources, Workstream,
};
pub use schedule::{Decision, Deferral, Finished, Rank, Scheduler, Settled, Status};
