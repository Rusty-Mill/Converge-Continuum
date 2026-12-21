//! Go/no-go criteria, fixed before they are evaluated, and the staged
//! recommendation they give. Pure: the same inputs give the same verdict.

use crate::baseline::Baseline;
use crate::experiment::ArmResult;
use crate::matrix::{Matrix, Trial};
use std::collections::BTreeSet;

/// Observed latency p50 may be at most this multiple of the zero-overhead
/// estimate on the same workload.
pub const OVERHEAD_FACTOR: i64 = 2;
/// Redundant validations per change allowed in the fault-free rows: at most
/// one stale revalidation, so at most double the merge queue's one anchor run
/// per PR (p50 1).
pub const REDUNDANT_PER_CHANGE: f64 = 1.0;

/// A criterion's outcome. `Insufficient` is not a pass: the evidence it
/// needs is absent, and nothing failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Met,
    NotMet,
    Insufficient,
}

impl Status {
    fn of(met: bool) -> Self {
        if met { Status::Met } else { Status::NotMet }
    }

    pub fn name(self) -> &'static str {
        match self {
            Status::Met => "met",
            Status::NotMet => "NOT met",
            Status::Insufficient => "INSUFFICIENT",
        }
    }
}

/// One criterion, evaluated.
#[derive(Clone, Debug, PartialEq)]
pub struct Criterion {
    pub name: &'static str,
    pub rule: String,
    pub observed: String,
    pub status: Status,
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
    let scale = format!("at {} us per workload s", m.us_per_s);
    Some(vec![
        correctness(arms, matrices),
        Criterion {
            name: "overhead",
            rule: format!(
                "fault-free latency p50 at most {OVERHEAD_FACTOR}x the zero-overhead estimate, {scale}"
            ),
            observed: list(m, |t| format!("{} vs {}", t.latency.0, t.latency_est.0)),
            status: Status::of(
                fault_free(m).all(|t| t.latency.0 <= OVERHEAD_FACTOR * t.latency_est.0),
            ),
        },
        Criterion {
            name: "tail latency",
            rule: format!(
                "fault-free latency p95 at most the merge queue's p95 ({} s), {scale}; pairing by name only",
                base.latency_p95.value
            ),
            observed: list(m, |t| t.latency.1.to_string()),
            status: Status::of(fault_free(m).all(|t| t.latency.1 <= base.latency_p95.value)),
        },
        Criterion {
            name: "redundant work",
            rule: format!(
                "fault-free redundant validations per change at most {REDUNDANT_PER_CHANGE:.1}, {scale}"
            ),
            observed: format!(
                "{}; merge queue {:.2} extra anchor runs per PR",
                list(m, |t| format!("{:.2}", t.redundant_per_change())),
                base.extra_anchor_runs_per_pr
            ),
            status: Status::of(
                fault_free(m).all(|t| t.redundant_per_change() <= REDUNDANT_PER_CHANGE),
            ),
        },
    ])
}

/// Correctness: met only when an exact-source run of the corrected matrix
/// covers every shape and fault seen and every such trial passed. A failure in
/// any run, historical or not, or a #922 invariant violation, is not met.
pub fn correctness(arms: &[ArmResult], matrices: &[Matrix]) -> Criterion {
    let trials = || matrices.iter().flat_map(|m| &m.trials);
    let failed = trials().filter(|t| !t.is_correct()).count();
    let violations: usize = arms.iter().map(|a| a.violations).sum();
    let cells: BTreeSet<(&str, &str)> = trials()
        .map(|t| (t.shape.as_str(), t.fault.as_str()))
        .collect();
    let covered: BTreeSet<(&str, &str)> = matrices
        .iter()
        .flat_map(Matrix::evidence)
        .map(|t| (t.shape.as_str(), t.fault.as_str()))
        .collect();
    let status = if failed > 0 || violations > 0 {
        Status::NotMet
    } else if cells.is_empty() || covered != cells {
        Status::Insufficient
    } else {
        Status::Met
    };
    Criterion {
        name: "correctness",
        rule: "an exact-source run of the corrected #923 matrix (#59 1c38ce2 and #1907 predicates) covers every shape and fault and passes every check, including that main equals a replay of the frozen workload; no #923 trial fails; no #922 run breaks a scheduler invariant".into(),
        observed: format!(
            "{}/{} shape-fault cells with corrected-predicate evidence; {failed} failed trials; {violations} invariant violations",
            covered.len(),
            cells.len()
        ),
        status,
    }
}

/// The staged recommendation the criteria give.
pub fn stages(criteria: &[Criterion]) -> Vec<Stage> {
    let met = |name: &str| {
        criteria
            .iter()
            .any(|c| c.name == name && c.status == Status::Met)
    };
    let all = criteria.iter().all(|c| c.status == Status::Met);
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

    use crate::matrix::{Pinned, Source, parse};
    use continuum_history::dataset::sha256;

    fn c(name: &'static str, met: bool) -> Criterion {
        Criterion {
            name,
            rule: String::new(),
            observed: String::new(),
            status: Status::of(met),
        }
    }

    const FAULTS: [(&str, u32); 2] = [("none", 11), ("restart", 13)];

    /// A matrix whose rows report `checks(fault)` checks, `passed` of them passing.
    fn run(source: Source, checks: impl Fn(u32) -> u32, passed: impl Fn(u32) -> u32) -> Matrix {
        let rows: String = FAULTS
            .iter()
            .map(|(fault, n)| {
                format!(
                    "| disjoint | {fault} | 12/12 | 800/2000 | 584/1284 | 0/0 | 0/709 | 492/722 | 482/711 | 20 (8) | 0 | passed 20 | 14 | 0 | {}/{} | 360.7 s | 225 / 311 |\n",
                    passed(checks(*n)),
                    checks(*n)
                )
            })
            .collect();
        let text = format!("- command: `x -- 923 12 2 10000`\n- source: test\n{rows}");
        let pinned = Pinned {
            file: "t",
            sha256: Box::leak(sha256(text.as_bytes()).into_boxed_str()),
            source,
        };
        parse(&pinned, text.as_bytes()).expect("parses")
    }

    const OLD: Source = Source::Historical {
        produced_by: "test",
    };
    const EXACT: Source = Source::Exact { commit: "test" };

    #[test]
    fn correctness_needs_exact_corrected_evidence_for_every_cell() {
        let full = |n| n;
        let old_count = |n| n - 1;
        assert_eq!(
            correctness(&[], &[run(EXACT, full, full)]).status,
            Status::Met
        );
        assert_eq!(
            correctness(&[], &[run(OLD, full, full)]).status,
            Status::Insufficient
        );
        assert_eq!(
            correctness(&[], &[run(EXACT, old_count, full)]).status,
            Status::Insufficient
        );
        assert_eq!(correctness(&[], &[]).status, Status::Insufficient);
    }

    #[test]
    fn any_failed_trial_is_not_met() {
        let full = |n| n;
        let one_short = |n| n - 1;
        let runs = [run(EXACT, full, full), run(OLD, full, one_short)];
        assert_eq!(correctness(&[], &runs).status, Status::NotMet);
    }

    #[test]
    fn insufficient_correctness_goes_nowhere() {
        let mut crit = vec![c("overhead", true)];
        crit.push(Criterion {
            status: Status::Insufficient,
            ..c("correctness", false)
        });
        assert_eq!(decisions(&stages(&crit)), [Decision::NoGo; 3]);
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
