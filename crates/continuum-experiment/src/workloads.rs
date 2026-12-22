//! The jobs each trial condition runs: #919 matched synthetic workloads, and
//! the #991 cohort's own merge-queue arrivals. Pure over the frozen baseline.

use crate::sim::Job;
use continuum_bench::frozen::Frozen;
use continuum_bench::workload::{self, Empirical, Spec, Workload};
use continuum_history::metrics::{self, Measure, Metric};
use continuum_history::model::{Kind, Pr, Run, Trigger};
use continuum_history::time::Ts;
use continuum_replay::plan::Case;
use continuum_scheduler::Priority;
use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU32;

/// Changes in each synthetic workload.
pub const CHANGES: u32 = 48;
/// Hot paths every change of an overlapping workload shares.
pub const SHARED_PATHS: u32 = 2;

/// The workload `seed` yields, pinned by its digest.
pub struct Synthetic {
    pub seed: u64,
    pub digest: String,
    pub disjoint: Workload,
    pub overlapping: Workload,
}

/// Generates the #919 matched pair for `seed`.
pub fn synthetic(seed: u64, empirical: &Empirical) -> Synthetic {
    let spec = Spec {
        seed,
        changes: NonZeroU32::MIN.saturating_add(CHANGES - 1),
        shared_paths: NonZeroU32::MIN.saturating_add(SHARED_PATHS - 1),
    };
    let m = workload::generate(&spec, empirical);
    Synthetic {
        seed,
        digest: m.digest(),
        disjoint: m.disjoint,
        overlapping: m.overlapping,
    }
}

fn seconds_to_ms(s: i64, compression: u64) -> u64 {
    u64::try_from(s).unwrap_or(0).saturating_mul(1000) / compression.max(1)
}

/// Jobs of one synthetic workload, arrivals divided by `compression`.
pub fn synthetic_jobs(w: &Workload, compression: u64) -> Vec<Job> {
    w.changes
        .iter()
        .map(|c| Job {
            index: c.index,
            arrival_ms: seconds_to_ms(c.arrival_s, compression),
            cost_ms: seconds_to_ms(c.gate_cost_s, 1),
            keys: c.paths.iter().cloned().collect(),
            footprint: c.paths.len() as u64,
            priority: Priority(0),
        })
        .collect()
}

/// Where a historical job came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Origin {
    pub pr: u64,
    /// Final merge-queue entry: the instant the job arrives.
    pub entered: Ts,
    /// When the run its cost was read from ended: the cost is unknown before.
    pub gate_ended: Ts,
}

/// The historical cohort as jobs, and the PRs left out with their reason.
pub struct Historical {
    pub jobs: Vec<Job>,
    /// The origin of each job, in job order.
    pub origins: Vec<Origin>,
    /// PR number to the reason it is not a job.
    pub excluded: BTreeMap<u64, &'static str>,
    /// Overlapping pairs the replay recorded, as overlap keys.
    pub overlap_pairs: usize,
}

fn final_enqueue(pr: &Pr) -> Option<i64> {
    let merged = pr.merged_at?;
    pr.events
        .iter()
        .filter(|e| e.kind == Kind::Enqueued)
        .filter_map(|e| e.at)
        .filter(|at| *at <= merged)
        .max()
}

/// First-attempt execution time of `run`, seconds.
pub(crate) fn execution(run: &Run) -> Option<i64> {
    metrics::run(run)
        .into_iter()
        .find_map(|(m, v)| match (m, v) {
            (Metric::CiExecution, Measure::Value(s)) => Some(s),
            _ => None,
        })
}

/// Merge-gate cost of `pr`'s final queue entry: the longest first-attempt
/// execution of the merge-group runs anchored on it that started after entry,
/// and when that run ended.
fn gate_cost(frozen: &Frozen, pr: u64, entered: Ts) -> Option<(i64, Ts)> {
    frozen
        .history
        .runs
        .iter()
        .filter(|r| r.trigger == Trigger::MergeGroup && r.pr == pr)
        .filter(|r| r.created_at.is_some_and(|t| t >= entered))
        .filter_map(|r| Some((execution(r)?, r.updated_at?)))
        .max()
}

