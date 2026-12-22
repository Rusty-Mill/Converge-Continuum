//! A pinned dataset: manifest plus projected records, stored as a directory.
//!
//! `manifest.json` pins the source (repository, window, cutoff, every query
//! path with the SHA-256 and item count of its raw response) and the SHA-256
//! of each record file. [`Dataset::load`] refuses records whose bytes differ.

use crate::model::{DecodeError, Pr, Run, array, object, string, uint};
use crate::time::{self, Ts};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Schema tag written in every manifest.
pub const SCHEMA: &str = "continuum-history/v1";
const PRS: &str = "prs.jsonl";
const RUNS: &str = "runs.jsonl";
pub(crate) const MANIFEST: &str = "manifest.json";

/// One fetched page: the exact GET path, its raw bytes' SHA-256 and item count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    pub path: String,
    pub sha256: String,
    pub items: u64,
}

/// Where the records came from and what selected them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub dataset: String,
    pub repo: String,
    pub base: String,
    /// Cohort: PRs merged into `base` at or after `window_start` and before `cutoff`.
    pub window_start: Ts,
    pub cutoff: Ts,
    /// Earliest run creation time captured.
    pub run_window_start: Ts,
    pub captured_at: Ts,
    /// Independent cohort-size check: the search query and its `total_count`.
    pub search_query: String,
    pub search_total: u64,
    /// Runs seen but not linked, by reason.
    pub unlinked_runs: BTreeMap<String, u64>,
    pub pages: Vec<Page>,
    /// SHA-256 of each record file, filled by [`Dataset::write`].
    pub files: BTreeMap<String, String>,
}

/// A manifest and its records, sorted by PR number and run id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dataset {
    pub manifest: Manifest,
    pub prs: Vec<Pr>,
    pub runs: Vec<Run>,
}

/// Why a dataset could not be read or written.
#[derive(Debug)]
pub enum Error {
    Io {
        path: PathBuf,
        source: io::Error,
    },
    Json {
        path: PathBuf,
        source: serde_json::Error,
    },
    Decode {
        path: PathBuf,
        source: DecodeError,
    },
    /// A record file's bytes differ from the manifest's digest.
    Digest {
        file: String,
        expected: String,
        actual: String,
    },
    /// The cohort contradicts the manifest (duplicate, out of window, or wrong count).
    Inconsistent(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Error::Json { path, source } => write!(f, "{}: {source}", path.display()),
            Error::Decode { path, source } => write!(f, "{}: {}", path.display(), source.0),
            Error::Digest {
                file,
                expected,
                actual,
            } => {
                write!(f, "{file}: sha256 {actual}, manifest pins {expected}")
            }
            Error::Inconsistent(why) => write!(f, "inconsistent dataset: {why}"),
        }
    }
}

impl std::error::Error for Error {}

/// Lower-case hex SHA-256.
pub fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl Dataset {
    /// Sorts records and checks the cohort against the manifest.
    pub fn new(manifest: Manifest, mut prs: Vec<Pr>, mut runs: Vec<Run>) -> Result<Self, Error> {
        prs.sort_by_key(|p| p.number);
        runs.sort_by_key(|r| r.id);
        let m = &manifest;
        if prs.windows(2).any(|w| w[0].number == w[1].number) {
            return Err(Error::Inconsistent("duplicate PR".into()));
        }
        if runs.windows(2).any(|w| w[0].id == w[1].id) {
            return Err(Error::Inconsistent("duplicate run".into()));
        }
        let in_window = |p: &Pr| {
            p.merged_at
                .is_some_and(|t| t >= m.window_start && t < m.cutoff)
        };
        if let Some(p) = prs.iter().find(|p| !in_window(p) || p.base != m.base) {
            return Err(Error::Inconsistent(format!(
                "PR #{} outside the cohort",
                p.number
            )));
        }
        if prs.len() as u64 != m.search_total {
            let why = format!("{} PRs, search counted {}", prs.len(), m.search_total);
            return Err(Error::Inconsistent(why));
        }
        if let Some(r) = runs
            .iter()
            .find(|r| prs.binary_search_by_key(&r.pr, |p| p.number).is_err())
        {
            return Err(Error::Inconsistent(format!(
                "run {} links no cohort PR",
                r.id
            )));
        }
        Ok(Dataset {
            manifest,
            prs,
            runs,
        })
    }

    /// Writes the record files and a manifest pinning their digests.
    pub fn write(&mut self, dir: &Path) -> Result<(), Error> {
        create_dir(dir)?;
        let prs = lines(self.prs.iter().map(Pr::to_json));
        let runs = lines(self.runs.iter().map(Run::to_json));
        self.manifest.files = BTreeMap::from([
            (PRS.to_owned(), sha256(prs.as_bytes())),
            (RUNS.to_owned(), sha256(runs.as_bytes())),
        ]);
        let mut manifest = pretty(&self.manifest.to_json(), &dir.join(MANIFEST))?;
        manifest.push('\n');
        write(&dir.join(PRS), &prs)?;
        write(&dir.join(RUNS), &runs)?;
        write(&dir.join(MANIFEST), &manifest)
    }

    /// Reads a dataset directory, refusing any record file the manifest does not pin.
    pub fn load(dir: &Path) -> Result<Self, Error> {
        let manifest = Manifest::load(dir)?;
        let prs = records(dir, PRS, &manifest.files, Pr::from_json)?;
        let runs = records(dir, RUNS, &manifest.files, Run::from_json)?;
        Dataset::new(manifest, prs, runs)
    }
}

