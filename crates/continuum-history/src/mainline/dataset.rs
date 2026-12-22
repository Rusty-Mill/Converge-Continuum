//! The pinned mainline dataset: `manifest.json`, `landings.jsonl` and
//! `main_runs.jsonl`, each record file refused if its bytes differ from the
//! manifest's digest.

use super::revert::Revert;
use crate::dataset::{
    Error, MANIFEST, Page, create_dir, files_from, lines, pages_from, pages_json, parse, pretty,
    read, records, sha256, write,
};
use crate::model::{DecodeError, array, object, opt_string, opt_time, string, uint};
use crate::time::{self, DAY, Ts};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::Path;

/// Schema tag written in every mainline manifest.
pub const SCHEMA: &str = "continuum-mainline/v1";
/// The landings record file, oldest first.
pub const LANDINGS: &str = "landings.jsonl";
/// The mainline runs record file, by run id.
pub const RUNS: &str = "main_runs.jsonl";

/// One first-parent commit of the branch: an integrated revision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Landing {
    pub sha: String,
    /// The mainline revision it landed on; `None` for a root commit.
    pub parent: Option<String>,
    /// Committer date.
    pub landed_at: Ts,
    /// The PR its title names, when it is a GitHub merge or squash commit.
    pub pr: Option<u64>,
    /// Other commits it brought to the mainline, sorted.
    pub contains: Vec<String>,
    /// Reverts named by it or by a commit it contains.
    pub reverts: Vec<Revert>,
}

/// The latest attempt of a `push` run on the branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MainRun {
    pub id: u64,
    pub workflow_id: u64,
    /// The landing it ran on.
    pub head_sha: String,
    pub attempt: u32,
    pub created_at: Option<Ts>,
    pub updated_at: Option<Ts>,
    /// `None` while it had not finished at the capture.
    pub conclusion: Option<String>,
    /// For a `failure` run only: whether any job step failed. A job that never
    /// started (no runner, billing) concludes `failure` with no failed step.
    pub step_failed: Option<bool>,
}

/// Where the records came from and what selected them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub dataset: String,
    pub repo: String,
    pub branch: String,
    /// The branch head when the capture began.
    pub tip: String,
    /// Landings committed at or after this instant, up to `tip`.
    pub window_start: Ts,
    /// The end of observation: nothing later was seen.
    pub captured_at: Ts,
    /// How long after landing a revision must have been watched before no
    /// revert reads as none.
    pub follow_up_days: u32,
    /// `push` runs on the branch whose head is no captured landing.
    pub unlinked_runs: u64,
    pub pages: Vec<Page>,
    /// SHA-256 of each record file, filled by [`Dataset::write`].
    pub files: BTreeMap<String, String>,
}

impl Manifest {
    /// Whether `landing` was watched for the whole follow-up window.
    pub fn followed_up(&self, landing: &Landing) -> bool {
        landing.landed_at + Ts::from(self.follow_up_days) * DAY <= self.captured_at
    }
}

/// A manifest with its landings (oldest first) and runs (by id).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dataset {
    pub manifest: Manifest,
    pub landings: Vec<Landing>,
    pub runs: Vec<MainRun>,
}

impl Dataset {
    /// Sorts the runs and checks that the landings are one first-parent chain
    /// inside the window that ends at the tip, and that every run is on one.
    pub fn new(
        manifest: Manifest,
        landings: Vec<Landing>,
        mut runs: Vec<MainRun>,
    ) -> Result<Self, Error> {
        let refuse = |why: String| Err(Error::Inconsistent(why));
        runs.sort_by_key(|r| r.id);
        if runs.windows(2).any(|w| w[0].id == w[1].id) {
            return refuse("duplicate run".into());
        }
        if landings
            .windows(2)
            .any(|w| w[1].parent.as_deref() != Some(w[0].sha.as_str()))
        {
            return refuse("landings are not a first-parent chain".into());
        }
        if landings.last().is_some_and(|l| l.sha != manifest.tip) {
            return refuse("the last landing is not the tip".into());
        }
        if let Some(l) = landings
            .iter()
            .find(|l| l.landed_at < manifest.window_start)
        {
            return refuse(format!("landing {} is before the window", l.sha));
        }
        if let Some(r) = runs
            .iter()
            .find(|r| !landings.iter().any(|l| l.sha == r.head_sha))
        {
            return refuse(format!("run {} is on no landing", r.id));
        }
        Ok(Dataset {
            manifest,
            landings,
            runs,
        })
    }

