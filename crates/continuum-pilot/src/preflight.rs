//! Reads GitHub once per pull request and lists everything that holds it.

use crate::Plan;
use continuum_authority::Target;
use continuum_kernel::GitObjectId;
use continuum_merge::{
    Fetch, FetchError, GitHub, Hold, Hosting, HostingError, Merges, PullNumber, assess,
};
use continuum_ports::{GroupDefinition, TransactionId, Version};
use serde_json::Value;
use std::fmt::{self, Write as _};

const PER_PAGE: usize = 100;
/// Pages of rules read before the list is refused as unbounded.
const MAX_PAGES: usize = 50;

/// GitHub without its write: `PUT`, the native merge, is refused unsent.
pub struct ReadOnly<'a, F: Fetch>(pub &'a F);

impl<F: Fetch> Fetch for ReadOnly<'_, F> {
    fn get(&self, path: &str) -> Result<Vec<u8>, FetchError> {
        self.0.get(path)
    }

    fn put(&self, path: &str, _: &[u8]) -> Result<Vec<u8>, FetchError> {
        Err(FetchError {
            // A client error: the caller reads it as refused, not as unknown.
            status: Some(403),
            message: format!("PUT {path}: refused, the preflight only reads"),
        })
    }
}

/// Why a pull request cannot land now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
    /// Outside the plan's time window.
    OutsideWindow,
    /// The branch accepts merges only from its merge queue.
    MergeQueue,
    /// The branch does not exist.
    NoBranch,
    /// The head is not one commit on the branch tip, so what was validated
    /// could not be shown to be what lands.
    NotOnTip,
    /// The branch already holds as many commits as the plan names pull
    /// requests, or never held the plan's starting commit.
    Spent,
    Held(Hold),
}

impl fmt::Display for Block {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Block::OutsideWindow => f.write_str("outside the pilot's time window"),
            Block::MergeQueue => f.write_str("the branch only accepts its merge queue"),
            Block::NoBranch => f.write_str("the branch does not exist"),
            Block::Held(Hold::BaseUnenforced) => {
                f.write_str("the branch does not require heads to be up to date")
            }
            Block::Held(Hold::Protected(state)) => {
                write!(f, "GitHub reports its merge state as `{state}`")
            }
            Block::Held(Hold::Approvals { have, need }) => {
                write!(f, "{have} of {need} independent approvals of this head")
            }
            Block::NotOnTip => f.write_str(
                "the head's first parent is not the branch tip: update the pull request",
            ),
            Block::Spent => f.write_str(
                "the branch has taken every landing the plan allows, or did not start where it says",
            ),
            Block::Held(hold) => write!(f, "{hold:?}"),
        }
    }
}

/// One named pull request and what holds it; nothing, if it could land.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    pub pull: PullNumber,
    pub blocks: Vec<Block>,
}

/// Check every pull request the plan names, at `now` (Unix seconds). An
/// unreadable answer is an error, never a pass.
pub fn preflight<F: Fetch>(plan: &Plan, fetch: &F, now: u64) -> Result<Vec<Finding>, HostingError> {
    let check = |&pull| {
        let blocks = blocks(plan, fetch, pull, None, now)?;
        Ok(Finding { pull, blocks })
    };
    plan.pulls.iter().map(check).collect()
}

/// Everything that holds `pull` at `now`; nothing, if it could land. `head` is
/// the head it must have, if one was named.
pub(crate) fn blocks<F: Fetch>(
    plan: &Plan,
    fetch: &F,
    pull: PullNumber,
    head: Option<&GitObjectId>,
    now: u64,
) -> Result<Vec<Block>, HostingError> {
    let fetch = ReadOnly(fetch);
    let mut out = Vec::new();
    if !(plan.starts..plan.ends).contains(&now) {
        out.push(Block::OutsideWindow);
    }
    if has_merge_queue(plan, &fetch)? {
        out.push(Block::MergeQueue);
    }
    out.extend(holds(plan, &mut github(plan, fetch)?, pull, head)?);
    Ok(out)
}