/// Reads one record file, refusing bytes `files` does not pin.
pub(crate) fn records<T>(
    dir: &Path,
    name: &str,
    files: &BTreeMap<String, String>,
    decode: fn(&Value) -> Result<T, DecodeError>,
) -> Result<Vec<T>, Error> {
    let path = dir.join(name);
    let bytes = read(&path)?;
    let expected = files.get(name).cloned().unwrap_or_default();
    let actual = sha256(&bytes);
    if actual != expected {
        return Err(Error::Digest {
            file: name.to_owned(),
            expected,
            actual,
        });
    }
    let text = String::from_utf8_lossy(&bytes);
    text.lines()
        .map(|line| {
            let v = parse(line.as_bytes(), &path)?;
            decode(&v).map_err(|source| Error::Decode {
                path: path.clone(),
                source,
            })
        })
        .collect()
}

impl Manifest {
    /// Reads only `manifest.json` from a dataset directory.
    pub fn load(dir: &Path) -> Result<Manifest, Error> {
        let path = dir.join(MANIFEST);
        Manifest::from_json(&parse(&read(&path)?, &path)?)
            .map_err(|source| Error::Decode { path, source })
    }

    fn to_json(&self) -> Value {
        json!({
            "schema": SCHEMA,
            "dataset": self.dataset,
            "source": "github-rest",
            "repo": self.repo,
            "base": self.base,
            "window_start": time::format(self.window_start),
            "cutoff": time::format(self.cutoff),
            "run_window_start": time::format(self.run_window_start),
            "captured_at": time::format(self.captured_at),
            "search_query": self.search_query,
            "search_total": self.search_total,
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
        let ts = |key: &str| -> Result<Ts, DecodeError> {
            time::parse(&string(o, key)?).ok_or_else(|| DecodeError(format!("bad `{key}`")))
        };
        let map = |key: &str| -> Result<&serde_json::Map<String, Value>, DecodeError> {
            o.get(key)
                .ok_or_else(|| DecodeError(format!("missing `{key}`")))
                .and_then(object)
        };
        let unlinked_runs = map("unlinked_runs")?
            .iter()
            .map(|(k, v)| Ok((k.clone(), v.as_u64().ok_or_else(|| DecodeError(k.clone()))?)))
            .collect::<Result<_, DecodeError>>()?;
        Ok(Manifest {
            dataset: string(o, "dataset")?,
            repo: string(o, "repo")?,
            base: string(o, "base")?,
            window_start: ts("window_start")?,
            cutoff: ts("cutoff")?,
            run_window_start: ts("run_window_start")?,
            captured_at: ts("captured_at")?,
            search_query: string(o, "search_query")?,
            search_total: uint(o, "search_total")?,
            unlinked_runs,
            pages: pages_from(o)?,
            files: files_from(o)?,
        })
    }
}

pub(crate) fn pages_json(pages: &[Page]) -> Vec<Value> {
    pages
        .iter()
        .map(|p| json!({"path": p.path, "sha256": p.sha256, "items": p.items}))
        .collect()
}

pub(crate) fn pages_from(o: &Map<String, Value>) -> Result<Vec<Page>, DecodeError> {
    array(o, "pages")?
        .iter()
        .map(|p| {
            let p = object(p)?;
            Ok(Page {
                path: string(p, "path")?,
                sha256: string(p, "sha256")?,
                items: uint(p, "items")?,
            })
        })
        .collect()
}

pub(crate) fn files_from(o: &Map<String, Value>) -> Result<BTreeMap<String, String>, DecodeError> {
    let files = o
        .get("files")
        .ok_or_else(|| DecodeError("missing `files`".into()))?;
    object(files)?
        .keys()
        .map(|k| Ok((k.clone(), string(object(files)?, k)?)))
        .collect()
}

pub(crate) fn lines(values: impl Iterator<Item = Value>) -> String {
    values.map(|v| format!("{v}\n")).collect()
}

pub(crate) fn pretty(v: &Value, path: &Path) -> Result<String, Error> {
    serde_json::to_string_pretty(v).map_err(|source| Error::Json {
        path: path.to_owned(),
        source,
    })
}

pub(crate) fn parse(bytes: &[u8], path: &Path) -> Result<Value, Error> {
    serde_json::from_slice(bytes).map_err(|source| Error::Json {
        path: path.to_owned(),
        source,
    })
}

pub(crate) fn read(path: &Path) -> Result<Vec<u8>, Error> {
    fs::read(path).map_err(|source| Error::Io {
        path: path.to_owned(),
        source,
    })
}

pub(crate) fn write(path: &Path, text: &str) -> Result<(), Error> {
    fs::write(path, text).map_err(|source| Error::Io {
        path: path.to_owned(),
        source,
    })
}

pub(crate) fn create_dir(dir: &Path) -> Result<(), Error> {
    fs::create_dir_all(dir).map_err(|source| Error::Io {
        path: dir.to_owned(),
        source,
    })
}
