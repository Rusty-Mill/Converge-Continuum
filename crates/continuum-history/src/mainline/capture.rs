//! Read-only capture of a branch's landings and their `push` runs.

use super::dataset::{Dataset, Landing, MainRun, Manifest, small};
use super::revert::{Revert, landed_pr, targets};
use crate::capture::{Error, Fetch, PER_PAGE, Session, day_runs, decode, list};
use crate::dataset;
use crate::model::{DecodeError, array, object, opt_string, opt_time, string, uint};
use crate::time::{self, DAY, Ts};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// What to capture.
#[derive(Clone, Debug)]
pub struct Request {
    pub dataset: String,
    pub repo: String,
    pub branch: String,
    pub window_start: Ts,
    pub follow_up_days: u32,
    pub captured_at: Ts,
}

/// The dataset and the raw responses it was projected from, in fetch order.
pub struct Capture {
    pub dataset: Dataset,
    pub raw: Vec<(String, Vec<u8>)>,
}

/// A listed commit, before it is known to be a landing or part of one.
struct Commit {
    parents: Vec<String>,
    at: Ts,
    pr: Option<u64>,
    reverts: Vec<Revert>,
}

/// Captures `req`. Any failed request or unexpected shape aborts it.
pub fn capture(fetch: &dyn Fetch, req: &Request) -> Result<Capture, Error> {
    let mut s = Session::new(fetch);
    let path = format!("repos/{}/git/ref/heads/{}", req.repo, req.branch);
    let head = s.get(path.clone())?;
    let tip = at(&path, || {
        string(
            object(object(&head)?.get("object").unwrap_or(&Value::Null))?,
            "sha",
        )
    })?;
    let path = format!(
        "repos/{}/commits?sha={tip}&since={}",
        req.repo,
        time::format(req.window_start)
    );
    let mut commits = BTreeMap::new();
    for item in list(&mut s, &path)? {
        let (sha, c) = at(&path, || commit(&item, &req.repo))?;
        commits.insert(sha, c);
    }
    let chain = first_parents(&mut s, req, &tip, &commits)?;
    let landings = landings(&chain, &commits);
    let (runs, unlinked_runs) = main_runs(&mut s, req, &landings)?;
    let manifest = Manifest {
        dataset: req.dataset.clone(),
        repo: req.repo.clone(),
        branch: req.branch.clone(),
        tip,
        window_start: req.window_start,
        captured_at: req.captured_at,
        follow_up_days: req.follow_up_days,
        unlinked_runs,
        pages: s.pages,
        files: BTreeMap::new(),
    };
    Ok(Capture {
        dataset: Dataset::new(manifest, landings, runs).map_err(Error::Dataset)?,
        raw: s.raw,
    })
}

/// The mainline's listed commits, oldest first. The first one's parent must
/// predate the window, or the listing had a hole and the capture is refused.
fn first_parents<'a>(
    s: &mut Session,
    req: &Request,
    tip: &str,
    commits: &'a BTreeMap<String, Commit>,
) -> Result<Vec<&'a str>, Error> {
    let mut chain = Vec::new();
    let mut next = Some(tip.to_owned());
    while let Some(sha) = next.take() {
        let Some((key, c)) = commits.get_key_value(&sha) else {
            let path = format!("repos/{}/git/commits/{sha}", req.repo);
            let body = s.get(path.clone())?;
            if at(&path, || committed(&body))? >= req.window_start {
                let why = format!("mainline commit {sha} is in the window but was not listed");
                return Err(Error::Dataset(dataset::Error::Inconsistent(why)));
            }
            break;
        };
        // Older commits can carry later dates; the chain ends at the first one outside.
        if c.at < req.window_start {
            break;
        }
        chain.push(key.as_str());
        next = c.parents.first().cloned();
    }
    chain.reverse();
    Ok(chain)
}

/// Each mainline commit with the other listed commits it was the first to reach.
fn landings(chain: &[&str], commits: &BTreeMap<String, Commit>) -> Vec<Landing> {
    let mut landed: BTreeSet<&str> = chain.iter().copied().collect();
    let mut out = Vec::with_capacity(chain.len());
    for &sha in chain {
        let c = &commits[sha];
        let mut contains = Vec::new();
        let mut reverts = c.reverts.clone();
        let mut todo: Vec<&str> = c.parents.iter().skip(1).map(String::as_str).collect();
        while let Some(side) = todo.pop() {
            let Some(inner) = commits.get(side) else {
                continue;
            };
            if !landed.insert(side) {
                continue;
            }
            contains.push(side.to_owned());
            reverts.extend(inner.reverts.iter().cloned());
            todo.extend(inner.parents.iter().map(String::as_str));
        }
        contains.sort_unstable();
        reverts.sort_by(|a, b| (&a.by, &a.target).cmp(&(&b.by, &b.target)));
        out.push(Landing {
            sha: sha.to_owned(),
            parent: c.parents.first().cloned(),
            landed_at: c.at,
            pr: c.pr,
            contains,
            reverts,
        });
    }
    out
}