pub(crate) fn github<F: Fetch>(plan: &Plan, fetch: F) -> Result<GitHub<F>, HostingError> {
    let slug = plan.repository.as_str();
    GitHub::new(plan.repository.clone(), slug, fetch)
        .ok_or_else(|| HostingError(format!("{slug} is not owner/name")))
}

fn holds(
    plan: &Plan,
    hosting: &mut dyn Hosting,
    pull: PullNumber,
    head: Option<&GitObjectId>,
) -> Result<Vec<Block>, HostingError> {
    let Some(expected_base) = hosting.branch(plan.branch.as_str())? else {
        return Ok(vec![Block::NoBranch]);
    };
    let target = Target {
        repository: plan.repository.clone(),
        branch: plan.branch.clone(),
        expected_base,
        candidate: match head {
            Some(head) => head.clone(),
            None => hosting.pull(pull)?.head,
        },
        group: group(pull)?,
    };
    let seen = Merges::observe(hosting, &target, pull)
        .map_err(|e| HostingError(format!("{pull}: {e}")))?;
    let mut out = Vec::new();
    if hosting.parents(&target.candidate)?.first() != Some(&target.expected_base) {
        out.push(Block::NotOnTip);
    }
    if spent(plan, hosting, &target.expected_base)? {
        out.push(Block::Spent);
    }
    if let Err(holds) = assess(&plan.rules, &target, &seen) {
        out.extend(holds.into_iter().map(Block::Held));
    }
    Ok(out)
}

/// Counts the branch's own commits back to where the plan says it started.
fn spent(plan: &Plan, hosting: &mut dyn Hosting, tip: &GitObjectId) -> Result<bool, HostingError> {
    let mut at = tip.clone();
    for _ in &plan.pulls {
        if at == plan.from {
            return Ok(false);
        }
        match hosting.parents(&at)?.into_iter().next() {
            Some(parent) => at = parent,
            None => return Ok(true),
        }
    }
    Ok(true)
}

/// The gate does not read the group; a landing binds the validated one.
fn group(pull: PullNumber) -> Result<GroupDefinition, HostingError> {
    let error = |e: String| HostingError(format!("{pull}: {e}"));
    let id = TransactionId::new(format!("pr-{}", pull.0)).map_err(|e| error(e.to_string()))?;
    let version = Version::new(1).ok_or_else(|| error("version".into()))?;
    GroupDefinition::new(vec![(id, version)]).map_err(|e| error(e.to_string()))
}

/// Reads every page of the branch's rules; a list that never ends is an error,
/// because a queue could be on the part not read.
fn has_merge_queue(plan: &Plan, fetch: &impl Fetch) -> Result<bool, HostingError> {
    let (slug, branch) = (plan.repository.as_str(), plan.branch.as_str());
    let queue = |r: &Value| r.get("type").and_then(Value::as_str) == Some("merge_queue");
    for page in 1..=MAX_PAGES {
        let path = format!("repos/{slug}/rules/branches/{branch}?per_page={PER_PAGE}&page={page}");
        let error = |e: String| HostingError(format!("GET {path}: {e}"));
        let bytes = fetch.get(&path).map_err(|e| error(e.message))?;
        let rules: Vec<Value> = serde_json::from_slice(&bytes).map_err(|e| error(e.to_string()))?;
        if rules.iter().any(queue) {
            return Ok(true);
        }
        if rules.len() < PER_PAGE {
            return Ok(false);
        }
    }
    Err(HostingError(format!(
        "rules of {branch}: more than {MAX_PAGES} pages"
    )))
}

pub fn render(plan: &Plan, findings: &[Finding]) -> String {
    let ready = findings.iter().filter(|f| f.blocks.is_empty()).count();
    let mut out = format!(
        "{} into {}: {ready} of {} could land now. Nothing was written.\n",
        plan.repository.as_str(),
        plan.branch.as_str(),
        findings.len()
    );
    for finding in findings {
        let state = if finding.blocks.is_empty() {
            "ready"
        } else {
            "held"
        };
        let _ = writeln!(out, "{} {state}", finding.pull);
        for block in &finding.blocks {
            let _ = writeln!(out, "  - {block}");
        }
    }
    out
}
