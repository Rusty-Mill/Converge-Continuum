//! Read-only capture of a cohort through a [`Fetch`] port.
//!
//! Every request is a GET with explicit `page=N` pagination. Each raw response
//! is digested into the manifest; records are projected immediately and the
//! raw bytes are returned for the caller to keep or drop.

use crate::dataset::{self, Dataset, Manifest, Page, sha256};
use crate::github::{self, Unlinked};
use crate::model::{DecodeError, Pr, Run, Trigger};
use crate::time::{self, DAY, Ts};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;

/// Items per page requested from list endpoints.
pub const PER_PAGE: usize = 100;
/// GitHub returns at most this many results for one filtered runs query.
pub const RUNS_QUERY_CAP: u64 = 1000;

/// A read-only source of GitHub REST responses: `path` is relative to the API root.
pub trait Fetch {
    fn get(&self, path: &str) -> Result<Vec<u8>, String>;
}

/// What to capture.
#[derive(Clone, Debug)]
pub struct Request {
    pub dataset: String,
    pub repo: String,
    pub base: String,
    pub window_start: Ts,
    pub cutoff: Ts,
    /// Runs are captured from this many days before `window_start`.
    pub run_lookback_days: i64,
    pub captured_at: Ts,
}

/// The dataset and the raw responses it was projected from, in fetch order.
pub struct Capture {
    pub dataset: Dataset,
    pub raw: Vec<(String, Vec<u8>)>,
}