/// The branch's `push` runs on a landing, one query per UTC day, and how many
/// were on none.
fn main_runs(
    s: &mut Session,
    req: &Request,
    landings: &[Landing],
) -> Result<(Vec<MainRun>, u64), Error> {
    let mut raw = BTreeMap::new();
    let mut day = req.window_start;
    while day < req.captured_at {
        let end = (day + DAY).min(req.captured_at) - 1;
        let query = format!(
            "repos/{}/actions/runs?event=push&branch={}&created={}..{}",
            req.repo,
            req.branch,
            time::format(day),
            time::format(end)
        );
        day_runs(s, &query, &mut raw)?;
        day += DAY;
    }
    let heads: BTreeSet<&str> = landings.iter().map(|l| l.sha.as_str()).collect();
    let mut runs = Vec::new();
    let mut unlinked = 0;
    for (id, value) in &raw {
        let mut run = at(&format!("actions/runs/{id}"), || main_run(value))?;
        if !heads.contains(run.head_sha.as_str()) {
            unlinked += 1;
            continue;
        }
        if run.conclusion.as_deref() == Some("failure") {
            run.step_failed = Some(step_failed(s, &req.repo, *id)?);
        }
        runs.push(run);
    }
    Ok((runs, unlinked))
}

/// Whether any step of the run's latest attempt failed.
fn step_failed(s: &mut Session, repo: &str, id: u64) -> Result<bool, Error> {
    let path = format!("repos/{repo}/actions/runs/{id}/jobs?per_page={PER_PAGE}&page=1");
    let body = s.get(path.clone())?;
    at(&path, || {
        let o = object(&body)?;
        let jobs = array(o, "jobs")?;
        if uint(o, "total_count")? != jobs.len() as u64 {
            return Err(DecodeError("more jobs than one page lists".into()));
        }
        let mut failed = false;
        for job in jobs {
            for step in array(object(job)?, "steps")? {
                failed |= opt_string(object(step)?, "conclusion")?.as_deref() == Some("failure");
            }
        }
        Ok(failed)
    })
}

fn main_run(v: &Value) -> Result<MainRun, DecodeError> {
    let o = object(v)?;
    Ok(MainRun {
        id: uint(o, "id")?,
        workflow_id: uint(o, "workflow_id")?,
        head_sha: string(o, "head_sha")?,
        attempt: small(o, "run_attempt")?,
        created_at: opt_time(o, "created_at")?,
        updated_at: opt_time(o, "updated_at")?,
        conclusion: opt_string(o, "conclusion")?,
        step_failed: None,
    })
}

fn commit(item: &Value, repo: &str) -> Result<(String, Commit), DecodeError> {
    let o = object(item)?;
    let sha = string(o, "sha")?;
    let inner = o.get("commit").unwrap_or(&Value::Null);
    let message = string(object(inner)?, "message")?;
    let parents = array(o, "parents")?
        .iter()
        .map(|p| string(object(p)?, "sha"))
        .collect::<Result<_, _>>()?;
    let reverts = targets(&message, repo)
        .into_iter()
        .map(|target| Revert {
            by: sha.clone(),
            target,
        })
        .collect();
    let c = Commit {
        parents,
        at: committed(inner)?,
        pr: landed_pr(&message),
        reverts,
    };
    Ok((sha, c))
}

/// The committer date of a Git commit object.
fn committed(v: &Value) -> Result<Ts, DecodeError> {
    let committer = object(v)?.get("committer").unwrap_or(&Value::Null);
    opt_time(object(committer)?, "date")?.ok_or_else(|| DecodeError("no committer date".into()))
}

/// Runs a decoding step, naming the request it failed on.
fn at<T>(path: &str, step: impl FnOnce() -> Result<T, DecodeError>) -> Result<T, Error> {
    step().map_err(|e| decode(path, &e.0))
}
