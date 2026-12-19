//! Measure an affected run against a full run of the same candidate.

use crate::plan::Plan;
use continuum_validation::{Evidence, Field, Inputs, Scope, Status};
use std::collections::BTreeMap;

/// Why two runs cannot be compared.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The affected run is not bound to this plan's scope.
    WrongPlan,
    /// The full or baseline run is not a full-scope run.
    NotFull,
    /// The runs differ in an input other than scope and checks, or are not
    /// for the plan's base revision: the first such field.
    Mismatch(Field),
    /// An affected check (named) is not the full run's check of that name.
    NotSubset(String),
    /// The baseline does not run exactly the full run's checks.
    BaselineChecks,
    /// The baseline is for another base revision or execution context (the
    /// first differing field), or is the full run's own candidate.
    Baseline(Field),
    /// A run was cut short: comparisons need every result.
    Incomplete,
}

/// How an affected run compares with the full run of the same candidate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Comparison {
    /// Checks the affected run ran.
    pub ran: usize,
    /// Full-run checks the affected run did not run: the work saved.
    pub skipped: usize,
    /// Full-run checks that did not pass and that the affected run skipped.
    pub missed: Vec<String>,
    /// Checks in both runs whose outcome differs: a nondeterministic check
    /// or an environment the inputs do not bind.
    pub disagreed: Vec<String>,
    /// Affected checks whose outcome is the same at the baseline (the base
    /// revision's full run) and in the full run: an upper bound on redundant
    /// work, since an unchanged outcome does not prove the check unaffected.
    /// Empty without a baseline.
    pub unchanged: Vec<String>,
}

impl Comparison {
    /// No missed failure and no disagreement.
    pub fn sound(&self) -> bool {
        self.missed.is_empty() && self.disagreed.is_empty()
    }
}

/// Compare `affected` (run for `plan`) with `full`, a full-scope run of the
/// same candidate, and optionally `baseline`, a full-scope run standing for
/// the base: same base revision and execution context, another candidate.
pub fn compare(
    plan: &Plan,
    affected: &Evidence,
    full: &Evidence,
    baseline: Option<&Evidence>,
) -> Result<Comparison, Refusal> {
    if affected.inputs().scope() != plan.scope() {
        return Err(Refusal::WrongPlan);
    }
    if full.inputs().scope() != Scope::Full {
        return Err(Refusal::NotFull);
    }
    if full.inputs().base() != plan.base() {
        return Err(Refusal::Mismatch(Field::Base));
    }
    if let Some(field) = same_candidate(affected.inputs(), full.inputs()) {
        return Err(Refusal::Mismatch(field));
    }
    for check in affected.inputs().checks() {
        if !full.inputs().checks().contains(check) {
            return Err(Refusal::NotSubset(check.name().to_owned()));
        }
    }
    let after = outcomes(full)?;
    let ran = outcomes(affected)?;
    let before = match baseline {
        None => None,
        Some(baseline) => Some(outcomes(paired_baseline(baseline, full)?)?),
    };
    let missed = after
        .iter()
        .filter(|(name, status)| ***status != Status::Passed && !ran.contains_key(*name))
        .map(|(name, _)| (*name).to_owned())
        .collect();
    let disagreed = ran
        .iter()
        .filter(|(name, status)| after.get(*name) != Some(*status))
        .map(|(name, _)| (*name).to_owned())
        .collect();
    let unchanged = before
        .map(|before| {
            ran.keys()
                .filter(|name| before.contains_key(*name) && before.get(*name) == after.get(*name))
                .map(|name| (*name).to_owned())
                .collect()
        })
        .unwrap_or_default();
    Ok(Comparison {
        ran: ran.len(),
        skipped: after.len() - ran.len(),
        missed,
        disagreed,
        unchanged,
    })
}

/// A baseline must be a full run of the same base revision, in the same
/// execution context, with the same checks, on another candidate than `full`.
/// That its candidate is content-equivalent to the base is the caller's
/// statement: inputs bind the candidate tree, not the base tree.
fn paired_baseline<'a>(baseline: &'a Evidence, full: &Evidence) -> Result<&'a Evidence, Refusal> {
    let (b, f) = (baseline.inputs(), full.inputs());
    if b.scope() != Scope::Full {
        return Err(Refusal::NotFull);
    }
    if b.checks() != f.checks() {
        return Err(Refusal::BaselineChecks);
    }
    let context = [
        (b.repository() == f.repository(), Field::Repository),
        (b.base() == f.base(), Field::Base),
        (b.tree() != f.tree(), Field::Tree),
        (b.lock() == f.lock(), Field::Lock),
        (b.toolchain() == f.toolchain(), Field::Toolchain),
        (b.tools() == f.tools(), Field::Tools),
        (b.environment() == f.environment(), Field::Environment),
        (b.policy() == f.policy(), Field::Policy),
        (b.max_log_bytes() == f.max_log_bytes(), Field::LogLimit),
    ];
    match context.into_iter().find(|(same, _)| !same) {
        Some((_, field)) => Err(Refusal::Baseline(field)),
        None => Ok(baseline),
    }
}

/// Each check's outcome by name; refused unless every check has a result.
fn outcomes(evidence: &Evidence) -> Result<BTreeMap<&str, &Status>, Refusal> {
    if evidence.results().len() != evidence.inputs().checks().len() {
        return Err(Refusal::Incomplete);
    }
    Ok(evidence
        .results()
        .iter()
        .map(|r| (r.name.as_str(), &r.status))
        .collect())
}

/// The first input other than scope and checks in which the runs differ.
fn same_candidate(a: &Inputs, b: &Inputs) -> Option<Field> {
    [
        (a.application() == b.application(), Field::Application),
        (a.repository() == b.repository(), Field::Repository),
        (a.base() == b.base(), Field::Base),
        (a.closure() == b.closure(), Field::Closure),
        (a.members() == b.members(), Field::Members),
        (a.tree() == b.tree(), Field::Tree),
        (a.group() == b.group(), Field::Group),
        (a.lock() == b.lock(), Field::Lock),
        (a.toolchain() == b.toolchain(), Field::Toolchain),
        (a.tools() == b.tools(), Field::Tools),
        (a.environment() == b.environment(), Field::Environment),
        (a.policy() == b.policy(), Field::Policy),
        (a.max_log_bytes() == b.max_log_bytes(), Field::LogLimit),
    ]
    .into_iter()
    .find_map(|(same, field)| (!same).then_some(field))
}
