//! One JSON line per shadow decision.

use crate::{Error, Step};
use serde_json::{Map, Value, json};
use std::io::Write;
use std::path::Path;

/// Record schema, on every line.
pub const SCHEMA: &str = "continuum-shadow/v1";

/// How the pull request fits the base it was shadowed on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fit {
    /// Converge's exact-path application succeeded.
    Exact,
    /// It was refused at `path`, but Git's three-way merge is clean: the
    /// author's agent would have to rebase first. The merged result is
    /// validated in its place.
    Rebased { path: String },
    /// Git's merge conflicts too, so nothing is validated.
    Conflict { path: String },
}

/// What Converge would have done.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Every required check passed and the base had not moved.
    Promote,
    /// The gate refused the evidence; the reason names the check.
    Refuse(String),
    /// The checks passed, but the branch had moved to `tip`: validate again.
    Stale { tip: String },
    /// The change does not apply; nothing ran.
    Conflict,
    /// No evidence was produced. A fault of the shadow run, not of the change.
    Error(String),
}

impl Decision {
    pub fn name(&self) -> &'static str {
        match self {
            Decision::Promote => "promote",
            Decision::Refuse(_) => "refuse",
            Decision::Stale { .. } => "stale",
            Decision::Conflict => "conflict",
            Decision::Error(_) => "error",
        }
    }

    fn detail(&self) -> Option<&str> {
        match self {
            Decision::Refuse(why) | Decision::Error(why) => Some(why),
            Decision::Stale { tip } => Some(tip),
            Decision::Promote | Decision::Conflict => None,
        }
    }
}

/// The validation scope Converge's policy chose.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    /// Why every member is validated; `None` when a subset was selected.
    pub full: Option<String>,
    pub members: usize,
    pub selected: usize,
    /// Members selected if files no member owns were ignored, or `None` if
    /// even then every member is validated. For comparison only: never used.
    pub owned_only: Option<usize>,
}

/// One check of the validation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub name: String,
    pub passed: bool,
    pub ms: u64,
    pub peak_bytes: Option<u64>,
}

/// One pull request, shadowed once on one base.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub pr: u64,
    pub head: String,
    pub base: String,
    /// Shadowed against the live branch, not a past tip.
    pub live: bool,
    /// 1, then one more per revalidation after the branch moved.
    pub round: u32,
    pub fit: Fit,
    pub selection: Selection,
    pub paths: Vec<String>,
    pub checks: Vec<Check>,
    /// When Converge started on it and when it decided, Unix ms.
    pub started_ms: u64,
    pub decided_ms: u64,
    /// Import, plan, materialize and bind.
    pub prepare_ms: u64,
    /// Waiting for a validation slot.
    pub queue_ms: u64,
    /// The whole attempt: worktree, dependency cache, checks, recording.
    pub run_ms: u64,
    pub decision: Decision,
    /// GitHub's side, Unix seconds.
    pub queued_at: Option<i64>,
    pub merged_at: Option<i64>,
    pub gate: Option<String>,
    /// The rules it was decided under ([`crate::engine::rules`]). `None` in
    /// records from before they were kept.
    pub rules: Option<String>,
}

impl Record {
    pub fn to_json(&self) -> Value {
        let (fit, fit_path) = match &self.fit {
            Fit::Exact => ("exact", None),
            Fit::Rebased { path } => ("rebased", Some(path)),
            Fit::Conflict { path } => ("conflict", Some(path)),
        };
        let checks: Vec<Value> = self
            .checks
            .iter()
            .map(|c| {
                json!({"name": c.name, "passed": c.passed, "ms": c.ms,
                       "peak_bytes": c.peak_bytes})
            })
            .collect();
        json!({
            "schema": SCHEMA,
            "pr": self.pr, "head": self.head, "base": self.base,
            "live": self.live, "round": self.round,
            "fit": fit, "fit_path": fit_path,
            "full": self.selection.full, "members": self.selection.members,
            "selected": self.selection.selected, "owned_only": self.selection.owned_only,
            "paths": self.paths, "checks": checks,
            "started_ms": self.started_ms, "decided_ms": self.decided_ms,
            "prepare_ms": self.prepare_ms, "queue_ms": self.queue_ms, "run_ms": self.run_ms,
            "decision": self.decision.name(), "detail": self.decision.detail(),
            "queued_at": self.queued_at, "merged_at": self.merged_at, "gate": self.gate,
            "rules": self.rules,
        })
    }

