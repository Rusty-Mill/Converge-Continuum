//! Normalized history records: what a fixture stores and metrics read.
//!
//! Records keep only identities, timestamps and outcomes. Bodies, messages,
//! logins and logs are never projected. A timestamp the source lacked stays
//! `None` so later stages report it as missing instead of guessing.

use crate::time::{self, Ts};
use serde_json::{Map, Value, json};

/// One pull request timeline event that metrics read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    ReadyForReview,
    ConvertToDraft,
    /// `added_to_merge_queue`.
    Enqueued,
    /// `removed_from_merge_queue`, including the removal at merge.
    Dequeued,
    /// `head_ref_force_pushed`: the head was rewritten (rebase or rework; cause unknown).
    ForcePushed,
    /// A submitted review.
    Reviewed,
    /// A commit on the final head; `at` is its committer date.
    Committed,
    Merged,
}

impl Kind {
    const ALL: [(Kind, &'static str); 8] = [
        (Kind::ReadyForReview, "ready_for_review"),
        (Kind::ConvertToDraft, "convert_to_draft"),
        (Kind::Enqueued, "added_to_merge_queue"),
        (Kind::Dequeued, "removed_from_merge_queue"),
        (Kind::ForcePushed, "head_ref_force_pushed"),
        (Kind::Reviewed, "reviewed"),
        (Kind::Committed, "committed"),
        (Kind::Merged, "merged"),
    ];

    /// GitHub's timeline event name.
    pub fn name(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|(k, _)| *k == self)
            .map_or("unknown", |(_, n)| n)
    }

    /// The kind for a GitHub timeline event name; `None` for events metrics ignore.
    pub fn from_name(name: &str) -> Option<Kind> {
        Self::ALL.iter().find(|(_, n)| *n == name).map(|(k, _)| *k)
    }
}

/// A timeline event; `at` is `None` when the source carried no usable time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Event {
    pub at: Option<Ts>,
    pub kind: Kind,
}

/// A merged pull request and the timeline events metrics read, in source order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pr {
    pub number: u64,
    pub created_at: Option<Ts>,
    pub merged_at: Option<Ts>,
    pub base: String,
    pub head_sha: String,
    pub merge_commit_sha: Option<String>,
    /// Commit SHAs the timeline lists (final head only; force-pushed ones vanish).
    pub commits: Vec<String>,
    pub events: Vec<Event>,
}

/// Which trigger started a workflow run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Trigger {
    PullRequest,
    MergeGroup,
}

impl Trigger {
    /// GitHub's event name.
    pub fn name(self) -> &'static str {
        match self {
            Trigger::PullRequest => "pull_request",
            Trigger::MergeGroup => "merge_group",
        }
    }

    pub fn from_name(name: &str) -> Option<Trigger> {
        match name {
            "pull_request" => Some(Trigger::PullRequest),
            "merge_group" => Some(Trigger::MergeGroup),
            _ => None,
        }
    }
}

/// What evidence ties a run to its PR.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Attribution {
    /// The run's `pull_requests` field names exactly this cohort PR.
    PullRequestField,
    /// The run names no PR; its head SHA is a commit on this PR's timeline only.
    HeadSha,
    /// A merge-group run whose queue branch `pr-N` names this PR. N anchors the
    /// group; other PRs the group contained are not recorded.
    QueueAnchor,
}

impl Attribution {
    pub fn name(self) -> &'static str {
        match self {
            Attribution::PullRequestField => "pull_requests",
            Attribution::HeadSha => "head_sha",
            Attribution::QueueAnchor => "queue_anchor",
        }
    }

    pub fn from_name(name: &str) -> Option<Attribution> {
        [
            Attribution::PullRequestField,
            Attribution::HeadSha,
            Attribution::QueueAnchor,
        ]
        .into_iter()
        .find(|a| a.name() == name)
    }
}

/// A GitHub Actions workflow run as the API reported its latest attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
    pub id: u64,
    pub workflow_id: u64,
    pub trigger: Trigger,
    /// The cohort pull request the run is attributed to, by `attribution`.
    pub pr: u64,
    pub attribution: Attribution,
    pub head_sha: String,
    /// Latest attempt number; earlier attempts' timings are not in the record.
    pub attempt: u32,
    pub created_at: Option<Ts>,
    pub started_at: Option<Ts>,
    pub updated_at: Option<Ts>,
    pub conclusion: Option<String>,
}

/// Why a fixture line could not be read.
#[derive(Debug, PartialEq, Eq)]
pub struct DecodeError(pub String);

