//! Mill Board adapter for Converge Continuum. See `docs/board-adapter-v1.md`.
//!
//! Mill Board owns work items, assignments, priorities and dependencies;
//! Converge owns runtime and evidence state. This crate reads cards, checks
//! whether Converge may act on one, and makes the few writes Converge needs
//! (claim, release, comment, fenced move) through Mill Board's existing MCP
//! tools, each refused if the card changed since it was read.
#![forbid(unsafe_code)]

mod bridge;
mod error;
mod mcp;
mod model;
mod port;
mod rules;

pub use bridge::{SUBJECT_PREFIX, card_of, job_spec, report};
pub use error::BoardError;
pub use mcp::{Credentials, McpBoard, ToolCaller};
pub use model::{
    Actor, Card, CardId, ColumnId, ColumnKind, CommentKind, MAX_COMMENT, MAX_HANDOFF,
    MAX_HANDOFF_LINES, Rev, Seen, Transition, Workflow, check_comment,
};
pub use port::Board;
pub use rules::{Ineligible, eligible, fresh, not_gate, not_held_by_other};
