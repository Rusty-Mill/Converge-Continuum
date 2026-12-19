//! The JSON contract of the agent tools: argument parsing (untrusted input) and
//! answer encoding. Only stable names and numbers cross it, never Rust debug
//! output. See `docs/agent-mcp-v1.md`.

use crate::{Feed, Freshness, GatewayError, Snapshot, stream_uri};
use continuum_kernel::GitObjectId;
use continuum_ports::{
    Appended, Applied, CONTRACT, Event, EventKind, ExpectedVersion, IdempotencyKey, Job, JobId,
    JobSpec, JobState, Limits, PortError, RepositoryId, SourceRevision, Stream, StreamName,
    Submission, TaskName, Verdict, Version,
};
use rusty_mcp_server::json::Value;

/// Most events one `events_read` returns.
pub const MAX_LIMIT: u64 = 256;
/// Events returned when a read names no `limit`.
pub const DEFAULT_LIMIT: u64 = 64;

/// A refusal on the wire: a stable code, a message and any details.
#[derive(Clone, Debug, PartialEq)]
pub struct Refusal {
    pub code: &'static str,
    pub message: String,
    pub details: Vec<(&'static str, Value)>,
}

impl Refusal {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: Vec::new(),
        }
    }
    fn with(mut self, key: &'static str, value: impl Into<Value>) -> Self {
        self.details.push((key, value.into()));
        self
    }
    pub(crate) fn not_offered(message: &str) -> Self {
        Self::new("not_offered", message)
    }
    pub(crate) fn unauthenticated() -> Self {
        Self::new("unauthenticated", "no credentials accepted for this caller")
    }
    pub fn to_value(&self) -> Value {
        let mut out = Value::object();
        out.insert("error", self.code)
            .insert("message", self.message.as_str());
        for (key, value) in &self.details {
            out.insert(*key, value.clone());
        }
        out
    }
}

fn invalid(message: impl Into<String>) -> Refusal {
    Refusal::new("invalid_arguments", message)
}

fn position(v: Option<Version>) -> Value {
    v.map_or(Value::Null, |v| Value::from(v.get()))
}

fn head_text(v: Option<Version>) -> String {
    v.map_or_else(|| "empty".to_owned(), |v| v.get().to_string())
}

/// The refusal for a gateway error.
pub fn refusal(e: &GatewayError) -> Refusal {
    match e {
        GatewayError::QuotaExceeded { retry_after_ms } => {
            Refusal::new("quota_exceeded", "call budget spent for this window")
                .with("retry_after_ms", *retry_after_ms)
        }
        GatewayError::StaleCursor { cursor, head } => Refusal::new(
            "stale_cursor",
            format!(
                "cursor {} is past the stream head ({}); take a snapshot",
                cursor.get(),
                head_text(*head)
            ),
        )
        .with("head", position(*head)),
        GatewayError::StaleRevision { head, .. } => Refusal::new(
            "stale_revision",
            format!(
                "stream moved to {}; nothing written, re-read and decide again",
                head_text(*head)
            ),
        )
        .with("head", position(*head)),
        GatewayError::CursorExpired { oldest } => Refusal::new(
            "cursor_expired",
            "events after the cursor are no longer retained; take a snapshot",
        )
        .with("oldest", oldest.get()),
        GatewayError::Gap { expected, found } => Refusal::new(
            "gap",
            format!(
                "source skipped from {} to {}; nothing delivered",
                expected.get(),
                found.get()
            ),
        ),
        GatewayError::Port(e) => port_refusal(e),
    }
}

fn port_refusal(e: &PortError) -> Refusal {
    match e {
        PortError::Invalid(why) => Refusal::new("invalid", why.as_str()),
        PortError::Forbidden {
            permission,
            repository,
        } => Refusal::new(
            "forbidden",
            format!(
                "{} not granted on {}",
                permission_name(*permission),
                repository
            ),
        ),
        PortError::NotFound(_) => Refusal::new("not_found", "not found"),
        PortError::IdempotencyConflict(key) => Refusal::new(
            "idempotency_conflict",
            format!("key {key} already names another command"),
        ),
        PortError::Unsupported(v) => Refusal::new("unsupported", format!("contract {v}")),
        PortError::Unavailable { applied, .. } => {
            let applied = match applied {
                Applied::No => "no",
                Applied::Unknown => "unknown",
            };
            Refusal::new(
                "unavailable",
                "the event store is unavailable; retry with the same key",
            )
            .with("applied", applied)
        }
        PortError::VersionConflict { actual, .. } => {
            Refusal::new("stale_revision", "version conflict").with("head", position(*actual))
        }
        PortError::StaleRevision { .. }
        | PortError::NotReady(_)
        | PortError::CursorExpired { .. } => Refusal::new("refused", "refused by the event store"),
    }
}

