//! Replay records and their pinned on-disk form.
//!
//! A replay directory holds `manifest.json` (inputs and the SHA-256 of every
//! record file), `changes.jsonl`, `trials.jsonl`, `gaps.jsonl` and
//! `timings.jsonl`. Timings depend on the machine; everything else is
//! deterministic for the same inputs.

use crate::plan::Case;
use continuum_history::dataset::sha256;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

pub const SCHEMA: &str = "continuum-replay/v1";
pub const FILES: [&str; 4] = [
    "changes.jsonl",
    "trials.jsonl",
    "gaps.jsonl",
    "timings.jsonl",
];

/// A change as published for replay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeRecord {
    pub pr: u64,
    /// `single` (base = merge base with mainline) or `stacked` (base = dependency head).
    pub variant: String,
    pub change: String,
    pub base: String,
    pub head: String,
    pub dependencies: Vec<String>,
    pub paths: u64,
    /// SHA-256 of the change's canonical bytes.
    pub canonical_sha256: String,
    /// False when the base is off the first-parent mainline (stacked changes:
    /// their dependency's head).
    pub base_on_mainline: bool,
}

/// One replay trial: a closure applied to one pinned mainline revision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrialRecord {
    pub subject: String,
    pub case: Case,
    pub prs: Vec<u64>,
    pub roots: Vec<String>,
    pub members: Vec<String>,
    pub revision: String,
    /// Position of `revision` in the first-parent mainline.
    pub index: u64,
    /// Mainline positions of the subject's base and of its last pre-merge revision.
    pub base_index: u64,
    pub merge_index: u64,
    /// `applied`, `conflicted`, `missing_dependency` or `failed`.
    pub outcome: String,
    /// Conflict `path kind`, the missing dependency, or the failure reason.
    pub detail: String,
    /// The PR whose change met the conflict or lacked its dependency.
    pub blamed_pr: Option<u64>,
    /// Single changes: paths both the change and the mainline (since its base) touched.
    pub resolution_paths: Option<u64>,
    pub closure: Option<String>,
    pub application: Option<String>,
    pub candidate_tree: Option<String>,
    /// For a pair conflict: `member` when the path is the other member's, else `mainline`.
    pub conflict_source: Option<String>,
    /// Single changes that applied at their last pre-merge revision, when the
    /// historical merge commit integrated exactly this head: whether the
    /// candidate equals the merge commit's tree.
    pub reproduces_merge: Option<bool>,
    /// A change in this trial was built from a head committed after the
    /// revision: the trial is a counterfactual using content not yet written.
    pub head_after_revision: bool,
}

/// A PR the replay could not use, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gap {
    pub pr: u64,
    pub reason: String,
}

/// Wall time of one trial run, in microseconds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Timing {
    pub subject: String,
    pub revision: String,
    pub run: u64,
    pub resolve_us: u64,
    pub apply_us: u64,
}

impl ChangeRecord {
    pub fn to_json(&self) -> Value {
        json!({
            "pr": self.pr, "variant": self.variant, "change": self.change,
            "base": self.base, "head": self.head, "dependencies": self.dependencies,
            "paths": self.paths, "canonical_sha256": self.canonical_sha256,
            "base_on_mainline": self.base_on_mainline,
        })
    }

    pub fn from_json(v: &Value) -> Result<Self, String> {
        let o = obj(v)?;
        Ok(ChangeRecord {
            pr: u(o, "pr")?,
            variant: s(o, "variant")?,
            change: s(o, "change")?,
            base: s(o, "base")?,
            head: s(o, "head")?,
            dependencies: strings(o, "dependencies")?,
            paths: u(o, "paths")?,
            canonical_sha256: s(o, "canonical_sha256")?,
            base_on_mainline: o
                .get("base_on_mainline")
                .and_then(Value::as_bool)
                .ok_or("bad `base_on_mainline`")?,
        })
    }
}

