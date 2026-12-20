//! Go/no-go criteria, fixed before they are evaluated, and the staged
//! recommendation they give. Pure: the same inputs give the same verdict.

use crate::baseline::Baseline;
use crate::experiment::ArmResult;
use crate::matrix::{Matrix, Trial};

/// Observed latency p50 may be at most this multiple of the zero-overhead
/// estimate on the same workload.
pub const OVERHEAD_FACTOR: i64 = 2;
/// Redundant validations per change allowed in the fault-free rows: at most
/// one stale revalidation, so at most double the merge queue's one anchor run
/// per PR (p50 1).
pub const REDUNDANT_PER_CHANGE: f64 = 1.0;

/// One criterion, evaluated.
#[derive(Clone, Debug, PartialEq)]
pub struct Criterion {
    pub name: &'static str,
    pub rule: String,
    pub observed: String,
    pub met: bool,
}

/// What the evidence supports for one stage. Only the read-only stage can be
/// a plain go: a stage that writes refs is at most conditional on people.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Go,
    /// Every criterion is met; each precondition still needs a person.
    Conditional,
    NoGo,
}

impl Decision {
    pub fn name(self) -> &'static str {
        match self {
            Decision::Go => "GO",
            Decision::Conditional => "GO IF",
            Decision::NoGo => "NO-GO",
        }
    }
}

/// A rollout stage and what the evidence supports for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stage {
    pub name: &'static str,
    pub scope: &'static str,
    pub decision: Decision,
    pub needs: Vec<&'static str>,
}

/// Conditions no offline data can show; a person confirms each before stage 2.
pub const PRECONDITIONS: [&str; 5] = [
    "stage 1 has run on real Rusty Mill PRs at real time scale and meets the same criteria there",
    "a strict required-checks ruleset on the target branch, so the #916 merge path is not held at Hold::BaseUnenforced",
    "Nano's explicit permission for the pilot, its repository, branch, PR subset and duration",
    "the GitHub merge queue stays the rollback path and the sole path for PRs outside the subset",
    "authority stays at Level 2 or below; Level 3 is refused by continuum-authority and not requested",
];

/// The least-compressed matrix: its overhead distorts latency the least.
pub fn least_compressed(matrices: &[Matrix]) -> Option<&Matrix> {
    matrices.iter().max_by_key(|m| m.us_per_s)
}

fn fault_free(m: &Matrix) -> impl Iterator<Item = &Trial> {
    m.trials.iter().filter(|t| t.fault == "none")
}

fn list(m: &Matrix, f: impl Fn(&Trial) -> String) -> String {
    let parts: Vec<String> = fault_free(m)
        .map(|t| format!("{} {}", t.shape, f(t)))
        .collect();
    parts.join(", ")
}

/// Evaluates every criterion; `None` when there is no matrix run.
pub fn criteria(
    base: &Baseline,
    arms: &[ArmResult],
    matrices: &[Matrix],
) -> Option<Vec<Criterion>> {
    let m = least_compressed(matrices)?;
    let trials = matrices.iter().flat_map(|m| &m.trials);
    let (ok, all) = trials.fold((0, 0), |(ok, all), t| {
        (ok + usize::from(t.is_correct()), all + 1)
    });
    let violations: usize = arms.iter().map(|a| a.violations).sum();
    let scale = format!("at {} us per workload s", m.us_per_s);
    Some(vec![
        Criterion {
            name: "correctness",
            rule: "every #923 trial integrates every change and passes every check; no #922 run breaks a scheduler invariant".into(),
            observed: format!("{ok}/{all} trials correct; {violations} invariant violations"),
            met: ok == all && violations == 0,
        },
        Criterion {
            name: "overhead",
            rule: format!("fault-free latency p50 at most {OVERHEAD_FACTOR}x the zero-overhead estimate, {scale}"),
            observed: list(m, |t| format!("{} vs {}", t.latency.0, t.latency_est.0)),
            met: fault_free(m).all(|t| t.latency.0 <= OVERHEAD_FACTOR * t.latency_est.0),
        },
        Criterion {
            name: "tail latency",
            rule: format!(
                "fault-free latency p95 at most the merge queue's p95 ({} s), {scale}; pairing by name only",
                base.latency_p95.value
            ),
            observed: list(m, |t| t.latency.1.to_string()),
            met: fault_free(m).all(|t| t.latency.1 <= base.latency_p95.value),
        },
        Criterion {
            name: "redundant work",
            rule: format!("fault-free redundant validations per change at most {REDUNDANT_PER_CHANGE:.1}, {scale}"),
            observed: format!(
                "{}; merge queue {:.2} extra anchor runs per PR",
                list(m, |t| format!("{:.2}", t.redundant_per_change())),
                base.extra_anchor_runs_per_pr
            ),
            met: fault_free(m).all(|t| t.redundant_per_change() <= REDUNDANT_PER_CHANGE),
        },
    ])
}

/// The staged recommendation the criteria give.
pub fn stages(criteria: &[Criterion]) -> Vec<Stage> {
    let met = |name: &str| criteria.iter().any(|c| c.name == name && c.met);
    let all = criteria.iter().all(|c| c.met);
    vec![
        Stage {
            name: "stage 1: shadow",
            scope: "read-only on Rusty Mill: import PRs, plan and validate in Converge's own worktrees, record what it would have done beside the merge queue; no ref writes, no board moves",
            decision: if met("correctness") {
                Decision::Go
            } else {
                Decision::NoGo
            },
            needs: vec!["correctness"],
        },
        Stage {
            name: "stage 2: promoting pilot",
            scope: "a named PR subset lands through the #916 GitHub native merge path with exact-head evidence",
            decision: if all {
                Decision::Conditional
            } else {
                Decision::NoGo
            },
            needs: vec![
                "every criterion",
                "every precondition, confirmed by a person",
            ],
        },
        Stage {
            name: "stage 3: autonomous Level 3 or replacing Git",
            scope: "not proposed; out of scope for M5 and refused by continuum-authority",
            decision: Decision::NoGo,
            needs: vec!["a separate decision; no M5 evidence bears on it"],
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(name: &'static str, met: bool) -> Criterion {
        Criterion {
            name,
            rule: String::new(),
            observed: String::new(),
            met,
        }
    }

    fn decisions(s: &[Stage]) -> Vec<Decision> {
        s.iter().map(|s| s.decision).collect()
    }

    #[test]
    fn shadow_needs_only_correctness() {
        let s = stages(&[c("correctness", true), c("overhead", false)]);
        assert_eq!(
            decisions(&s),
            [Decision::Go, Decision::NoGo, Decision::NoGo]
        );
    }

    #[test]
    fn nothing_goes_without_correctness() {
        let s = stages(&[c("correctness", false), c("overhead", true)]);
        assert_eq!(decisions(&s), [Decision::NoGo; 3]);
    }

    #[test]
    fn a_promoting_pilot_is_at_most_conditional_and_stage_three_never_goes() {
        let s = stages(&[c("correctness", true), c("overhead", true)]);
        assert_eq!(
            decisions(&s),
            [Decision::Go, Decision::Conditional, Decision::NoGo]
        );
    }
}