impl Pr {
    /// The fixture line for this record.
    pub fn to_json(&self) -> Value {
        let events: Vec<Value> = self
            .events
            .iter()
            .map(|e| json!({"at": e.at.map(time::format), "kind": e.kind.name()}))
            .collect();
        json!({
            "number": self.number,
            "created_at": self.created_at.map(time::format),
            "merged_at": self.merged_at.map(time::format),
            "base": self.base,
            "head_sha": self.head_sha,
            "merge_commit_sha": self.merge_commit_sha,
            "commits": self.commits,
            "events": events,
        })
    }

    /// Reads a fixture line written by [`Pr::to_json`].
    pub fn from_json(v: &Value) -> Result<Pr, DecodeError> {
        let o = object(v)?;
        let events = array(o, "events")?
            .iter()
            .map(|e| {
                let e = object(e)?;
                let kind = Kind::from_name(&string(e, "kind")?)
                    .ok_or_else(|| DecodeError("unknown event kind".into()))?;
                Ok(Event {
                    at: opt_time(e, "at")?,
                    kind,
                })
            })
            .collect::<Result<_, DecodeError>>()?;
        let commits = array(o, "commits")?
            .iter()
            .map(|c| c.as_str().map(str::to_owned).ok_or_else(|| err("commits")))
            .collect::<Result<_, _>>()?;
        Ok(Pr {
            number: uint(o, "number")?,
            created_at: opt_time(o, "created_at")?,
            merged_at: opt_time(o, "merged_at")?,
            base: string(o, "base")?,
            head_sha: string(o, "head_sha")?,
            merge_commit_sha: opt_string(o, "merge_commit_sha")?,
            commits,
            events,
        })
    }
}

impl Run {
    /// The fixture line for this record.
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "workflow_id": self.workflow_id,
            "trigger": self.trigger.name(),
            "pr": self.pr,
            "attribution": self.attribution.name(),
            "head_sha": self.head_sha,
            "attempt": self.attempt,
            "created_at": self.created_at.map(time::format),
            "started_at": self.started_at.map(time::format),
            "updated_at": self.updated_at.map(time::format),
            "conclusion": self.conclusion,
        })
    }

    /// Reads a fixture line written by [`Run::to_json`].
    pub fn from_json(v: &Value) -> Result<Run, DecodeError> {
        let o = object(v)?;
        let trigger = Trigger::from_name(&string(o, "trigger")?).ok_or_else(|| err("trigger"))?;
        let attempt = u32::try_from(uint(o, "attempt")?).map_err(|_| err("attempt"))?;
        Ok(Run {
            id: uint(o, "id")?,
            workflow_id: uint(o, "workflow_id")?,
            trigger,
            pr: uint(o, "pr")?,
            attribution: Attribution::from_name(&string(o, "attribution")?)
                .ok_or_else(|| err("attribution"))?,
            head_sha: string(o, "head_sha")?,
            attempt,
            created_at: opt_time(o, "created_at")?,
            started_at: opt_time(o, "started_at")?,
            updated_at: opt_time(o, "updated_at")?,
            conclusion: opt_string(o, "conclusion")?,
        })
    }
}

fn err(field: &str) -> DecodeError {
    DecodeError(format!("bad or missing field `{field}`"))
}

pub(crate) fn object(v: &Value) -> Result<&Map<String, Value>, DecodeError> {
    v.as_object()
        .ok_or_else(|| DecodeError("expected an object".into()))
}

pub(crate) fn array<'a>(
    o: &'a Map<String, Value>,
    key: &str,
) -> Result<&'a Vec<Value>, DecodeError> {
    o.get(key).and_then(Value::as_array).ok_or_else(|| err(key))
}

pub(crate) fn uint(o: &Map<String, Value>, key: &str) -> Result<u64, DecodeError> {
    o.get(key).and_then(Value::as_u64).ok_or_else(|| err(key))
}

pub(crate) fn string(o: &Map<String, Value>, key: &str) -> Result<String, DecodeError> {
    o.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| err(key))
}

pub(crate) fn opt_string(o: &Map<String, Value>, key: &str) -> Result<Option<String>, DecodeError> {
    match o.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(err(key)),
    }
}

/// A present timestamp must parse; absent or null is a recorded gap.
pub(crate) fn opt_time(o: &Map<String, Value>, key: &str) -> Result<Option<Ts>, DecodeError> {
    match opt_string(o, key)? {
        None => Ok(None),
        Some(text) => time::parse(&text).map(Some).ok_or_else(|| err(key)),
    }
}
