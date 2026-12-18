//! The pinned fixture: a real mainline as compact JSON lines.
//!
//! | File | Content |
//! | --- | --- |
//! | `manifest.json` | dataset, repository key, history pin, analyzer, file digests |
//! | `packages.jsonl` | each distinct compacted member package once, by digest |
//! | `revisions.jsonl` | the mainline, oldest first: revision, merged PRs, member packages added/removed since the previous metadata (or why it is absent), the change's canonical bytes |
//! | `answers.jsonl` | one line of query answers per change ([`crate::run`]) |
//! | `report.txt` | the rendered report ([`crate::report`]) |
//!
//! Loading refuses any file whose SHA-256 differs from the manifest, and any
//! change whose base is not the previous revision.
use crate::compact::reassemble;
use crate::{Error, sha256};
use continuum_deps::{Analyzer, Metadata, Snapshot, parse_metadata};
use continuum_kernel::{GitObjectId, PublishedChange};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub const SCHEMA: u64 = 1;
pub const INPUTS: [&str; 2] = ["packages.jsonl", "revisions.jsonl"];
pub const OUTPUTS: [&str; 2] = ["answers.jsonl", "report.txt"];

/// Fixture-wide facts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub dataset: String,
    /// The graph repository key, also every change's base repository.
    pub repository: String,
    /// SHA-256 of the `continuum-history` dataset's `manifest.json` the cohort came from.
    pub history_sha256: String,
    pub analyzer: Analyzer,
    /// File name to SHA-256, for every input and output file.
    pub files: BTreeMap<String, String>,
}

/// Cargo metadata at one revision, as stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stored {
    /// Member package digests added and removed since the previous revision
    /// with metadata (all added at the first one). Both sorted.
    Packages {
        added: Vec<String>,
        removed: Vec<String>,
    },
    /// No usable metadata; `analyzer` says whether Cargo ran.
    Absent { reason: String, analyzer: bool },
}

/// One mainline revision as stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Revision {
    pub revision: String,
    /// The cohort PRs this commit merged (a queued merge can carry several).
    pub prs: Vec<u64>,
    pub metadata: Stored,
    /// Hex canonical bytes of the first-parent change; `None` only for the start.
    pub change: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fixture {
    pub manifest: Manifest,
    pub packages: BTreeMap<String, Value>,
    pub revisions: Vec<Revision>,
    /// Output files by name, as bytes.
    pub outputs: BTreeMap<String, String>,
}

/// One decoded mainline step.
#[derive(Clone, Debug)]
pub struct Step {
    pub revision: GitObjectId,
    pub prs: Vec<u64>,
    pub snapshot: Snapshot,
    pub change: Option<PublishedChange>,
}

/// The decoded mainline, ready for [`crate::run::run`].
#[derive(Clone, Debug)]
pub struct Sample {
    pub repository: String,
    pub steps: Vec<Step>,
}

impl Fixture {
    /// Load `dir`, checking every pinned digest.
    pub fn load(dir: &Path) -> Result<Self, Error> {
        let manifest = manifest_from(&json_value(&read(dir, "manifest.json")?)?)?;
        let mut files = BTreeMap::new();
        for name in INPUTS.iter().chain(&OUTPUTS) {
            let text = read(dir, name)?;
            let pinned = manifest
                .files
                .get(*name)
                .ok_or_else(|| bad(&format!("{name} is not pinned")))?;
            if &sha256(text.as_bytes()) != pinned {
                return Err(bad(&format!("{name} does not match its pinned sha256")));
            }
            files.insert((*name).to_owned(), text);
        }
        let mut packages = BTreeMap::new();
        for line in lines(&files["packages.jsonl"]) {
            let value = json_value(line)?;
            let digest = text(&value, "digest")?.to_owned();
            let package = value.get("package").ok_or_else(|| bad("package"))?.clone();
            if sha256(package.to_string().as_bytes()) != digest {
                return Err(bad(&format!("package {digest} does not match its digest")));
            }
            packages.insert(digest, package);
        }
        let revisions = lines(&files["revisions.jsonl"])
            .map(|line| revision_from(&json_value(line)?))
            .collect::<Result<Vec<_>, _>>()?;
        let outputs = OUTPUTS
            .iter()
            .map(|name| ((*name).to_owned(), files[*name].clone()))
            .collect();
        Ok(Self {
            manifest,
            packages,
            revisions,
            outputs,
        })
    }

