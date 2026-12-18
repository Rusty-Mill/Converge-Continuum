//! The gateway as an MCP server on `rusty_mcp_server`: three tools and one
//! subscribable resource per stream.

use crate::wire::{self, Refusal};
use crate::{Gateway, Jobs, parse_uri, stream_uri, uri::TEMPLATE};
use continuum_ports::{AuthContext, EventPort, ExecutionPort, Permission};
use rusty_mcp_server::json::Value;
use rusty_mcp_server::proto::{
    CallToolParams, CallToolResult, ContentBlock, ErrorCode, ErrorData, ReadResourceParams,
    ReadResourceResult, Resource, ResourceContents, ResourceTemplate, Tool,
};
use rusty_mcp_server::{
    BuildError, CallContext, Caller, ChangeBroadcaster, ChangeKinds, ResourceSource, Server,
};
use std::sync::Arc;

/// Who a call comes from. The host decides: a stdio server is one fixed caller,
/// an HTTP host verifies credentials and maps them here. `None` refuses the call.
pub trait Authenticate: Send + Sync {
    fn authenticate(&self, caller: &Caller) -> Option<AuthContext>;
}

/// One caller for every request, for a server whose launcher authenticated it (stdio).
#[derive(Clone, Debug)]
pub struct Fixed(pub AuthContext);

impl Authenticate for Fixed {
    fn authenticate(&self, _caller: &Caller) -> Option<AuthContext> {
        Some(self.0.clone())
    }
}

#[derive(Clone, Copy)]
enum ToolKind {
    Read,
    Snapshot,
    Publish,
    Submit,
    Job,
}

impl ToolKind {
    const EVENTS: [Self; 3] = [Self::Read, Self::Snapshot, Self::Publish];
    const JOBS: [Self; 2] = [Self::Submit, Self::Job];

    fn name(self) -> &'static str {
        match self {
            Self::Read => "events_read",
            Self::Snapshot => "events_snapshot",
            Self::Publish => "events_publish",
            Self::Submit => "jobs_submit",
            Self::Job => "job_get",
        }
    }
}

struct Shared<P> {
    gateway: Arc<Gateway<P>>,
    jobs: Option<Jobs>,
    auth: Arc<dyn Authenticate>,
    changes: ChangeBroadcaster,
}

/// A server offering `events_read`, `events_snapshot` and `events_publish`, and
/// each stream as a resource whose updates `changes` announces after every new
/// publication. Subscribing needs `ReadEvents` on the stream's repository. With
/// an execution port in `jobs`, it also offers `jobs_submit` and `job_get`,
/// bound here to the gateway's meter so every tool shares one budget.
pub fn server<P>(
    gateway: Arc<Gateway<P>>,
    jobs: Option<Box<dyn ExecutionPort + Send + Sync>>,
    auth: Arc<dyn Authenticate>,
    changes: &ChangeBroadcaster,
) -> Result<Server, BuildError>
where
    P: EventPort + Send + Sync + 'static,
{
    let jobs = jobs.map(|port| gateway.jobs(port));
    let kinds: Vec<ToolKind> = match jobs {
        Some(_) => ToolKind::EVENTS.into_iter().chain(ToolKind::JOBS).collect(),
        None => ToolKind::EVENTS.to_vec(),
    };
    let shared = Arc::new(Shared {
        gateway,
        jobs,
        auth,
        changes: changes.clone(),
    });
    let builder = Server::builder("continuum-agent", env!("CARGO_PKG_VERSION"))
        .instructions(
            "Scoped event streams for coordinating agents. Read with a cursor (`after`), \
             subscribe to the stream's resource for update hints, and publish only with \
             `expect` set to the head you saw: a stale head is refused and nothing is written.",
        )
        .resource_source(Streams(Arc::clone(&shared)))
        .notify_changes(changes, ChangeKinds::all_resources());
    kinds
        .into_iter()
        .fold(builder, |builder, kind| {
            let shared = Arc::clone(&shared);
            builder.tool(tool(kind), move |ctx, call| {
                Ok(run(&shared, kind, ctx, &call))
            })
        })
        .build()
}