fn permission_name(p: continuum_ports::Permission) -> &'static str {
    use continuum_ports::Permission as P;
    match p {
        P::ReadChanges => "read_changes",
        P::PublishChanges => "publish_changes",
        P::DefineTransactions => "define_transactions",
        P::ReadIntelligence => "read_intelligence",
        P::SubmitJobs => "submit_jobs",
        P::ReadJobs => "read_jobs",
        P::AssessIntegration => "assess_integration",
        P::Promote => "promote",
        P::ReadEvents => "read_events",
        P::AppendEvents => "append_events",
    }
}

struct Args<'a>(&'a Value);

impl<'a> Args<'a> {
    fn new(arguments: Option<&'a Value>, allowed: &[&str]) -> Result<Self, Refusal> {
        let value = arguments.ok_or_else(|| invalid("arguments are required"))?;
        let map = value
            .as_object()
            .ok_or_else(|| invalid("arguments must be an object"))?;
        if let Some(key) = map.keys().find(|k| !allowed.contains(&k.as_str())) {
            return Err(invalid(format!("unknown argument `{key}`")));
        }
        Ok(Self(value))
    }
    fn text(&self, key: &str) -> Result<&'a str, Refusal> {
        self.0
            .get(key)
            .and_then(Value::as_str)
            .ok_or_else(|| invalid(format!("`{key}` must be a string")))
    }
    fn number(&self, key: &str, default: u64, max: u64) -> Result<u64, Refusal> {
        let Some(value) = self.0.get(key) else {
            return Ok(default);
        };
        value
            .as_u64()
            .filter(|n| *n <= max)
            .ok_or_else(|| invalid(format!("`{key}` must be an integer from 0 to {max}")))
    }
    fn required_number(&self, key: &str) -> Result<u64, Refusal> {
        if self.0.get(key).is_none() {
            return Err(invalid(format!("`{key}` is required")));
        }
        self.number(key, 0, u64::MAX)
    }
    fn stream(&self) -> Result<Stream, Refusal> {
        let refuse = |e: PortError| port_refusal(&e);
        Ok(Stream {
            repository: RepositoryId::new(self.text("repository")?).map_err(refuse)?,
            name: StreamName::new(self.text("stream")?).map_err(refuse)?,
        })
    }
}

/// `events_read`.
#[derive(Debug)]
pub struct ReadArgs {
    pub stream: Stream,
    pub after: Option<Version>,
    pub limit: usize,
}

pub fn read_args(arguments: Option<&Value>) -> Result<ReadArgs, Refusal> {
    let args = Args::new(arguments, &["repository", "stream", "after", "limit"])?;
    let limit = args.number("limit", DEFAULT_LIMIT, MAX_LIMIT)?;
    if limit == 0 {
        return Err(invalid("`limit` must be at least 1"));
    }
    Ok(ReadArgs {
        stream: args.stream()?,
        after: Version::new(args.number("after", 0, u64::MAX)?),
        limit: usize::try_from(limit).map_err(|_| invalid("`limit` too large"))?,
    })
}

/// `events_snapshot`.
pub fn snapshot_args(arguments: Option<&Value>) -> Result<Stream, Refusal> {
    Args::new(arguments, &["repository", "stream"])?.stream()
}

/// `events_publish`.
#[derive(Debug)]
pub struct PublishArgs {
    pub stream: Stream,
    pub key: IdempotencyKey,
    pub event: Event,
    pub expected: ExpectedVersion,
}

pub fn publish_args(arguments: Option<&Value>) -> Result<PublishArgs, Refusal> {
    let args = Args::new(
        arguments,
        &[
            "repository",
            "stream",
            "kind",
            "schema",
            "payload",
            "key",
            "expect",
        ],
    )?;
    let refuse = |e: PortError| port_refusal(&e);
    let schema = u16::try_from(args.number("schema", 1, u64::from(u16::MAX))?)
        .map_err(|_| invalid("`schema` out of range"))?;
    let kind = EventKind::new(args.text("kind")?).map_err(refuse)?;
    let event =
        Event::new(kind, schema, args.text("payload")?.as_bytes().to_vec()).map_err(refuse)?;
    let expected = match Version::new(args.required_number("expect")?) {
        None => ExpectedVersion::Absent,
        Some(v) => ExpectedVersion::Exactly(v),
    };
    Ok(PublishArgs {
        stream: args.stream()?,
        key: IdempotencyKey::new(args.text("key")?).map_err(refuse)?,
        event,
        expected,
    })
}

fn freshness(f: Freshness) -> Value {
    let mut out = Value::object();
    match f {
        Freshness::Live => {
            out.insert("state", "live");
        }
        Freshness::Cached { as_of } => {
            out.insert("state", "cached").insert("as_of_ms", as_of.0);
        }
    }
    out
}

fn envelope(stream: &Stream) -> Value {
    let mut out = Value::object();
    out.insert("contract", CONTRACT.to_string())
        .insert("uri", stream_uri(stream))
        .insert("repository", stream.repository.as_str())
        .insert("stream", stream.name.as_str());
    out
}