    /// Write every file, pinning inputs and `outputs` in the manifest.
    pub fn write(&mut self, dir: &Path) -> Result<(), Error> {
        std::fs::create_dir_all(dir)?;
        let mut files = BTreeMap::new();
        let packages: String = self
            .packages
            .iter()
            .map(|(digest, package)| format!("{}\n", json!({"digest": digest, "package": package})))
            .collect();
        let revisions: String = self
            .revisions
            .iter()
            .map(|revision| format!("{}\n", revision_json(revision)))
            .collect();
        files.insert("packages.jsonl".to_owned(), packages);
        files.insert("revisions.jsonl".to_owned(), revisions);
        files.extend(self.outputs.clone());
        self.manifest.files = files
            .iter()
            .map(|(name, text)| (name.clone(), sha256(text.as_bytes())))
            .collect();
        for (name, text) in &files {
            std::fs::write(dir.join(name), text)?;
        }
        let manifest = serde_json::to_string_pretty(&manifest_json(&self.manifest))
            .map_err(|e| bad(&e.to_string()))?;
        std::fs::write(dir.join("manifest.json"), format!("{manifest}\n"))?;
        Ok(())
    }

    /// Decode every revision: metadata through `parse_metadata`, changes
    /// through their canonical bytes. Each change must be based on the
    /// previous revision, in the manifest's repository.
    pub fn sample(&self) -> Result<Sample, Error> {
        let mut steps: Vec<Step> = Vec::with_capacity(self.revisions.len());
        let mut members: BTreeSet<&str> = BTreeSet::new();
        let mut parsed: Option<Metadata> = None;
        for stored in &self.revisions {
            let revision = object_id(&stored.revision)?;
            let metadata = match &stored.metadata {
                Stored::Absent { reason, analyzer } => Metadata::Absent {
                    reason: reason.clone(),
                    analyzer: analyzer.then(|| self.manifest.analyzer.clone()),
                },
                Stored::Packages { added, removed } => {
                    match (&parsed, added.is_empty() && removed.is_empty()) {
                        (Some(metadata), true) => metadata.clone(),
                        _ => {
                            apply_delta(&mut members, added, removed)?;
                            let observed = self.observed(&members)?;
                            parsed = Some(observed.clone());
                            observed
                        }
                    }
                }
            };
            let change = stored.change.as_deref().map(decode_change).transpose()?;
            match (&change, steps.last()) {
                (None, None) => {}
                (Some(change), Some(previous)) => {
                    let base = change.manifest().base();
                    if base.revision != previous.revision
                        || base.repository != self.manifest.repository
                    {
                        return Err(bad(&format!(
                            "change at {} is not based on the previous revision",
                            stored.revision
                        )));
                    }
                }
                _ => return Err(bad("only the first revision has no change")),
            }
            steps.push(Step {
                snapshot: Snapshot {
                    revision: revision.clone(),
                    metadata,
                },
                revision,
                prs: stored.prs.clone(),
                change,
            });
        }
        Ok(Sample {
            repository: self.manifest.repository.clone(),
            steps,
        })
    }

    fn observed(&self, members: &BTreeSet<&str>) -> Result<Metadata, Error> {
        let packages = members
            .iter()
            .map(|digest| {
                self.packages
                    .get(*digest)
                    .ok_or_else(|| bad(&format!("unknown package {digest}")))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let workspace = parse_metadata(&reassemble(&packages)).map_err(|e| bad(&e.to_string()))?;
        Ok(Metadata::Observed {
            analyzer: self.manifest.analyzer.clone(),
            workspace,
        })
    }
}

/// Apply one revision's package delta; a delta that does not fit is refused.
fn apply_delta<'a>(
    members: &mut BTreeSet<&'a str>,
    added: &'a [String],
    removed: &'a [String],
) -> Result<(), Error> {
    for digest in removed {
        if !members.remove(digest.as_str()) {
            return Err(bad(&format!("removed package {digest} was not a member")));
        }
    }
    for digest in added {
        if !members.insert(digest.as_str()) {
            return Err(bad(&format!("added package {digest} was already a member")));
        }
    }
    Ok(())
}

/// The delta from `before` to `after`, both sorted.
pub fn delta(before: &BTreeSet<String>, after: &BTreeSet<String>) -> Stored {
    Stored::Packages {
        added: after.difference(before).cloned().collect(),
        removed: before.difference(after).cloned().collect(),
    }
}

/// Hex of `bytes`.
pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn decode_change(hex: &str) -> Result<PublishedChange, Error> {
    if !hex.len().is_multiple_of(2) {
        return Err(bad("odd-length change hex"));
    }
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|i| {
            hex.get(i..i + 2)
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
                .ok_or_else(|| bad("change hex"))
        })
        .collect::<Result<Vec<u8>, _>>()?;
    PublishedChange::from_canonical(&bytes).map_err(|e| bad(&e.to_string()))
}

fn object_id(hex: &str) -> Result<GitObjectId, Error> {
    let format = if hex.len() == 64 { 2 } else { 1 };
    GitObjectId::from_hex(format, hex).map_err(|e| bad(&format!("{hex}: {e}")))
}

