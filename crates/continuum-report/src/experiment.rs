//! The #922 holdout, summarized per condition and arm. A deterministic
//! simulation of the #920 scheduler: every figure is estimated. Pure.

use crate::stats::rank;
use continuum_experiment::protocol::{Arm, Verdict};
use continuum_experiment::run::{Condition, Experiment};

/// One arm in one condition, pooled over its holdout workloads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArmResult {
    pub condition: Condition,
    pub arm: Arm,
    pub workloads: usize,
    /// Pooled latency percentiles, ms.
    pub p50: u64,
    pub p95: u64,
    /// Lowest and highest per-workload p50, ms: the spread across seeds.
    pub p50_range: (u64, u64),
    pub max_wait: u64,
    pub wasted: u64,
    pub useful: u64,
    pub violations: usize,
    /// `None` for the baseline arm.
    pub verdict: Option<Verdict>,
    pub wins: Option<(usize, usize)>,
}

/// Every condition and arm, in the experiment's own order.
pub fn summarize(e: &Experiment) -> Vec<ArmResult> {
    e.holdout
        .iter()
        .map(|((cond, arm), runs)| {
            let mut pooled: Vec<u64> = runs
                .iter()
                .flat_map(|r| r.outcome.latency.values().copied())
                .collect();
            pooled.sort_unstable();
            let p50s = runs.iter().map(|r| r.measures.p50);
            let eval = e.evaluations.get(&(*cond, *arm));
            ArmResult {
                condition: *cond,
                arm: *arm,
                workloads: runs.len(),
                p50: rank(&pooled, 50).unwrap_or(0),
                p95: rank(&pooled, 95).unwrap_or(0),
                p50_range: (p50s.clone().min().unwrap_or(0), p50s.max().unwrap_or(0)),
                max_wait: runs.iter().map(|r| r.measures.max_wait).max().unwrap_or(0),
                wasted: runs.iter().map(|r| r.measures.wasted).sum(),
                useful: runs.iter().map(|r| r.measures.useful).sum(),
                violations: runs.iter().map(|r| r.measures.violations.len()).sum(),
                verdict: eval.map(|v| v.verdict.clone()),
                wins: eval.map(|v| (v.wins, v.of)),
            }
        })
        .collect()
}

/// Each treatment's verdict over every condition.
pub fn overall(arms: &[ArmResult], arm: Arm) -> Verdict {
    let v: Vec<Verdict> = arms
        .iter()
        .filter(|a| a.arm == arm)
        .filter_map(|a| a.verdict.clone())
        .collect();
    Verdict::overall(&v)
}