pub fn feed(stream: &Stream, after: Option<Version>, feed: &Feed) -> Value {
    let events: Vec<Value> = feed
        .events
        .iter()
        .map(|r| {
            let mut e = Value::object();
            e.insert("position", r.position.get())
                .insert("kind", r.event.kind().as_str())
                .insert("schema", u64::from(r.event.schema()));
            match std::str::from_utf8(r.event.payload()) {
                Ok(text) => e.insert("payload", text),
                Err(_) => e.insert("payload_hex", hex(r.event.payload())),
            };
            e
        })
        .collect();
    let cursor = feed.events.last().map(|r| r.position).or(after);
    let mut out = envelope(stream);
    out.insert("events", Value::from(events))
        .insert("head", position(feed.head))
        .insert("cursor", position(cursor))
        .insert("caught_up", cursor == feed.head)
        .insert("freshness", freshness(feed.freshness));
    out
}

pub fn snapshot(stream: &Stream, snapshot: &Snapshot) -> Value {
    let mut out = envelope(stream);
    out.insert("head", position(snapshot.head))
        .insert("freshness", freshness(snapshot.freshness));
    out
}

pub fn appended(stream: &Stream, appended: &Appended) -> Value {
    let mut out = envelope(stream);
    out.insert("position", appended.position.get())
        .insert("replayed", appended.replayed);
    out
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `jobs_submit`.
#[derive(Debug)]
pub struct SubmitArgs {
    pub key: IdempotencyKey,
    pub spec: JobSpec,
}

/// A Git object id as lowercase hex: 40 digits for SHA-1, 64 for SHA-256.
fn revision(text: &str) -> Result<GitObjectId, Refusal> {
    let format = match text.len() {
        40 => 1,
        64 => 2,
        _ => return Err(invalid("`revision` must be 40 or 64 lowercase hex digits")),
    };
    GitObjectId::from_hex(format, text)
        .map_err(|_| invalid("`revision` must be 40 or 64 lowercase hex digits"))
}

fn revision_hex(id: &GitObjectId) -> String {
    match id {
        GitObjectId::Sha1(b) => hex(b),
        GitObjectId::Sha256(b) => hex(b),
    }
}

pub fn submit_args(arguments: Option<&Value>) -> Result<SubmitArgs, Refusal> {
    let args = Args::new(
        arguments,
        &[
            "repository",
            "revision",
            "task",
            "cpu_seconds",
            "memory_mib",
            "key",
        ],
    )?;
    let refuse = |e: PortError| port_refusal(&e);
    let bound = |key: &str| -> Result<u32, Refusal> {
        let n = args.required_number(key)?;
        u32::try_from(n).map_err(|_| invalid(format!("`{key}` must be at most {}", u32::MAX)))
    };
    let limits = Limits::new(bound("cpu_seconds")?, bound("memory_mib")?).map_err(refuse)?;
    Ok(SubmitArgs {
        key: IdempotencyKey::new(args.text("key")?).map_err(refuse)?,
        spec: JobSpec {
            at: SourceRevision {
                repository: RepositoryId::new(args.text("repository")?).map_err(refuse)?,
                revision: revision(args.text("revision")?)?,
            },
            task: TaskName::new(args.text("task")?).map_err(refuse)?,
            limits,
        },
    })
}

/// `job_get`.
pub fn job_args(arguments: Option<&Value>) -> Result<JobId, Refusal> {
    let args = Args::new(arguments, &["job"])?;
    JobId::new(args.text("job")?).map_err(|e| port_refusal(&e))
}

pub fn submission(submission: &Submission) -> Value {
    let mut out = Value::object();
    out.insert("contract", CONTRACT.to_string())
        .insert("job", submission.job.as_str())
        .insert("replayed", submission.replayed);
    out
}

pub fn job(job: &Job) -> Value {
    let mut limits = Value::object();
    limits
        .insert("cpu_seconds", u64::from(job.spec.limits.cpu_seconds()))
        .insert("memory_mib", u64::from(job.spec.limits.memory_mib()));
    let mut out = Value::object();
    out.insert("contract", CONTRACT.to_string())
        .insert("job", job.id.as_str())
        .insert("repository", job.spec.at.repository.as_str())
        .insert("revision", revision_hex(&job.spec.at.revision))
        .insert("task", job.spec.task.as_str())
        .insert("limits", limits);
    match job.state {
        JobState::Queued => {
            out.insert("state", "queued");
        }
        JobState::Running => {
            out.insert("state", "running");
        }
        JobState::Finished(done) => {
            let verdict = match done.verdict {
                Verdict::Passed => "passed",
                Verdict::Failed => "failed",
            };
            out.insert("state", "finished")
                .insert("verdict", verdict)
                .insert("evidence", done.evidence.to_string());
        }
    }
    out
}
