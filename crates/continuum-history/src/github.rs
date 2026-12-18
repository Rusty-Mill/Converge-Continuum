//! Projection of GitHub REST responses onto [`Pr`] and [`Run`].
//!
//! Pure: takes parsed JSON, never fetches. Only identities, timestamps and
//! outcomes are kept; bodies, messages, logins and URLs are dropped here.

use crate::model::{
    DecodeError, Event, Kind, Pr, Run, Trigger, object, opt_string, opt_time, string, uint,
};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// Projects one `pulls` item and its complete issue timeline.
pub fn pr(pull: &Value, timeline: &[Value]) -> Result<Pr, DecodeError> {
    let o = object(pull)?;
    let head = o
        .get("head")
        .map(object)
        .transpose()?
        .ok_or_else(|| field("head"))?;
    let base = o
        .get("base")
        .map(object)
        .transpose()?
        .ok_or_else(|| field("base"))?;
    let mut events = Vec::new();
    let mut commits = Vec::new();
    for item in timeline {
        let item = object(item)?;
        let Some(kind) = item
            .get("event")
            .and_then(Value::as_str)
            .and_then(Kind::from_name)
        else {
            continue;
        };
        if kind == Kind::Committed {
            commits.push(string(item, "sha")?);
        }
        events.push(Event {
            at: event_time(kind, item)?,
            kind,
        });
    }
    Ok(Pr {
        number: uint(o, "number")?,
        created_at: opt_time(o, "created_at")?,
        merged_at: opt_time(o, "merged_at")?,
        base: string(base, "ref")?,
        head_sha: string(head, "sha")?,
        merge_commit_sha: opt_string(o, "merge_commit_sha")?,
        commits,
        events,
    })
}

fn event_time(kind: Kind, item: &Map<String, Value>) -> Result<Option<i64>, DecodeError> {
    match kind {
        Kind::Reviewed => opt_time(item, "submitted_at"),
        Kind::Committed => match item.get("committer") {
            Some(c) => opt_time(object(c)?, "date"),
            None => Ok(None),
        },
        _ => opt_time(item, "created_at"),
    }
}

/// What a raw workflow run says about which pull request it validated.
#[derive(Debug, PartialEq, Eq)]
pub struct Links {
    pub trigger: Trigger,
    /// `pull_requests[].number` on a `pull_request` run (empty for fork PRs).
    pub prs: Vec<u64>,
    /// `N` from a merge-queue branch `gh-readonly-queue/<base>/pr-N-<sha>`.
    pub queue_pr: Option<u64>,
    pub head_sha: String,
}

/// The run's links, or `None` for triggers other than `pull_request`/`merge_group`.
pub fn run_links(run: &Value) -> Result<Option<Links>, DecodeError> {
    let o = object(run)?;
    let Some(trigger) = Trigger::from_name(&string(o, "event")?) else {
        return Ok(None);
    };
    let prs = match o.get("pull_requests").and_then(Value::as_array) {
        Some(items) => items
            .iter()
            .map(|p| object(p).and_then(|p| uint(p, "number")))
            .collect::<Result<_, _>>()?,
        None => Vec::new(),
    };
    let queue_pr = opt_string(o, "head_branch")?
        .as_deref()
        .and_then(queue_branch_pr);
    Ok(Some(Links {
        trigger,
        prs,
        queue_pr,
        head_sha: string(o, "head_sha")?,
    }))
}

/// Projects a raw run already linked to cohort pull request `pr`.
pub fn run(raw: &Value, trigger: Trigger, pr: u64) -> Result<Run, DecodeError> {
    let o = object(raw)?;
    let attempt = u32::try_from(uint(o, "run_attempt")?).map_err(|_| field("run_attempt"))?;
    Ok(Run {
        id: uint(o, "id")?,
        workflow_id: uint(o, "workflow_id")?,
        trigger,
        pr,
        head_sha: string(o, "head_sha")?,
        attempt,
        created_at: opt_time(o, "created_at")?,
        started_at: opt_time(o, "run_started_at")?,
        updated_at: opt_time(o, "updated_at")?,
        conclusion: opt_string(o, "conclusion")?,
    })
}

/// Why a run was not linked to exactly one cohort pull request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Unlinked {
    /// It names a pull request outside the cohort, or none at all.
    OutsideCohort,
    /// It names more than one cohort pull request.
    Ambiguous,
}

/// Links a run to one cohort pull request: the queue branch for merge-group
/// runs; `pull_requests`, then the head SHA among cohort commits, otherwise.
/// `by_sha` maps each commit SHA to every cohort PR that lists it.
pub fn link(
    links: &Links,
    by_sha: &BTreeMap<&str, Vec<u64>>,
    cohort: &[u64],
) -> Result<u64, Unlinked> {
    let in_cohort = |n: &u64| cohort.binary_search(n).is_ok();
    if links.trigger == Trigger::MergeGroup {
        return links
            .queue_pr
            .filter(in_cohort)
            .ok_or(Unlinked::OutsideCohort);
    }
    let mut named: Vec<u64> = links.prs.iter().copied().filter(in_cohort).collect();
    if named.is_empty() {
        named = by_sha
            .get(links.head_sha.as_str())
            .cloned()
            .unwrap_or_default();
    }
    named.sort_unstable();
    named.dedup();
    match named.as_slice() {
        [one] => Ok(*one),
        [] => Err(Unlinked::OutsideCohort),
        _ => Err(Unlinked::Ambiguous),
    }
}

fn queue_branch_pr(branch: &str) -> Option<u64> {
    let rest = branch.strip_prefix("gh-readonly-queue/")?;
    let (_, tail) = rest.rsplit_once("/pr-")?;
    let (number, _sha) = tail.split_once('-')?;
    number.parse().ok()
}

fn field(name: &str) -> DecodeError {
    DecodeError(format!("bad or missing field `{name}`"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_queue_branches() {
        assert_eq!(
            queue_branch_pr("gh-readonly-queue/main/pr-2458-706f97"),
            Some(2458)
        );
        assert_eq!(
            queue_branch_pr("gh-readonly-queue/release/1.x/pr-7-ab"),
            Some(7)
        );
        assert_eq!(queue_branch_pr("main"), None);
        assert_eq!(queue_branch_pr("gh-readonly-queue/main/pr-x-ab"), None);
    }
}