fn revision_from(value: &Value) -> Result<Revision, Error> {
    let metadata = value.get("metadata").ok_or_else(|| bad("metadata"))?;
    let metadata = match metadata.get("absent") {
        None => Stored::Packages {
            added: strings(metadata, "added")?,
            removed: strings(metadata, "removed")?,
        },
        Some(_) => Stored::Absent {
            reason: text(metadata, "absent")?.to_owned(),
            analyzer: metadata
                .get("analyzer")
                .and_then(Value::as_bool)
                .ok_or_else(|| bad("analyzer"))?,
        },
    };
    let prs = value
        .get("prs")
        .and_then(Value::as_array)
        .ok_or_else(|| bad("prs"))?
        .iter()
        .map(|pr| pr.as_u64().ok_or_else(|| bad("pr")))
        .collect::<Result<_, _>>()?;
    let change = match value.get("change") {
        Some(Value::Null) | None => None,
        Some(change) => Some(change.as_str().ok_or_else(|| bad("change"))?.to_owned()),
    };
    Ok(Revision {
        revision: text(value, "revision")?.to_owned(),
        prs,
        metadata,
        change,
    })
}

fn revision_json(revision: &Revision) -> Value {
    let metadata = match &revision.metadata {
        Stored::Packages { added, removed } => json!({ "added": added, "removed": removed }),
        Stored::Absent { reason, analyzer } => json!({ "absent": reason, "analyzer": analyzer }),
    };
    json!({
        "revision": revision.revision,
        "prs": revision.prs,
        "metadata": metadata,
        "change": revision.change,
    })
}

fn manifest_from(value: &Value) -> Result<Manifest, Error> {
    if value.get("schema").and_then(Value::as_u64) != Some(SCHEMA) {
        return Err(bad("unsupported schema"));
    }
    let analyzer = value.get("analyzer").ok_or_else(|| bad("analyzer"))?;
    let files = value
        .get("files")
        .and_then(Value::as_object)
        .ok_or_else(|| bad("files"))?
        .iter()
        .map(|(name, digest)| {
            Ok((
                name.clone(),
                digest.as_str().ok_or_else(|| bad("files"))?.to_owned(),
            ))
        })
        .collect::<Result<_, Error>>()?;
    Ok(Manifest {
        dataset: text(value, "dataset")?.to_owned(),
        repository: text(value, "repository")?.to_owned(),
        history_sha256: text(value, "history_sha256")?.to_owned(),
        analyzer: Analyzer {
            tool: text(analyzer, "tool")?.to_owned(),
            version: text(analyzer, "version")?.to_owned(),
            args: strings(analyzer, "args")?,
        },
        files,
    })
}

fn manifest_json(manifest: &Manifest) -> Value {
    let files: Map<String, Value> = manifest
        .files
        .iter()
        .map(|(name, digest)| (name.clone(), Value::String(digest.clone())))
        .collect();
    json!({
        "schema": SCHEMA,
        "dataset": manifest.dataset,
        "repository": manifest.repository,
        "history_sha256": manifest.history_sha256,
        "analyzer": {
            "tool": manifest.analyzer.tool,
            "version": manifest.analyzer.version,
            "args": manifest.analyzer.args,
        },
        "files": files,
    })
}

fn read(dir: &Path, name: &str) -> Result<String, Error> {
    std::fs::read_to_string(dir.join(name)).map_err(|e| bad(&format!("{name}: {e}")))
}

fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines().filter(|line| !line.is_empty())
}

fn json_value(text: &str) -> Result<Value, Error> {
    serde_json::from_str(text).map_err(|e| bad(&e.to_string()))
}

fn strings(value: &Value, key: &str) -> Result<Vec<String>, Error> {
    value
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| bad(key))?
        .iter()
        .map(|v| v.as_str().map(str::to_owned).ok_or_else(|| bad(key)))
        .collect()
}

fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str, Error> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| bad(key))
}

fn bad(message: &str) -> Error {
    Error::Fixture(message.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn delta_round_trips_through_apply() {
        let before: BTreeSet<String> = owned(&["a", "b"]).into_iter().collect();
        let after: BTreeSet<String> = owned(&["b", "c"]).into_iter().collect();
        let Stored::Packages { added, removed } = delta(&before, &after) else {
            panic!("delta is always packages");
        };
        assert_eq!(
            (added.clone(), removed.clone()),
            (owned(&["c"]), owned(&["a"]))
        );
        let mut members: BTreeSet<&str> = before.iter().map(String::as_str).collect();
        apply_delta(&mut members, &added, &removed).expect("apply");
        assert_eq!(members, after.iter().map(String::as_str).collect());
    }

    #[test]
    fn a_delta_that_does_not_fit_is_refused() {
        let mut members: BTreeSet<&str> = BTreeSet::from(["a"]);
        let (a, z) = (owned(&["a"]), owned(&["z"]));
        assert!(
            apply_delta(&mut members, &a, &[]).is_err(),
            "re-adding a member"
        );
        assert!(
            apply_delta(&mut members, &[], &z).is_err(),
            "removing a non-member"
        );
    }

    #[test]
    fn change_hex_must_decode() {
        assert!(decode_change("abc").is_err());
        assert!(decode_change("zz").is_err());
        assert!(decode_change("00").is_err());
    }
}
