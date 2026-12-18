//! Scoped event streams for agents, over MCP and minimal HTTP. See
//! `docs/agent-mcp-v1.md`.
//!
//! [`Gateway`] puts quotas, cursor checks and cached reads (while the store is
//! unreachable) in front of any `continuum_ports::EventPort`, which authorizes
//! every live call. [`server`] offers it as MCP tools plus one subscribable
//! resource per stream, and [`Jobs`] (any `ExecutionPort`) as job tools;
//! [`Http`] adds `GET /status`. [`Follower`] is the
//! reader's side of a cursor: duplicates dropped, gaps and rewinds refused.
//!
//! Writes are fenced appends (`expect` the head you saw) under idempotency keys;
//! nothing is written while the store is unavailable, and nothing here promotes.
#![forbid(unsafe_code)]

mod cache;
mod follow;
mod gateway;
mod http;
mod jobs;
mod mcp;
mod quota;
mod uri;
mod wire;

pub use cache::{Cache, CachePolicy, Cached};
/// The time source of quotas and cache ages (shared with the coordinator).
pub use continuum_coordinator::{Clock, Millis, SystemClock};
pub use follow::{FollowError, Follower};
pub use gateway::{Feed, Freshness, Gateway, GatewayError, Snapshot};
pub use http::{Http, STATUS_PATH};
pub use jobs::Jobs;
pub use mcp::{Authenticate, Fixed, server};
pub use quota::{Class, Limits, Meter, Quota};
pub use uri::{TEMPLATE, parse_uri, stream_uri};
pub use wire::{DEFAULT_LIMIT, MAX_LIMIT};
