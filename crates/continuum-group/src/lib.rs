//! Integration groups: exact transaction-manifest versions combined into one
//! candidate against a pinned base of one repository. See
//! `docs/integration-group-v1.md`.
//!
//! [`Group`] is the pure, content-addressed record; [`resolve`] checks that a
//! group is still current and resolves its closure; [`materialize`] prepares
//! its complete candidate in an isolated worktree; [`Groups`] keeps each group
//! once in the shared journal. Nothing here writes a ref,
//! rewrites a change or grants permission to integrate.
#![forbid(unsafe_code)]

mod group;
mod materialize;
mod store;

pub use group::{Combination, GROUP_SCHEMA, Group, GroupError, GroupId, Pin, Provenance};
pub use materialize::{Error, GroupCandidate, materialize, resolve};
pub use store::{EVENT_KIND, EVENT_SCHEMA, Groups, Recorded, StoreError};
