//! MCP adapter for the read-only Change Intelligence API (`continuum-intel`), on
//! Rusty Mill's `rusty_mcp_server`. Adds transport, argument parsing and JSON
//! shape only: scope, budgets, pagination and every answer come from
//! `continuum-intel`. See `docs/intel-api-v1.md`.
#![forbid(unsafe_code)]

mod args;
mod encode;

pub use args::{DEFAULT_DEPTH, DEFAULT_NODES, DEFAULT_PAGE};

use args::{Call, ToolKind};
use continuum_closure::Closure;
use continuum_conflict::Assessment;
use continuum_graph::Graph;
use continuum_intel::{IntelError, Intelligence, MAX_DEPTH, MAX_NODES, MAX_PAGE, Scope, Snapshot};
use rusty_mcp_server::json::Value;
use rusty_mcp_server::proto::{CallToolParams, CallToolResult, ContentBlock, Tool};
use rusty_mcp_server::{BuildError, Server};
use std::sync::Arc;

/// What one served connection reads: an immutable snapshot and the caller's scope,
/// decided by whoever launched the server (authentication is the host's job).
pub struct Host {
    /// The graph projection queried.
    pub graph: Graph,
    /// The closure the graph is read against.
    pub closure: Closure,
    /// The generation cursors are bound to.
    pub snapshot: Snapshot,
    /// The repositories this connection's caller may read: build it with
    /// `Scope::granted` from the caller's authenticated `AuthContext`.
    pub scope: Scope,
    /// A #902 conflict assessment of `closure`, if one was made; `change_conflicts`
    /// reports interaction unassessed without it.
    pub assessment: Option<Assessment>,
}

/// A server offering the read-only query tools over `host`. Serve it with
/// `rusty_mcp_server::serve_stdio` (or any transport of that crate).
pub fn server(host: Host) -> Result<Server, BuildError> {
    let host = Arc::new(host);
    ToolKind::ALL
        .into_iter()
        .fold(
            Server::builder("continuum-intel", env!("CARGO_PKG_VERSION")).instructions(
                "Read-only Change Intelligence over one snapshot. Answers are recommendations; \
                 they authorize nothing. Follow `next` with the same tool to page.",
            ),
            |builder, kind| {
                let host = Arc::clone(&host);
                builder.tool(tool(kind), move |_ctx, call| Ok(run(&host, kind, &call)))
            },
        )
        .build()
}

fn run(host: &Host, kind: ToolKind, call: &CallToolParams) -> CallToolResult {
    let intel = Intelligence::new(&host.graph, &host.closure, host.snapshot);
    let intel = match &host.assessment {
        Some(assessment) => match intel.with_assessment(assessment) {
            Ok(bound) => bound,
            Err(e) => return failure(error_code(&e), &e.to_string()),
        },
        None => intel,
    };
    let answer = match args::parse(kind, call.arguments.as_ref()) {
        Ok(Call::Query(request, budget)) => intel.query(&host.scope, request, budget),
        Ok(Call::Resume(cursor)) => intel.resume(&host.scope, &cursor),
        Err(invalid) => return failure(invalid.code, &invalid.message),
    };
    let encoded = answer.and_then(|a| encode::answer(&intel, &host.scope, kind, &a));
    match encoded {
        Ok(value) => CallToolResult {
            content: vec![ContentBlock::text(value.to_json_string())],
            structured_content: Some(value),
            ..Default::default()
        },
        Err(e) => failure(error_code(&e), &e.to_string()),
    }
}

/// A tool failure is a result the agent can read, not a protocol error.
fn failure(code: &str, message: &str) -> CallToolResult {
    let mut value = Value::object();
    value.insert("error", code).insert("message", message);
    CallToolResult {
        content: vec![ContentBlock::text(message)],
        structured_content: Some(value),
        is_error: Some(true),
        ..Default::default()
    }
}

fn error_code(e: &IntelError) -> &'static str {
    match e {
        IntelError::Unauthorized => "unauthorized",
        IntelError::InvalidBudget => "invalid_budget",
        IntelError::StaleCursor => "stale_cursor",
        IntelError::AssessmentMismatch => "assessment_mismatch",
        IntelError::Query(_) => "query_refused",
    }
}

fn tool(kind: ToolKind) -> Tool {
    let description = match kind {
        ToolKind::Impact => {
            "Files, symbols, components and tests a change reaches, and changes that depend \
             on it, each with the explaining path, basis, freshness and evidence."
        }
        ToolKind::Related => {
            "Changes related to a change (shared path or component, ancestry, dependency, \
             supersession), each with its shortest reasons."
        }
        ToolKind::Dependencies => {
            "Closure members a change depends on, in closure order, and deferred optional \
             dependencies."
        }
        ToolKind::Order => {
            "Candidate integration order of the closure, with the reason for each position \
             and overlapping-path hints. A recommendation only."
        }
        ToolKind::Conflicts => {
            "Why closure members may conflict: every member pair (or those involving \
             `change`) with its relation, classes (independent, structural_dependency, \
             structural, semantic_risk, unknown), findings, and the evidence revisions and \
             gaps of each side. No class proves semantic compatibility."
        }
    };
    let mut tool = Tool::new(kind.name(), schema(kind));
    tool.description = Some(description.to_owned());
    let mut hints = Value::object();
    hints
        .insert("readOnlyHint", true)
        .insert("idempotentHint", true)
        .insert("openWorldHint", false);
    tool.annotations = Some(hints);
    tool
}

fn schema(kind: ToolKind) -> Value {
    let mut properties = Value::object();
    properties.insert("cursor", text("`next` from the previous page; use alone"));
    properties.insert("page", integer(1, MAX_PAGE, DEFAULT_PAGE, "items per page"));
    if kind.change_arg() != args::ChangeArg::None {
        properties.insert("change", text("cc-change:v1:sha256:<hex> id"));
    }
    if kind.takes_limits() {
        properties.insert(
            "depth",
            integer(0, MAX_DEPTH, DEFAULT_DEPTH, "max path edges"),
        );
        properties.insert(
            "nodes",
            integer(0, MAX_NODES, DEFAULT_NODES, "max nodes visited"),
        );
    }
    let mut schema = Value::object();
    schema
        .insert("type", "object")
        .insert("properties", properties)
        .insert("additionalProperties", false);
    schema
}

fn text(description: &str) -> Value {
    let mut out = Value::object();
    out.insert("type", "string")
        .insert("description", description);
    out
}

fn integer(minimum: usize, maximum: usize, default: usize, description: &str) -> Value {
    let mut out = Value::object();
    out.insert("type", "integer")
        .insert("minimum", minimum as u64)
        .insert("maximum", maximum as u64)
        .insert("default", default as u64)
        .insert("description", description);
    out
}
