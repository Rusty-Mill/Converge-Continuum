//! Deterministic historical replay of immutable changes against a moving mainline.
//!
//! Each merged PR of a [`continuum_history`] dataset is published once as an
//! immutable change (its merge base to its pinned head) and then resolved and
//! applied exactly, through `continuum-closure`, `continuum-worktree`'s
//! in-memory planner and `continuum-application` attempts, onto successive
//! pinned first-parent mainline revisions. Pairs of in-flight changes and
//! stacked changes with declared dependencies are replayed as closures. No ref
//! is moved, no worktree is created and nothing is validated by running
//! builds. See `docs/replay-v1.md`.
#![forbid(unsafe_code)]

pub mod engine;
pub mod plan;
pub mod record;
pub mod replay;
pub mod repo;
pub mod report;