    pub fn from_json(v: &Value) -> Result<Self, Error> {
        let o = Fields(v.as_object().ok_or("not an object").step("read a record")?);
        if o.text("schema")? != SCHEMA {
            return Err("unknown schema").step("read a record");
        }
        let fit_path = || o.text("fit_path");
        let fit = match o.text("fit")?.as_str() {
            "exact" => Fit::Exact,
            "rebased" => Fit::Rebased { path: fit_path()? },
            "conflict" => Fit::Conflict { path: fit_path()? },
            _ => return Err("unknown fit").step("read a record"),
        };
        let detail = || o.text("detail");
        let decision = match o.text("decision")?.as_str() {
            "promote" => Decision::Promote,
            "refuse" => Decision::Refuse(detail()?),
            "stale" => Decision::Stale { tip: detail()? },
            "conflict" => Decision::Conflict,
            "error" => Decision::Error(detail()?),
            _ => return Err("unknown decision").step("read a record"),
        };
        let checks = o
            .list("checks")?
            .iter()
            .map(|c| {
                let c = Fields(c.as_object().ok_or("bad check").step("read a record")?);
                Ok(Check {
                    name: c.text("name")?,
                    passed: c.flag("passed")?,
                    ms: c.uint("ms")?,
                    peak_bytes: c.0.get("peak_bytes").and_then(Value::as_u64),
                })
            })
            .collect::<Result<_, Error>>()?;
        let paths = o
            .list("paths")?
            .iter()
            .map(|p| p.as_str().map(str::to_owned).ok_or("bad path"))
            .collect::<Result<_, _>>()
            .step("read a record")?;
        Ok(Self {
            pr: o.uint("pr")?,
            head: o.text("head")?,
            base: o.text("base")?,
            live: o.flag("live")?,
            round: u32::try_from(o.uint("round")?).step("read a record")?,
            fit,
            selection: Selection {
                full: o.text("full").ok(),
                members: o.size("members")?,
                selected: o.size("selected")?,
                owned_only: o.size("owned_only").ok(),
            },
            paths,
            checks,
            started_ms: o.uint("started_ms")?,
            decided_ms: o.uint("decided_ms")?,
            prepare_ms: o.uint("prepare_ms")?,
            queue_ms: o.uint("queue_ms")?,
            run_ms: o.uint("run_ms")?,
            decision,
            queued_at: o.0.get("queued_at").and_then(Value::as_i64),
            merged_at: o.0.get("merged_at").and_then(Value::as_i64),
            gate: o.text("gate").ok(),
            rules: o.text("rules").ok(),
        })
    }

    /// Time spent in the checks alone.
    pub fn checks_ms(&self) -> u64 {
        self.checks.iter().map(|c| c.ms).sum()
    }
}

struct Fields<'a>(&'a Map<String, Value>);

impl Fields<'_> {
    fn get<T>(&self, name: &str, read: impl FnOnce(&Value) -> Option<T>) -> Result<T, Error> {
        self.0
            .get(name)
            .and_then(read)
            .ok_or_else(|| format!("missing or bad `{name}`"))
            .step("read a record")
    }
    fn text(&self, name: &str) -> Result<String, Error> {
        self.get(name, |v| v.as_str().map(str::to_owned))
    }
    fn uint(&self, name: &str) -> Result<u64, Error> {
        self.get(name, Value::as_u64)
    }
    fn size(&self, name: &str) -> Result<usize, Error> {
        usize::try_from(self.uint(name)?).step("read a record")
    }
    fn flag(&self, name: &str) -> Result<bool, Error> {
        self.get(name, Value::as_bool)
    }
    fn list(&self, name: &str) -> Result<Vec<Value>, Error> {
        self.get(name, |v| v.as_array().cloned())
    }
}

/// Append one record and flush it, so a killed run keeps what it decided.
pub fn append(path: &Path, record: &Record) -> Result<(), Error> {
    let mut file = std::fs::File::options()
        .create(true)
        .append(true)
        .open(path)
        .step("open the records")?;
    writeln!(file, "{}", record.to_json()).step("append a record")?;
    file.sync_data().step("append a record")
}

/// Every record in `path`, in the order written; none if there is no file.
pub fn load(path: &Path) -> Result<Vec<Record>, Error> {
    let text = match std::fs::read_to_string(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        other => other.step("read the records")?,
    };
    text.lines()
        .map(|line| Record::from_json(&serde_json::from_str(line).step("read a record")?))
        .collect()
}