fn run<P: EventPort>(
    shared: &Shared<P>,
    kind: ToolKind,
    ctx: &CallContext,
    call: &CallToolParams,
) -> CallToolResult {
    let Some(auth) = shared.auth.authenticate(ctx.caller()) else {
        return failure(&Refusal::unauthenticated());
    };
    let args = call.arguments.as_ref();
    let gateway = &shared.gateway;
    let answer = match kind {
        ToolKind::Read => wire::read_args(args).and_then(|a| {
            gateway
                .read(&auth, &a.stream, a.after, a.limit)
                .map(|feed| wire::feed(&a.stream, a.after, &feed))
                .map_err(|e| wire::refusal(&e))
        }),
        ToolKind::Snapshot => wire::snapshot_args(args).and_then(|stream| {
            gateway
                .snapshot(&auth, &stream)
                .map(|s| wire::snapshot(&stream, &s))
                .map_err(|e| wire::refusal(&e))
        }),
        ToolKind::Publish => wire::publish_args(args).and_then(|a| {
            let appended = gateway
                .publish(&auth, &a.key, &a.stream, &a.event, a.expected)
                .map_err(|e| wire::refusal(&e))?;
            if !appended.replayed {
                shared.changes.resource_updated(stream_uri(&a.stream));
            }
            Ok(wire::appended(&a.stream, &appended))
        }),
        ToolKind::Submit => jobs(shared).and_then(|jobs| {
            let a = wire::submit_args(args)?;
            jobs.submit(&auth, &a.key, &a.spec)
                .map(|s| wire::submission(&s))
                .map_err(|e| wire::refusal(&e))
        }),
        ToolKind::Job => jobs(shared).and_then(|jobs| {
            let id = wire::job_args(args)?;
            jobs.job(&auth, &id)
                .map(|j| wire::job(&j))
                .map_err(|e| wire::refusal(&e))
        }),
    };
    match answer {
        Ok(value) => CallToolResult {
            content: vec![ContentBlock::text(value.to_json_string())],
            structured_content: Some(value),
            ..Default::default()
        },
        Err(refusal) => failure(&refusal),
    }
}

/// Job tools are registered only with jobs, so this is a guard, not a path.
fn jobs<P>(shared: &Shared<P>) -> Result<&Jobs, Refusal> {
    shared
        .jobs
        .as_ref()
        .ok_or_else(|| Refusal::not_offered("this server offers no job tools"))
}

/// A tool failure is a result the agent can read, not a protocol error.
fn failure(refusal: &Refusal) -> CallToolResult {
    let value = refusal.to_value();
    CallToolResult {
        content: vec![ContentBlock::text(value.to_json_string())],
        structured_content: Some(value),
        is_error: Some(true),
        ..Default::default()
    }
}

/// Stream resources: reading one is its snapshot; `knows` scopes subscriptions.
struct Streams<P>(Arc<Shared<P>>);

impl<P: EventPort + Send + Sync> ResourceSource for Streams<P> {
    fn resources(&self, _ctx: &CallContext) -> Result<Vec<Resource>, ErrorData> {
        Ok(Vec::new())
    }

    fn templates(&self, _ctx: &CallContext) -> Result<Vec<ResourceTemplate>, ErrorData> {
        let mut template = ResourceTemplate::new(TEMPLATE, "event-stream");
        template.description = Some(
            "One event stream: reading it gives its head; subscribe for update hints, then \
             read the events with events_read from your cursor."
                .to_owned(),
        );
        template.mime_type = Some("application/json".to_owned());
        Ok(vec![template])
    }

    fn knows(&self, caller: &Caller, uri: &str) -> bool {
        let Some(stream) = parse_uri(uri) else {
            return false;
        };
        self.0
            .auth
            .authenticate(caller)
            .is_some_and(|auth| auth.allows(Permission::ReadEvents, &stream.repository))
    }