    /// Writes the record files and a manifest pinning their digests.
    pub fn write(&mut self, dir: &Path) -> Result<(), Error> {
        create_dir(dir)?;
        let landings = lines(self.landings.iter().map(Landing::to_json));
        let runs = lines(self.runs.iter().map(MainRun::to_json));
        self.manifest.files = BTreeMap::from([
            (LANDINGS.to_owned(), sha256(landings.as_bytes())),
            (RUNS.to_owned(), sha256(runs.as_bytes())),
        ]);
        let path = dir.join(MANIFEST);
        let manifest = pretty(&self.manifest.to_json(), &path)?;
        write(&dir.join(LANDINGS), &landings)?;
        write(&dir.join(RUNS), &runs)?;
        write(&path, &format!("{manifest}\n"))
    }

    /// Reads a dataset directory, refusing any record file the manifest does not pin.
    pub fn load(dir: &Path) -> Result<Self, Error> {
        let path = dir.join(MANIFEST);
        let manifest = Manifest::from_json(&parse(&read(&path)?, &path)?)
            .map_err(|source| Error::Decode { path, source })?;
        let landings = records(dir, LANDINGS, &manifest.files, Landing::from_json)?;
        let runs = records(dir, RUNS, &manifest.files, MainRun::from_json)?;
        Dataset::new(manifest, landings, runs)
    }
}

impl Manifest {
    fn to_json(&self) -> Value {
        json!({
            "schema": SCHEMA,
            "dataset": self.dataset,
            "source": "github-rest",
            "repo": self.repo,
            "branch": self.branch,
            "tip": self.tip,
            "window_start": time::format(self.window_start),
            "captured_at": time::format(self.captured_at),
            "follow_up_days": self.follow_up_days,
            "unlinked_runs": self.unlinked_runs,
            "pages": pages_json(&self.pages),
            "files": self.files,
        })
    }

    fn from_json(v: &Value) -> Result<Manifest, DecodeError> {
        let o = object(v)?;
        if string(o, "schema")? != SCHEMA {
            return Err(DecodeError(format!("schema is not {SCHEMA}")));
        }
        Ok(Manifest {
            dataset: string(o, "dataset")?,
            repo: string(o, "repo")?,
            branch: string(o, "branch")?,
            tip: string(o, "tip")?,
            window_start: req_time(o, "window_start")?,
            captured_at: req_time(o, "captured_at")?,
            follow_up_days: small(o, "follow_up_days")?,
            unlinked_runs: uint(o, "unlinked_runs")?,
            pages: pages_from(o)?,
            files: files_from(o)?,
        })
    }
}

impl Landing {
    fn to_json(&self) -> Value {
        json!({
            "sha": self.sha,
            "parent": self.parent,
            "landed_at": time::format(self.landed_at),
            "pr": self.pr,
            "contains": self.contains,
            "reverts": self.reverts.iter().map(Revert::to_json).collect::<Vec<_>>(),
        })
    }

    fn from_json(v: &Value) -> Result<Landing, DecodeError> {
        let o = object(v)?;
        let pr = match o.get("pr") {
            None | Some(Value::Null) => None,
            Some(_) => Some(uint(o, "pr")?),
        };
        let contains = array(o, "contains")?
            .iter()
            .map(|c| c.as_str().map(str::to_owned).ok_or_else(|| bad("contains")))
            .collect::<Result<_, _>>()?;
        Ok(Landing {
            sha: string(o, "sha")?,
            parent: opt_string(o, "parent")?,
            landed_at: req_time(o, "landed_at")?,
            pr,
            contains,
            reverts: array(o, "reverts")?
                .iter()
                .map(Revert::from_json)
                .collect::<Result<_, _>>()?,
        })
    }
}

impl MainRun {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "workflow_id": self.workflow_id,
            "head_sha": self.head_sha,
            "attempt": self.attempt,
            "created_at": self.created_at.map(time::format),
            "updated_at": self.updated_at.map(time::format),
            "conclusion": self.conclusion,
            "step_failed": self.step_failed,
        })
    }

    fn from_json(v: &Value) -> Result<MainRun, DecodeError> {
        let o = object(v)?;
        let step_failed = match o.get("step_failed") {
            None | Some(Value::Null) => None,
            Some(v) => Some(v.as_bool().ok_or_else(|| bad("step_failed"))?),
        };
        Ok(MainRun {
            id: uint(o, "id")?,
            workflow_id: uint(o, "workflow_id")?,
            head_sha: string(o, "head_sha")?,
            attempt: small(o, "attempt")?,
            created_at: opt_time(o, "created_at")?,
            updated_at: opt_time(o, "updated_at")?,
            conclusion: opt_string(o, "conclusion")?,
            step_failed,
        })
    }
}

fn bad(field: &str) -> DecodeError {
    DecodeError(format!("bad or missing field `{field}`"))
}

fn req_time(o: &Map<String, Value>, key: &str) -> Result<Ts, DecodeError> {
    opt_time(o, key)?.ok_or_else(|| bad(key))
}

pub(super) fn small(o: &Map<String, Value>, key: &str) -> Result<u32, DecodeError> {
    u32::try_from(uint(o, key)?).map_err(|_| bad(key))
}
