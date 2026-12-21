//! The GitHub merge-queue baseline: the #991 cohort the #919 frozen baseline
//! pins, read per record so p95 and intervals can be given. Observed values
//! only, except the replay's resolution-path estimate. Pure.

use crate::stats::{self, Estimate};
use continuum_bench::compare::Distribution;
use continuum_bench::frozen::{ESTIMATED_RESOLUTION, Frozen};
use continuum_bench::rng::SplitMix64;
use continuum_history::metrics::{self, Measure, Metric};
use continuum_history::model::Run;
use std::collections::BTreeMap;

/// Values of one metric over the cohort, with how many records had none.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Column {
    pub values: Vec<i64>,
    pub without: usize,
}

impl Column {
    pub fn sum(&self) -> i64 {
        self.values.iter().sum()
    }

    /// Records with a value above zero.
    pub fn positive(&self) -> usize {
        self.values.iter().filter(|v| **v > 0).count()
    }
}

/// The baseline figures the report quotes.
#[derive(Clone, Debug, PartialEq)]
pub struct Baseline {
    pub merged: usize,
    pub window_hours: i64,
    /// Most merges in any clock hour of the window.
    pub busiest_hour: usize,
    pub latency_p50: Estimate,
    pub latency_p95: Estimate,
    pub latency_max: i64,
    /// Queue anchor runs beyond each PR's first, per merged PR.
    pub extra_anchor_runs_per_pr: f64,
    pub columns: BTreeMap<Metric, Column>,
    /// The replay's estimated rework, as `Frozen::series` holds it.
    pub resolution_paths: Option<Distribution>,
}

/// Every per-PR and per-run metric of the cohort, by metric.
pub fn columns(frozen: &Frozen) -> BTreeMap<Metric, Column> {
    let data = &frozen.history;
    let mut by_pr: BTreeMap<u64, Vec<&Run>> = BTreeMap::new();
    for r in &data.runs {
        by_pr.entry(r.pr).or_default().push(r);
    }
    let start = data.manifest.run_window_start;
    let pr_rows = data.prs.iter().map(|p| {
        let runs = by_pr.get(&p.number).map_or(&[][..], Vec::as_slice);
        metrics::pr(p, runs, start)
    });
    let mut out: BTreeMap<Metric, Column> = BTreeMap::new();
    for (metric, measure) in pr_rows.chain(data.runs.iter().map(metrics::run)).flatten() {
        let col = out.entry(metric).or_default();
        match measure {
            Measure::Value(v) => col.values.push(v),
            Measure::NotApplicable | Measure::Missing(_) => col.without += 1,
        }
    }
    out
}

/// Builds the baseline figures; `None` when the cohort has no latency values.
pub fn build(frozen: &Frozen) -> Option<Baseline> {
    let m = &frozen.history.manifest;
    let columns = columns(frozen);
    let latency = &columns.get(&Metric::IntegrationLatency)?.values;
    let mut rng = SplitMix64::new(stats::SEED);
    let latency_p50 = stats::bootstrap(latency, 50, &mut rng)?;
    let latency_p95 = stats::bootstrap(latency, 95, &mut rng)?;
    let merges: Vec<i64> = frozen
        .history
        .prs
        .iter()
        .filter_map(|p| p.merged_at)
        .collect();
    let mut per_hour: BTreeMap<i64, usize> = BTreeMap::new();
    for t in &merges {
        *per_hour.entry(t.div_euclid(3600)).or_insert(0) += 1;
    }
    let resolution_paths = frozen
        .series()
        .metrics
        .into_iter()
        .find(|(id, _)| id.name == ESTIMATED_RESOLUTION)
        .map(|(_, d)| d);
    let anchors = columns.get(&Metric::QueueAnchorRuns)?;
    let extra: i64 = anchors.values.iter().map(|v| (v - 1).max(0)).sum();
    let extra_anchor_runs_per_pr = extra as f64 / merges.len().max(1) as f64;
    Some(Baseline {
        merged: merges.len(),
        window_hours: (m.cutoff - m.window_start) / 3600,
        busiest_hour: per_hour.values().copied().max().unwrap_or(0),
        latency_p50,
        latency_p95,
        latency_max: latency.iter().copied().max()?,
        extra_anchor_runs_per_pr,
        columns,
        resolution_paths,
    })
}