/// Why a capture failed. A capture never returns partial data.
#[derive(Debug)]
pub enum Error {
    Fetch {
        path: String,
        message: String,
    },
    Json {
        path: String,
        source: serde_json::Error,
    },
    Decode {
        path: String,
        source: DecodeError,
    },
    /// A runs query matched more results than the API will list.
    Truncated {
        path: String,
        total: u64,
    },
    /// Paging ended before the reported total was listed.
    Short {
        path: String,
        total: u64,
        listed: u64,
    },
    Dataset(dataset::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Fetch { path, message } => write!(f, "GET {path}: {message}"),
            Error::Json { path, source } => write!(f, "GET {path}: {source}"),
            Error::Decode { path, source } => write!(f, "GET {path}: {}", source.0),
            Error::Truncated { path, total } => {
                write!(
                    f,
                    "GET {path}: {total} results exceed the {RUNS_QUERY_CAP}-result cap"
                )
            }
            Error::Short {
                path,
                total,
                listed,
            } => {
                write!(f, "GET {path}: listed {listed} of {total} results")
            }
            Error::Dataset(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {}

/// Fetches pages in order, digesting each raw response.
pub(crate) struct Session<'a> {
    fetch: &'a dyn Fetch,
    pub(crate) pages: Vec<Page>,
    pub(crate) raw: Vec<(String, Vec<u8>)>,
}

impl<'a> Session<'a> {
    pub(crate) fn new(fetch: &'a dyn Fetch) -> Self {
        Session {
            fetch,
            pages: Vec::new(),
            raw: Vec::new(),
        }
    }

    pub(crate) fn get(&mut self, path: String) -> Result<Value, Error> {
        let bytes = self.fetch.get(&path).map_err(|message| Error::Fetch {
            path: path.clone(),
            message,
        })?;
        let value: Value = serde_json::from_slice(&bytes).map_err(|source| Error::Json {
            path: path.clone(),
            source,
        })?;
        let items = match &value {
            Value::Array(a) => a.len(),
            Value::Object(o) => o.values().find_map(Value::as_array).map_or(1, Vec::len),
            _ => 1,
        };
        self.pages.push(Page {
            path: path.clone(),
            sha256: sha256(&bytes),
            items: items as u64,
        });
        self.raw.push((path, bytes));
        Ok(value)
    }
}

/// Captures the cohort of `req`.
pub fn capture(fetch: &dyn Fetch, req: &Request) -> Result<Capture, Error> {
    let mut s = Session::new(fetch);
    let pulls = merged_pulls(&mut s, req)?;
    let (search_query, search_total) = search_count(&mut s, req)?;
    let mut prs = Vec::with_capacity(pulls.len());
    for (number, pull) in &pulls {
        let path = format!("repos/{}/issues/{number}/timeline", req.repo);
        let timeline = list(&mut s, &path)?;
        prs.push(github::pr(pull, &timeline).map_err(|source| Error::Decode { path, source })?);
    }
    let run_window_start = req.window_start - req.run_lookback_days * DAY;
    let raw_runs = runs(&mut s, req, run_window_start)?;
    let (runs, unlinked) = link_runs(&prs, &raw_runs)?;
    let manifest = Manifest {
        dataset: req.dataset.clone(),
        repo: req.repo.clone(),
        base: req.base.clone(),
        window_start: req.window_start,
        cutoff: req.cutoff,
        run_window_start,
        captured_at: req.captured_at,
        search_query,
        search_total,
        unlinked_runs: unlinked,
        pages: s.pages,
        files: BTreeMap::new(),
    };
    let dataset = Dataset::new(manifest, prs, runs).map_err(Error::Dataset)?;
    Ok(Capture {
        dataset,
        raw: s.raw,
    })
}

/// Closed PRs into `base`, newest update first, until updates predate the window
/// (a merge in the window implies an update at or after it). Duplicates from
/// pages shifting mid-capture keep the newer copy. Returns merged-in-window PRs by number.
fn merged_pulls(s: &mut Session, req: &Request) -> Result<BTreeMap<u64, Value>, Error> {
    let mut seen: BTreeMap<u64, (Ts, Value)> = BTreeMap::new();
    for page in 1.. {
        let path = format!(
            "repos/{}/pulls?state=closed&base={}&sort=updated&direction=desc&per_page={PER_PAGE}&page={page}",
            req.repo, req.base
        );
        let items = array(s.get(path.clone())?, &path)?;
        let mut older = false;
        for item in &items {
            let number = field_u64(item, "number", &path)?;
            let updated = field_time(item, "updated_at", &path)?
                .ok_or_else(|| decode(&path, "updated_at"))?;
            older |= updated < req.window_start;
            match seen.get(&number) {
                Some((t, _)) if *t >= updated => {}
                _ => {
                    seen.insert(number, (updated, item.clone()));
                }
            }
        }
        if items.len() < PER_PAGE || older {
            break;
        }
    }
    let mut out = BTreeMap::new();
    for (number, (_, item)) in seen {
        let merged = field_time(&item, "merged_at", "pulls")?;
        if merged.is_some_and(|t| t >= req.window_start && t < req.cutoff) {
            out.insert(number, item);
        }
    }
    Ok(out)
}

/// The search API's independent count of the same cohort.
fn search_count(s: &mut Session, req: &Request) -> Result<(String, u64), Error> {
    let query = format!(
        "repo:{}+is:pr+is:merged+base:{}+merged:{}..{}",
        req.repo,
        req.base,
        time::format(req.window_start),
        time::format(req.cutoff - 1)
    );
    let path = format!("search/issues?q={query}&per_page=1");
    let total = field_u64(&s.get(path.clone())?, "total_count", &path)?;
    Ok((query, total))
}

/// Every page of a list endpoint, until a short page. `path` may carry a query.
pub(crate) fn list(s: &mut Session, path: &str) -> Result<Vec<Value>, Error> {
    let sep = if path.contains('?') { '&' } else { '?' };
    let mut all = Vec::new();
    for page in 1.. {
        let paged = format!("{path}{sep}per_page={PER_PAGE}&page={page}");
        let items = array(s.get(paged.clone())?, &paged)?;
        let short = items.len() < PER_PAGE;
        all.extend(items);
        if short {
            break;
        }
    }
    Ok(all)
}

/// `pull_request` and `merge_group` runs created from `from` to the cutoff,
/// one query per trigger and UTC day to stay under the result cap, deduplicated by id.
fn runs(s: &mut Session, req: &Request, from: Ts) -> Result<BTreeMap<u64, Value>, Error> {
    let mut out = BTreeMap::new();
    let mut day = from;
    while day < req.cutoff {
        let end = (day + DAY).min(req.cutoff) - 1;
        for trigger in [Trigger::PullRequest, Trigger::MergeGroup] {
            let query = format!(
                "repos/{}/actions/runs?event={}&created={}..{}",
                req.repo,
                trigger.name(),
                time::format(day),
                time::format(end)
            );
            day_runs(s, &query, &mut out)?;
        }
        day += DAY;
    }
    Ok(out)
}

/// Every page of one runs query, added to `out` by id.
pub(crate) fn day_runs(
    s: &mut Session,
    query: &str,
    out: &mut BTreeMap<u64, Value>,
) -> Result<(), Error> {
    let mut listed = 0;
    for page in 1.. {
        let path = format!("{query}&per_page={PER_PAGE}&page={page}");
        let body = s.get(path.clone())?;
        let total = field_u64(&body, "total_count", &path)?;
        if total >= RUNS_QUERY_CAP {
            return Err(Error::Truncated { path, total });
        }
        let items = body
            .get("workflow_runs")
            .and_then(Value::as_array)
            .ok_or_else(|| decode(&path, "workflow_runs"))?;
        for run in items {
            out.insert(field_u64(run, "id", &path)?, run.clone());
        }
        listed += items.len() as u64;
        if items.len() < PER_PAGE {
            if listed < total {
                return Err(Error::Short {
                    path,
                    total,
                    listed,
                });
            }
            return Ok(());
        }
    }
    Ok(())
}

fn link_runs(
    prs: &[Pr],
    raw: &BTreeMap<u64, Value>,
) -> Result<(Vec<Run>, BTreeMap<String, u64>), Error> {
    let mut cohort: Vec<u64> = prs.iter().map(|p| p.number).collect();
    cohort.sort_unstable();
    let mut by_sha: BTreeMap<&str, Vec<u64>> = BTreeMap::new();
    for p in prs {
        for sha in p.commits.iter().chain(std::iter::once(&p.head_sha)) {
            by_sha.entry(sha.as_str()).or_default().push(p.number);
        }
    }
    let mut runs = Vec::new();
    let mut unlinked = BTreeMap::new();
    for (id, value) in raw {
        let path = format!("actions/runs/{id}");
        let links = github::run_links(value).map_err(|source| Error::Decode {
            path: path.clone(),
            source,
        })?;
        let Some(links) = links else { continue };
        match github::link(&links, &by_sha, &cohort) {
            Ok(attributed) => runs.push(
                github::run(value, links.trigger, attributed)
                    .map_err(|source| Error::Decode { path, source })?,
            ),
            Err(why) => {
                let key = match why {
                    Unlinked::OutsideCohort => "outside_cohort",
                    Unlinked::Ambiguous => "ambiguous",
                };
                *unlinked.entry(key.to_owned()).or_insert(0) += 1;
            }
        }
    }
    Ok((runs, unlinked))
}

fn array(v: Value, path: &str) -> Result<Vec<Value>, Error> {
    match v {
        Value::Array(items) => Ok(items),
        _ => Err(decode(path, "expected an array")),
    }
}

fn field_u64(v: &Value, key: &str, path: &str) -> Result<u64, Error> {
    v.get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| decode(path, key))
}

fn field_time(v: &Value, key: &str, path: &str) -> Result<Option<Ts>, Error> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(t)) => time::parse(t).map(Some).ok_or_else(|| decode(path, key)),
        Some(_) => Err(decode(path, key)),
    }
}

pub(crate) fn decode(path: &str, what: &str) -> Error {
    Error::Decode {
        path: path.to_owned(),
        source: DecodeError(format!("bad or missing `{what}`")),
    }
}