/// The cohort's merged PRs: arrival = final merge-queue entry (relative to the
/// first), cost = [`gate_cost`], footprint = the replayed single change's
/// paths, keys = one token per overlapping pair the replay recorded.
pub fn historical(frozen: &Frozen, compression: u64) -> Historical {
    let footprints: BTreeMap<u64, u64> = frozen
        .replay
        .changes
        .iter()
        .filter(|c| c.variant == Case::Single.name())
        .map(|c| (c.pr, c.paths))
        .collect();
    let mut keys: BTreeMap<u64, BTreeSet<String>> = BTreeMap::new();
    let mut pairs = BTreeSet::new();
    for t in frozen
        .replay
        .trials
        .iter()
        .filter(|t| t.case == Case::Overlapping)
    {
        if let [a, b] = t.prs[..] {
            let (a, b) = (a.min(b), a.max(b));
            if pairs.insert((a, b)) {
                let token = format!("overlap/{a}-{b}");
                keys.entry(a).or_default().insert(token.clone());
                keys.entry(b).or_default().insert(token);
            }
        }
    }
    let mut excluded = BTreeMap::new();
    let mut rows = Vec::new();
    for pr in &frozen.history.prs {
        let Some(entered) = final_enqueue(pr) else {
            excluded.insert(pr.number, "no merge-queue entry before merge");
            continue;
        };
        let Some((cost, gate_ended)) = gate_cost(frozen, pr.number, entered) else {
            excluded.insert(pr.number, "no first-attempt merge-group run");
            continue;
        };
        let Some(footprint) = footprints.get(&pr.number).copied() else {
            excluded.insert(pr.number, "no replayed footprint");
            continue;
        };
        rows.push((entered, pr.number, cost, footprint, gate_ended));
    }
    rows.sort_unstable();
    let first = rows.first().map_or(0, |r| r.0);
    let jobs = rows
        .iter()
        .zip(0u32..)
        .map(|(&(entered, number, cost, footprint, _), index)| Job {
            index,
            arrival_ms: seconds_to_ms(entered - first, compression),
            cost_ms: seconds_to_ms(cost, 1),
            keys: keys.get(&number).cloned().unwrap_or_default(),
            footprint,
            priority: Priority(0),
        })
        .collect();
    let origins = rows
        .iter()
        .map(|&(entered, pr, _, _, gate_ended)| Origin {
            pr,
            entered,
            gate_ended,
        })
        .collect();
    Historical {
        jobs,
        origins,
        excluded,
        overlap_pairs: pairs.len(),
    }
}

/// Quartile cut points (nearest rank p25, p50, p75) of `values`.
pub fn quartiles(mut values: Vec<i64>) -> [i64; 3] {
    values.sort_unstable();
    let at = |pct: usize| {
        let i = (pct * values.len()).div_ceil(100).max(1);
        values.get(i - 1).copied().unwrap_or(0)
    };
    [at(25), at(50), at(75)]
}

/// Observed merge-gate costs (s) of the cohort, as #919 resamples them.
pub fn observed_gate_costs(frozen: &Frozen) -> Vec<i64> {
    frozen
        .history
        .runs
        .iter()
        .filter(|r| r.trigger == Trigger::MergeGroup)
        .filter_map(execution)
        .collect()
}

/// Observed single-change footprints (paths) of the replay.
pub fn observed_footprints(frozen: &Frozen) -> Vec<i64> {
    frozen
        .replay
        .changes
        .iter()
        .filter(|c| c.variant == Case::Single.name())
        .map(|c| i64::try_from(c.paths).unwrap_or(i64::MAX))
        .collect()
}