impl TrialRecord {
    pub fn to_json(&self) -> Value {
        json!({
            "subject": self.subject, "case": self.case.name(), "prs": self.prs,
            "roots": self.roots, "members": self.members, "revision": self.revision,
            "index": self.index, "base_index": self.base_index, "merge_index": self.merge_index,
            "outcome": self.outcome, "detail": self.detail, "blamed_pr": self.blamed_pr,
            "resolution_paths": self.resolution_paths, "closure": self.closure,
            "application": self.application, "candidate_tree": self.candidate_tree,
            "conflict_source": self.conflict_source, "reproduces_merge": self.reproduces_merge,
            "head_after_revision": self.head_after_revision,
        })
    }

    pub fn from_json(v: &Value) -> Result<Self, String> {
        let o = obj(v)?;
        let case = Case::from_name(&s(o, "case")?).ok_or("unknown case")?;
        Ok(TrialRecord {
            subject: s(o, "subject")?,
            case,
            prs: o
                .get("prs")
                .and_then(Value::as_array)
                .ok_or("prs")?
                .iter()
                .map(|n| n.as_u64().ok_or_else(|| "prs".to_owned()))
                .collect::<Result<_, _>>()?,
            roots: strings(o, "roots")?,
            members: strings(o, "members")?,
            revision: s(o, "revision")?,
            index: u(o, "index")?,
            base_index: u(o, "base_index")?,
            merge_index: u(o, "merge_index")?,
            outcome: s(o, "outcome")?,
            detail: s(o, "detail")?,
            blamed_pr: o.get("blamed_pr").and_then(Value::as_u64),
            resolution_paths: o.get("resolution_paths").and_then(Value::as_u64),
            closure: opt_s(o, "closure"),
            application: opt_s(o, "application"),
            candidate_tree: opt_s(o, "candidate_tree"),
            conflict_source: opt_s(o, "conflict_source"),
            reproduces_merge: o.get("reproduces_merge").and_then(Value::as_bool),
            head_after_revision: o
                .get("head_after_revision")
                .and_then(Value::as_bool)
                .ok_or("head_after_revision")?,
        })
    }
}

impl Gap {
    pub fn to_json(&self) -> Value {
        json!({"pr": self.pr, "reason": self.reason})
    }

    pub fn from_json(v: &Value) -> Result<Self, String> {
        let o = obj(v)?;
        Ok(Gap {
            pr: u(o, "pr")?,
            reason: s(o, "reason")?,
        })
    }
}

impl Timing {
    pub fn to_json(&self) -> Value {
        json!({
            "subject": self.subject, "revision": self.revision, "run": self.run,
            "resolve_us": self.resolve_us, "apply_us": self.apply_us,
        })
    }

    pub fn from_json(v: &Value) -> Result<Self, String> {
        let o = obj(v)?;
        Ok(Timing {
            subject: s(o, "subject")?,
            revision: s(o, "revision")?,
            run: u(o, "run")?,
            resolve_us: u(o, "resolve_us")?,
            apply_us: u(o, "apply_us")?,
        })
    }
}

/// A complete replay: inputs plus records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Replay {
    /// Inputs and environment; `files` is filled on write.
    pub manifest: Map<String, Value>,
    pub changes: Vec<ChangeRecord>,
    pub trials: Vec<TrialRecord>,
    pub gaps: Vec<Gap>,
    pub timings: Vec<Timing>,
}

fn lines(values: impl Iterator<Item = Value>) -> String {
    values.map(|v| format!("{v}\n")).collect()
}

impl Replay {
    /// Refuses a history dataset other than the one this replay pinned, by
    /// the sha256 of its `manifest.json`.
    pub fn verify_history(&self, history_manifest_sha256: &str) -> Result<(), String> {
        match self
            .manifest
            .get("history_manifest_sha256")
            .and_then(Value::as_str)
        {
            Some(pinned) if pinned == history_manifest_sha256 => Ok(()),
            Some(pinned) => Err(format!(
                "history manifest sha256 {history_manifest_sha256} is not the pinned {pinned}"
            )),
            None => Err("replay manifest pins no history manifest".into()),
        }
    }

