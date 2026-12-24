//! Pull requests to shadow, read through `continuum-history`'s GET-only port.

use crate::{Error, Step};
use continuum_history::capture::Fetch;
use continuum_history::github;
use continuum_history::model::Kind;
use continuum_history::time::{self, Ts};
use serde_json::Value;

/// The check GitHub's branch rules require.
pub const REQUIRED_CHECK: &str = "required-gate";
const PER_PAGE: usize = 100;
/// Pages read before a list is refused as unbounded.
const MAX_PAGES: usize = 20;

/// What GitHub says about one pull request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Subject {
    pub pr: u64,
    pub head: String,
    /// The final entry into the merge queue: it tested exactly `head`.
    pub queued_at: Option<Ts>,
    pub merged_at: Option<Ts>,
    /// The base branch tip when the pull request was queued; `None` for a live
    /// one, which is shadowed against the tip as it is now.
    pub base: Option<String>,
    /// Conclusion of the required check on `head`, if it finished.
    pub gate: Option<String>,
}

/// Every open, non-draft pull request into `branch`, oldest first.
pub fn open(fetch: &dyn Fetch, repo: &str, branch: &str) -> Result<Vec<Subject>, Error> {
    let mut out = Vec::new();
    for page in 1..=MAX_PAGES {
        let path = format!(
            "repos/{repo}/pulls?state=open&base={branch}&sort=created&direction=asc&per_page={PER_PAGE}&page={page}"
        );
        let pulls = list(fetch, &path)?;
        for pull in &pulls {
            if pull.get("draft").and_then(Value::as_bool) != Some(false) {
                continue;
            }
            let head = text(pull, "/head/sha")?;
            out.push(Subject {
                pr: number(pull)?,
                gate: gate(fetch, repo, &head)?,
                head,
                queued_at: None,
                merged_at: None,
                base: None,
            });
        }
        if pulls.len() < PER_PAGE {
            return Ok(out);
        }
    }
    Err("too many open pull requests").step("list open pull requests")
}

/// The `count` most recently merged pull requests that went through the merge
/// queue, oldest first, each with the base tip at its final queue entry.
///
/// One page of recently updated pull requests is read. The tip at an instant
/// is the merge commit of the last merge before it, so a pull request queued
/// before every merge on that page has no known tip and is left out.
pub fn merged(
    fetch: &dyn Fetch,
    repo: &str,
    branch: &str,
    count: usize,
) -> Result<Vec<Subject>, Error> {
    let path = format!(
        "repos/{repo}/pulls?state=closed&base={branch}&sort=updated&direction=desc&per_page={PER_PAGE}&page=1"
    );
    let pulls = list(fetch, &path)?;
    let mut landings: Vec<(Ts, String, &Value)> = pulls
        .iter()
        .filter_map(|p| {
            let at = time::parse(p.get("merged_at")?.as_str()?)?;
            Some((at, p.get("merge_commit_sha")?.as_str()?.to_owned(), p))
        })
        .collect();
    landings.sort_by_key(|l| l.0);
    let mut out = Vec::new();
    for (merged_at, _, pull) in landings.iter().rev() {
        if out.len() == count {
            break;
        }
        let pr = number(pull)?;
        let timeline = timeline(fetch, repo, pr)?;
        let record = github::pr(pull, &timeline)
            .map_err(|e| e.0)
            .step("read a pull request timeline")?;
        let queued = record
            .events
            .iter()
            .filter(|e| e.kind == Kind::Enqueued)
            .filter_map(|e| e.at)
            .filter(|at| at <= merged_at)
            .max();
        let Some(queued_at) = queued else { continue };
        let Some(base) = landings.iter().rev().find(|l| l.0 <= queued_at) else {
            continue;
        };
        out.push(Subject {
            pr,
            gate: gate(fetch, repo, &record.head_sha)?,
            head: record.head_sha,
            queued_at: Some(queued_at),
            merged_at: Some(*merged_at),
            base: Some(base.1.clone()),
        });
    }
    out.reverse();
    Ok(out)
}

fn timeline(fetch: &dyn Fetch, repo: &str, pr: u64) -> Result<Vec<Value>, Error> {
    let mut out = Vec::new();
    for page in 1..=MAX_PAGES {
        let items = list(
            fetch,
            &format!("repos/{repo}/issues/{pr}/timeline?per_page={PER_PAGE}&page={page}"),
        )?;
        let last = items.len() < PER_PAGE;
        out.extend(items);
        if last {
            return Ok(out);
        }
    }
    Err("timeline too long").step("read a pull request timeline")
}

/// The latest finished run of the required check on `head`.
fn gate(fetch: &dyn Fetch, repo: &str, head: &str) -> Result<Option<String>, Error> {
    let path =
        format!("repos/{repo}/commits/{head}/check-runs?check_name={REQUIRED_CHECK}&filter=latest");
    let body = get(fetch, &path)?;
    let runs = body
        .get("check_runs")
        .and_then(Value::as_array)
        .ok_or("no check_runs")
        .step("read check runs")?;
    // A queue run of the same commit does not exist: the queue tests a merge.
    Ok(runs
        .iter()
        .filter_map(|r| r.get("conclusion")?.as_str())
        .next_back()
        .map(str::to_owned))
}

fn get(fetch: &dyn Fetch, path: &str) -> Result<Value, Error> {
    let bytes = fetch.get(path).step("GET from GitHub")?;
    serde_json::from_slice(&bytes).step("decode a GitHub response")
}

fn list(fetch: &dyn Fetch, path: &str) -> Result<Vec<Value>, Error> {
    match get(fetch, path)? {
        Value::Array(items) => Ok(items),
        _ => Err("expected a list").step("decode a GitHub response"),
    }
}

fn number(pull: &Value) -> Result<u64, Error> {
    pull.get("number")
        .and_then(Value::as_u64)
        .ok_or("pull request without a number")
        .step("decode a GitHub response")
}

fn text(v: &Value, pointer: &str) -> Result<String, Error> {
    v.pointer(pointer)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("missing {pointer}"))
        .step("decode a GitHub response")
}
