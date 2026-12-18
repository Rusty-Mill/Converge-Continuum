//! Aggregation and the plain-text report. Pure and deterministic.

use crate::dataset::Dataset;
use crate::metrics::{self, Gap, Measure, Metric, Unit};
use crate::model::Run;
use crate::time;
use std::collections::BTreeMap;
use std::fmt::Write as _;

/// Distribution of one metric over a population, with its gaps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Summary {
    pub metric: Metric,
    /// Records with a value.
    pub n: usize,
    pub not_applicable: usize,
    pub missing: BTreeMap<Gap, usize>,
    /// Nearest-rank percentiles and range over the `n` values; `None` when `n == 0`.
    pub p50: Option<i64>,
    pub p90: Option<i64>,
    pub min: Option<i64>,
    pub max: Option<i64>,
}

/// Summarizes `measures` of `metric`.
pub fn summarize(metric: Metric, measures: impl IntoIterator<Item = Measure>) -> Summary {
    let mut values = Vec::new();
    let mut not_applicable = 0;
    let mut missing = BTreeMap::new();
    for m in measures {
        match m {
            Measure::Value(v) => values.push(v),
            Measure::NotApplicable => not_applicable += 1,
            Measure::Missing(gap) => *missing.entry(gap).or_insert(0) += 1,
        }
    }
    values.sort_unstable();
    Summary {
        metric,
        n: values.len(),
        not_applicable,
        missing,
        p50: rank(&values, 50),
        p90: rank(&values, 90),
        min: values.first().copied(),
        max: values.last().copied(),
    }
}

/// Nearest-rank percentile: the smallest value with at least `pct`% of values at or below it.
fn rank(sorted: &[i64], pct: usize) -> Option<i64> {
    let i = (pct * sorted.len()).div_ceil(100).max(1);
    sorted.get(i - 1).copied()
}

/// Per-PR and per-run summaries, in [`Metric`] order.
pub fn summaries(data: &Dataset) -> Vec<Summary> {
    let mut by_pr: BTreeMap<u64, Vec<&Run>> = BTreeMap::new();
    for r in &data.runs {
        by_pr.entry(r.pr).or_default().push(r);
    }
    let start = data.manifest.run_window_start;
    let mut columns: BTreeMap<Metric, Vec<Measure>> = BTreeMap::new();
    let pr_rows = data.prs.iter().map(|p| {
        let runs = by_pr.get(&p.number).map_or(&[][..], Vec::as_slice);
        metrics::pr(p, runs, start)
    });
    for (metric, measure) in pr_rows.chain(data.runs.iter().map(metrics::run)).flatten() {
        columns.entry(metric).or_default().push(measure);
    }
    columns
        .into_iter()
        .map(|(metric, ms)| summarize(metric, ms))
        .collect()
}

/// What the historical GitHub sources cannot show; reported, never estimated.
pub const UNAVAILABLE: [&str; 6] = [
    "cause of each head rewrite or ejection (mainline movement vs. rework vs. failure)",
    "timing of earlier attempts of re-run workflow runs",
    "job-level runner queue, CPU, memory, cache and cost",
    "force-pushed commits (the timeline lists the final head only)",
    "correctness and post-merge regressions",
    "PRs closed without merging (the cohort is merged PRs only)",
];

/// The report text for `data`. Identical datasets give identical bytes.
pub fn render(data: &Dataset) -> String {
    let m = &data.manifest;
    let mut out = String::new();
    let _ = writeln!(out, "dataset {} ({})", m.dataset, crate::dataset::SCHEMA);
    let _ = writeln!(out, "source github-rest {} base {}", m.repo, m.base);
    let _ = writeln!(
        out,
        "cohort merged in [{}, {}); runs created from {}",
        time::format(m.window_start),
        time::format(m.cutoff),
        time::format(m.run_window_start)
    );
    let _ = writeln!(
        out,
        "captured {}; {} pages pinned",
        time::format(m.captured_at),
        m.pages.len()
    );
    for (file, digest) in &m.files {
        let _ = writeln!(out, "  {file} sha256 {digest}");
    }
    let _ = writeln!(
        out,
        "prs {} (search counted {}); runs {}",
        data.prs.len(),
        m.search_total,
        data.runs.len()
    );
    for (why, n) in &m.unlinked_runs {
        let _ = writeln!(out, "  runs not linked ({why}): {n}");
    }
    let _ = writeln!(
        out,
        "\nmetric                   unit  n    n/a  missing                p50       p90       min       max"
    );
    for s in summaries(data) {
        let _ = writeln!(
            out,
            "{:<24} {:<5} {:<4} {:<4} {:<22} {:<9} {:<9} {:<9} {}",
            s.metric.name(),
            unit(s.metric.unit()),
            s.n,
            s.not_applicable,
            missing(&s.missing),
            value(s.metric.unit(), s.p50),
            value(s.metric.unit(), s.p90),
            value(s.metric.unit(), s.min),
            value(s.metric.unit(), s.max),
        );
    }
    out.push_str("\nunavailable from this source:\n");
    for item in UNAVAILABLE {
        let _ = writeln!(out, "  - {item}");
    }
    out.push_str(
        "\nDescriptive only: no speedup, cost or causal claim. Compare datasets only\n\
         under equivalent policy, CI configuration and cohort selection.\n",
    );
    out
}

fn unit(u: Unit) -> &'static str {
    match u {
        Unit::Seconds => "time",
        Unit::Count => "count",
    }
}

fn missing(gaps: &BTreeMap<Gap, usize>) -> String {
    if gaps.is_empty() {
        return "0".into();
    }
    gaps.iter()
        .map(|(g, n)| format!("{}={n}", g.label()))
        .collect::<Vec<_>>()
        .join(",")
}

fn value(u: Unit, v: Option<i64>) -> String {
    match (u, v) {
        (_, None) => "-".into(),
        (Unit::Count, Some(v)) => v.to_string(),
        (Unit::Seconds, Some(s)) => duration(s),
    }
}

/// `1d02h03m`, `2h03m04s` or `3m04s`: whole seconds, largest units first.
fn duration(s: i64) -> String {
    let (d, h, m, s) = (s / 86_400, s / 3600 % 24, s / 60 % 60, s % 60);
    match (d, h) {
        (0, 0) => format!("{m}m{s:02}s"),
        (0, _) => format!("{h}h{m:02}m{s:02}s"),
        _ => format!("{d}d{h:02}h{m:02}m"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_rank() {
        let v: Vec<i64> = (1..=10).collect();
        assert_eq!((rank(&v, 50), rank(&v, 90)), (Some(5), Some(9)));
        assert_eq!((rank(&[7], 50), rank(&[7], 90)), (Some(7), Some(7)));
        assert_eq!(rank(&[], 50), None);
    }

    #[test]
    fn durations() {
        assert_eq!(duration(0), "0m00s");
        assert_eq!(duration(3_723), "1h02m03s");
        assert_eq!(duration(90_061), "1d01h01m");
    }
}