    fn bodies(&self) -> [String; 4] {
        [
            lines(self.changes.iter().map(ChangeRecord::to_json)),
            lines(self.trials.iter().map(TrialRecord::to_json)),
            lines(self.gaps.iter().map(Gap::to_json)),
            lines(self.timings.iter().map(Timing::to_json)),
        ]
    }

    /// Writes the record files and a manifest pinning their digests.
    pub fn write(&mut self, dir: &Path) -> Result<(), String> {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let bodies = self.bodies();
        let files: Map<String, Value> = FILES
            .iter()
            .zip(&bodies)
            .map(|(n, b)| ((*n).to_owned(), json!(sha256(b.as_bytes()))))
            .collect();
        self.manifest.insert("schema".into(), json!(SCHEMA));
        self.manifest.insert("files".into(), Value::Object(files));
        for (name, body) in FILES.iter().zip(&bodies) {
            write(&dir.join(name), body)?;
        }
        let manifest = serde_json::to_string_pretty(&Value::Object(self.manifest.clone()))
            .map_err(|e| e.to_string())?;
        write(&dir.join("manifest.json"), &format!("{manifest}\n"))
    }

    /// Reads a replay directory, refusing any record file the manifest does not pin.
    pub fn load(dir: &Path) -> Result<Self, String> {
        let manifest: Value = serde_json::from_slice(&read(&dir.join("manifest.json"))?)
            .map_err(|e| format!("manifest.json: {e}"))?;
        let manifest = manifest
            .as_object()
            .cloned()
            .ok_or("manifest is not an object")?;
        if manifest.get("schema").and_then(Value::as_str) != Some(SCHEMA) {
            return Err(format!("manifest schema is not {SCHEMA}"));
        }
        let pins = manifest
            .get("files")
            .and_then(Value::as_object)
            .ok_or("manifest files")?;
        let mut texts = BTreeMap::new();
        for name in FILES {
            let bytes = read(&dir.join(name))?;
            let pinned = pins.get(name).and_then(Value::as_str).unwrap_or_default();
            if sha256(&bytes) != pinned {
                return Err(format!("{name}: bytes differ from the manifest's sha256"));
            }
            texts.insert(
                name,
                String::from_utf8(bytes).map_err(|e| format!("{name}: {e}"))?,
            );
        }
        let parse = |name: &str| -> Result<Vec<Value>, String> {
            texts[name]
                .lines()
                .map(|l| serde_json::from_str(l).map_err(|e| format!("{name}: {e}")))
                .collect()
        };
        Ok(Replay {
            manifest,
            changes: parse("changes.jsonl")?
                .iter()
                .map(ChangeRecord::from_json)
                .collect::<Result<_, _>>()?,
            trials: parse("trials.jsonl")?
                .iter()
                .map(TrialRecord::from_json)
                .collect::<Result<_, _>>()?,
            gaps: parse("gaps.jsonl")?
                .iter()
                .map(Gap::from_json)
                .collect::<Result<_, _>>()?,
            timings: parse("timings.jsonl")?
                .iter()
                .map(Timing::from_json)
                .collect::<Result<_, _>>()?,
        })
    }
}

fn read(path: &Path) -> Result<Vec<u8>, String> {
    fs::read(path).map_err(|e| format!("{}: {e}", path.display()))
}

fn write(path: &Path, text: &str) -> Result<(), String> {
    fs::write(path, text).map_err(|e| format!("{}: {e}", path.display()))
}

fn obj(v: &Value) -> Result<&Map<String, Value>, String> {
    v.as_object().ok_or_else(|| "expected an object".to_owned())
}

fn u(o: &Map<String, Value>, key: &str) -> Result<u64, String> {
    o.get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("bad `{key}`"))
}

fn s(o: &Map<String, Value>, key: &str) -> Result<String, String> {
    o.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("bad `{key}`"))
}

fn opt_s(o: &Map<String, Value>, key: &str) -> Option<String> {
    o.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn strings(o: &Map<String, Value>, key: &str) -> Result<Vec<String>, String> {
    o.get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| format!("bad `{key}`"))?
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("bad `{key}`"))
        })
        .collect()
}