    fn read(
        &self,
        ctx: &CallContext,
        params: &ReadResourceParams,
    ) -> Option<Result<ReadResourceResult, ErrorData>> {
        let stream = parse_uri(&params.uri)?;
        let refused = |r: Refusal| {
            let mut e = ErrorData::new(ErrorCode::INVALID_PARAMS, r.message.clone());
            e.data = Some(r.to_value());
            e
        };
        let Some(auth) = self.0.auth.authenticate(ctx.caller()) else {
            return Some(Err(refused(Refusal::unauthenticated())));
        };
        let answer = self
            .0
            .gateway
            .snapshot(&auth, &stream)
            .map_err(|e| refused(wire::refusal(&e)))
            .map(|s| ReadResourceResult {
                contents: vec![ResourceContents::Text {
                    uri: params.uri.clone(),
                    mime_type: Some("application/json".to_owned()),
                    text: wire::snapshot(&stream, &s).to_json_string(),
                    meta: None,
                }],
                ..Default::default()
            });
        Some(answer)
    }
}

fn tool(kind: ToolKind) -> Tool {
    let (description, schema, read_only) = match kind {
        ToolKind::Read => (
            "Events of one stream after `after` (0 or absent: from the start), oldest first, \
             with the head, the cursor to pass next and freshness (`live`, or `cached` with \
             as_of_ms while the store is unreachable). Drop positions you already applied.",
            schema(&[
                ("repository", text()),
                ("stream", text()),
                ("after", integer(u64::MAX)),
                ("limit", integer(wire::MAX_LIMIT)),
            ]),
            true,
        ),
        ToolKind::Snapshot => (
            "Where one stream stands (its head). After `cursor_expired` or `stale_cursor`, \
             rebuild your state from the source of truth and resume after this head.",
            schema(&[("repository", text()), ("stream", text())]),
            true,
        ),
        ToolKind::Publish => (
            "Append one event if the stream is still at `expect` (0: empty). `key` names the \
             command: a retry with the same key returns the first result. A moved stream is \
             `stale_revision` and nothing is written. Never served while the store is down.",
            schema(&[
                ("repository", text()),
                ("stream", text()),
                ("kind", text()),
                ("schema", integer(u64::from(u16::MAX))),
                ("payload", text()),
                ("key", text()),
                ("expect", integer(u64::MAX)),
            ]),
            false,
        ),
        ToolKind::Submit => (
            "Queue one bounded job (`task`, by name) at an exact `revision` of `repository`. \
             `key` names the command: a retry with the same key returns the first job. \
             Needs submit rights on the repository; returns the job id.",
            schema(&[
                ("repository", text()),
                ("revision", text()),
                ("task", text()),
                ("cpu_seconds", integer(u64::from(u32::MAX))),
                ("memory_mib", integer(u64::from(u32::MAX))),
                ("key", text()),
            ]),
            false,
        ),
        ToolKind::Job => (
            "One job as it stands: queued, running, or finished with its verdict and \
             immutable evidence. A job you may not read is reported as not found.",
            schema(&[("job", text())]),
            true,
        ),
    };
    let mut tool = Tool::new(kind.name(), schema);
    tool.description = Some(description.to_owned());
    let mut hints = Value::object();
    hints
        .insert("readOnlyHint", read_only)
        .insert("idempotentHint", true)
        .insert("openWorldHint", false);
    tool.annotations = Some(hints);
    tool
}

fn schema(properties: &[(&str, Value)]) -> Value {
    let mut props = Value::object();
    for (name, value) in properties {
        props.insert(*name, value.clone());
    }
    let mut out = Value::object();
    out.insert("type", "object")
        .insert("properties", props)
        .insert("additionalProperties", false);
    out
}

fn text() -> Value {
    let mut out = Value::object();
    out.insert("type", "string");
    out
}

fn integer(maximum: u64) -> Value {
    let mut out = Value::object();
    out.insert("type", "integer")
        .insert("minimum", 0u64)
        .insert("maximum", maximum);
    out
}
