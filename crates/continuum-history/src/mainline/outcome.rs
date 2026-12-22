//! Signals about a landing, derived from the dataset. Pure.
//!
//! These say what was observed after a revision landed, never why. A red main
//! can be the landing's fault, a flaky test or the environment, and a revert
//! can undo a sound change. Whoever reports a cause must call it a hypothesis.

use super::dataset::{Dataset, Landing, MainRun};
use super::revert::Target;
use crate::time::Ts;

/// Why a signal was not observed. Never the same as nothing went wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Gap {
    /// No `push` run that did any work exists for the landing.
    NoRun,
    /// A run had not finished at the capture.
    RunUnfinished,
    /// A run concluded `failure` but none of its steps failed: it never tested the code.
    NoStepFailed,
    /// A run was cancelled, timed out or ended in another way that proves nothing.
    Inconclusive,
    /// The landing is red, but its predecessor's state was not observed.
    PredecessorUnobserved,
    /// The follow-up window had not passed at the capture.
    FollowUpOpen,
    /// No later landing had passed at the capture.
    StillRed,
}

impl Gap {
    pub fn label(self) -> &'static str {
        match self {
            Gap::NoRun => "no_run",
            Gap::RunUnfinished => "run_unfinished",
            Gap::NoStepFailed => "no_step_failed",
            Gap::Inconclusive => "inconclusive",
            Gap::PredecessorUnobserved => "predecessor_unobserved",
            Gap::FollowUpOpen => "follow_up_open",
            Gap::StillRed => "still_red",
        }
    }
}

/// Mainline CI on exactly this revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Check {
    Passed,
    /// Passed, but only on a later attempt of an unchanged revision.
    PassedOnRerun,
    Failed,
    Missing(Gap),
}

impl Check {
    fn passed(self) -> bool {
        matches!(self, Check::Passed | Check::PassedOnRerun)
    }
}

/// Whether the mainline turned red at this landing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Breakage {
    /// It passed.
    None,
    /// It failed and its predecessor passed. `Err` while no later landing passed.
    New(Result<Recovery, Gap>),
    /// It failed and so did its predecessor.
    AlreadyRed,
    Missing(Gap),
}

/// The first later landing that passed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recovery {
    /// Index of that landing in the dataset.
    pub landing: usize,
    /// Whether a landing up to it reverted the one that turned main red.
    pub by_revert: bool,
    /// Seconds between the two landings' committer dates. Not when CI turned
    /// green: the source has no completion time for a run.
    pub landing_gap: Ts,
}

/// A later landing that reverts all or part of this one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevertedBy {
    /// Index of the reverting landing in the dataset.
    pub landing: usize,
    /// The commit in it that names the revert.
    pub commit: String,
}

/// Everything observed about one landing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub check: Check,
    /// Its runs, by id.
    pub runs: Vec<u64>,
    pub breakage: Breakage,
    /// Later landings that revert it; `Err` when there are none but it was not
    /// watched for the whole follow-up window.
    pub reverted: Result<Vec<RevertedBy>, Gap>,
    /// Reverts it carries whose target is no captured commit or PR.
    pub unlinked_reverts: usize,
}

/// One outcome per landing, in dataset order.
pub fn outcomes(data: &Dataset) -> Vec<Outcome> {
    let runs: Vec<Vec<&MainRun>> = data
        .landings
        .iter()
        .map(|l| data.runs.iter().filter(|r| r.head_sha == l.sha).collect())
        .collect();
    let checks: Vec<Check> = runs.iter().map(|r| check(r)).collect();
    let (reverted, unlinked) = reverts(&data.landings);
    data.landings
        .iter()
        .enumerate()
        .map(|(i, l)| Outcome {
            check: checks[i],
            runs: runs[i].iter().map(|r| r.id).collect(),
            breakage: breakage(i, &checks, &reverted[i], &data.landings),
            reverted: if reverted[i].is_empty() && !data.manifest.followed_up(l) {
                Err(Gap::FollowUpOpen)
            } else {
                Ok(reverted[i].clone())
            },
            unlinked_reverts: unlinked[i],
        })
        .collect()
}

/// One verdict over a landing's runs: a failed step decides it; otherwise any
/// run that proves nothing leaves it missing.
fn check(runs: &[&MainRun]) -> Check {
    let mut gap = None;
    let mut passed = None;
    for r in runs {
        let missing = match r.conclusion.as_deref() {
            Some("failure") if r.step_failed == Some(true) => return Check::Failed,
            Some("success") => {
                let rerun = passed.unwrap_or(false) || r.attempt > 1;
                passed = Some(rerun);
                continue;
            }
            Some("skipped" | "neutral") => continue,
            Some("failure") => Gap::NoStepFailed,
            None => Gap::RunUnfinished,
            Some(_) => Gap::Inconclusive,
        };
        gap = gap.or(Some(missing));
    }
    match (gap, passed) {
        (Some(g), _) => Check::Missing(g),
        (None, None) => Check::Missing(Gap::NoRun),
        (None, Some(true)) => Check::PassedOnRerun,
        (None, Some(false)) => Check::Passed,
    }
}

fn breakage(i: usize, checks: &[Check], reverted: &[RevertedBy], landings: &[Landing]) -> Breakage {
    match checks[i] {
        Check::Passed | Check::PassedOnRerun => return Breakage::None,
        Check::Missing(g) => return Breakage::Missing(g),
        Check::Failed => {}
    }
    match i.checked_sub(1).map(|p| checks[p]) {
        None | Some(Check::Missing(_)) => return Breakage::Missing(Gap::PredecessorUnobserved),
        Some(Check::Failed) => return Breakage::AlreadyRed,
        Some(Check::Passed | Check::PassedOnRerun) => {}
    }
    let green = (i + 1..checks.len()).find(|&j| checks[j].passed());
    Breakage::New(green.ok_or(Gap::StillRed).map(|j| Recovery {
        landing: j,
        by_revert: reverted.iter().any(|r| r.landing <= j),
        landing_gap: landings[j].landed_at - landings[i].landed_at,
    }))
}

/// For each landing, the later landings that revert it, and how many reverts it
/// carries that match nothing captured. A revert of a commit in the same
/// landing never reached the mainline on its own, so it counts as neither.
fn reverts(landings: &[Landing]) -> (Vec<Vec<RevertedBy>>, Vec<usize>) {
    let mut reverted = vec![Vec::new(); landings.len()];
    let mut unlinked = vec![0; landings.len()];
    for (j, l) in landings.iter().enumerate() {
        for r in &l.reverts {
            match resolve(&r.target, &landings[..=j]) {
                Some(i) if i == j => {}
                Some(i) => {
                    let by = RevertedBy {
                        landing: j,
                        commit: r.by.clone(),
                    };
                    // One commit can name the same landing by SHA and by PR.
                    if !reverted[i].contains(&by) {
                        reverted[i].push(by);
                    }
                }
                None => unlinked[j] += 1,
            }
        }
    }
    (reverted, unlinked)
}

/// The one landing that brought in `target`; `None` if none did or several match.
fn resolve(target: &Target, landings: &[Landing]) -> Option<usize> {
    let matches = |l: &Landing| match target {
        Target::Commit(sha) => {
            l.sha.starts_with(sha) || l.contains.iter().any(|c| c.starts_with(sha))
        }
        Target::Pr(n) => l.pr == Some(*n),
        Target::Unnamed => false,
    };
    let mut found = landings
        .iter()
        .enumerate()
        .filter(|(_, l)| matches(l))
        .map(|(i, _)| i);
    let first = found.next()?;
    found.next().is_none().then_some(first)
}
