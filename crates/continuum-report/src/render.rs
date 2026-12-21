//! The plain-text report. Identical inputs give identical bytes.

use crate::baseline::{Baseline, Column};
use crate::experiment::{self, ArmResult};
use crate::matrix::{Matrix, Source, Trial};
use crate::stats::{self, Estimate};
use crate::verdict::{self, PRECONDITIONS};
use crate::{Report, SCHEMA};
use continuum_bench::frozen::{HISTORY_DATASET, HISTORY_MANIFEST_SHA256};
use continuum_experiment::protocol::{Arm, pct, secs};
use continuum_history::metrics::Metric;
use std::fmt::Write as _;

/// Limits every reader must weigh; the measured overhead is printed beside them.
pub const LIMITS: [&str; 8] = [
    "No causal claim: the matrix workload resamples the cohort's sizes, costs and arrivals; it is not the cohort's PRs, and host, scale and policy all differ from GitHub's.",
    "No claim that Converge can replace Git or the merge queue: Git stays the source authority and every stage keeps the merge queue as the rollback path.",
    "Fixed host overhead (about 0.3 s per validation prepare and per promotion) is not time-compressed in the matrix, so compressed latencies overstate it; the slowest scale run shows it least.",
    "Each matrix cell is one run on one 4-CPU cloud host; fault rows differ within run-to-run spread, and no interval is given for them.",
    "The #922 simulation has no contention model and only validation jobs; its figures are estimates of the scheduler, not of a live system.",
    "Compute cost is runner and slot time only: CPU, memory and money are recorded by neither the cohort nor the matrix.",
    "Post-merge regressions are not recorded by the GitHub sources; the matrix checks content and history, not semantic correctness.",
    "Both cohorts are merged PRs over one week; the nine #919 declared confounders apply to every pairing.",
];

pub fn render(r: &Report) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "M5 comparison and staged rollout ({SCHEMA}), Mill Board #924"
    );
    let _ = writeln!(
        out,
        "Sections 1 and 2 are deterministic (pinned inputs, identical bytes). Section 3 is observed experimental results from pinned files."
    );
    baseline(&mut out, &r.baseline);
    experiment(&mut out, &r.arms);
    for m in &r.matrices {
        matrix(&mut out, m);
    }
    decision(&mut out, r);
    out
}

fn est(e: &Estimate) -> String {
    format!("{} s [95% {}..{}]", e.value, e.low, e.high)
}

fn col(b: &Baseline, m: Metric) -> Column {
    b.columns.get(&m).cloned().unwrap_or_default()
}

fn p(c: &Column, pct: usize) -> String {
    let mut v = c.values.clone();
    v.sort_unstable();
    stats::rank(&v, pct).map_or("-".into(), |x| x.to_string())
}

fn baseline(out: &mut String, b: &Baseline) {
    let _ = writeln!(
        out,
        "\n== 1 deterministic, observed: GitHub merge queue (#919 frozen baseline)"
    );
    let _ = writeln!(
        out,
        "cohort history:{HISTORY_DATASET} manifest sha256 {HISTORY_MANIFEST_SHA256}: {} merged PRs over {} h",
        b.merged, b.window_hours
    );
    let _ = writeln!(
        out,
        "  integration latency (first queue entry to merge): p50 {}, p95 {}, max {} s",
        est(&b.latency_p50),
        est(&b.latency_p95),
        b.latency_max
    );
    let _ = writeln!(
        out,
        "  validated integrations per hour: {:.2} mean over the window (arrival-bound), {} in the busiest hour",
        b.merged as f64 / b.window_hours.max(1) as f64,
        b.busiest_hour
    );
    let anchors = col(b, Metric::QueueAnchorRuns);
    let reruns = col(b, Metric::PrCiReruns);
    let _ = writeln!(
        out,
        "  redundant work: {:.2} queue anchor runs beyond the first per PR ({} PRs had any); {} CI re-runs; {} PRs without run data",
        b.extra_anchor_runs_per_pr,
        anchors.values.iter().filter(|v| **v > 1).count(),
        reruns.sum(),
        anchors.without
    );
    let exec = col(b, Metric::CiExecution);
    let _ = writeln!(
        out,
        "  compute: {} runner-seconds of CI execution over {} runs (p50 {} s per run; {} later attempts untimed); money not recorded",
        exec.sum(),
        exec.values.len(),
        p(&exec, 50),
        exec.without
    );
    let rewrites = col(b, Metric::HeadRewrites);
    let after = col(b, Metric::CommitsAfterReview);
    let eject = col(b, Metric::QueueEjections);
    let _ = writeln!(
        out,
        "  rework, observed: head rewrites in {} PRs; commits after review in {} PRs (p90 {}); {} queue ejections in {} PRs",
        rewrites.positive(),
        after.positive(),
        p(&after, 90),
        eject.sum(),
        eject.positive()
    );
    if let Some(d) = &b.resolution_paths {
        let v = |x: Option<i64>| x.map_or("-".into(), |x| x.to_string());
        let _ = writeln!(
            out,
            "  rework, estimated (replay exact-path, last pre-merge revision): resolution paths p50 {}, p90 {}, max {}",
            v(d.p50),
            v(d.p90),
            v(d.max)
        );
    }
    let failed = col(b, Metric::FailedQueueAnchorRuns);
    let _ = writeln!(
        out,
        "  regressions caught by the queue: {} failed anchor runs in {} PRs; post-merge regressions not recorded by source",
        failed.sum(),
        failed.positive()
    );
    let wait = col(b, Metric::FinalQueueWait);
    let _ = writeln!(
        out,
        "  fairness: latency p95/p50 {:.1}; final queue wait p50 {} s, p95 {} s",
        b.latency_p95.value as f64 / b.latency_p50.value.max(1) as f64,
        p(&wait, 50),
        p(&wait, 95)
    );
    let _ = writeln!(
        out,
        "  intervals: percentile bootstrap, {} resamples, seed {}",
        stats::RESAMPLES,
        stats::SEED
    );
}

fn experiment(out: &mut String, arms: &[ArmResult]) {
    let _ = writeln!(
        out,
        "\n== 2 deterministic, estimated: policy simulation (#922 holdout over the #920 scheduler)"
    );
    let _ = writeln!(
        out,
        "  {:<15} {:<16} {:>3} {:>7} {:>7} {:>13} {:>8} {:>6} {:>3}  verdict",
        "condition", "arm", "n", "p50 s", "p95 s", "p50 range s", "maxwait", "waste", "inv"
    );
    for a in arms {
        let verdict = match (&a.verdict, a.wins) {
            (Some(v), Some((w, of))) => format!("{} ({w}/{of})", v.name()),
            _ => "reference".into(),
        };
        let _ = writeln!(
            out,
            "  {:<15} {:<16} {:>3} {:>7} {:>7} {:>13} {:>8} {:>6} {:>3}  {verdict}",
            a.condition.to_string(),
            a.arm.name(),
            a.workloads,
            secs(a.p50),
            secs(a.p95),
            format!("{}..{}", secs(a.p50_range.0), secs(a.p50_range.1)),
            secs(a.max_wait),
            pct(a.wasted, a.useful),
            a.violations
        );
    }
    for arm in Arm::TREATMENTS {
        let _ = writeln!(
            out,
            "  overall {}: {}",
            arm.name(),
            experiment::overall(arms, arm).name()
        );
    }
    let _ = writeln!(
        out,
        "  baseline retained unless a treatment is a candidate; cost-oracle knows exact costs and is a bound, not a policy"
    );
}

fn matrix(out: &mut String, m: &Matrix) {
    let _ = writeln!(
        out,
        "\n== 3 experimental, observed: scale, failure and recovery matrix (#923), {} us per workload s",
        m.us_per_s
    );
    let _ = writeln!(out, "file {} sha256 {}", m.file, m.sha256);
    let source = match m.source {
        Source::Historical { produced_by } => {
            format!("historical timings only, not correctness evidence ({produced_by})")
        }
        Source::Exact { commit } => format!("exact source {commit}"),
    };
    let _ = writeln!(out, "source {source}");
    let _ = writeln!(out, "command {}", m.command);
    let _ = writeln!(
        out,
        "  {:<11} {:<17} {:>5} {:>13} {:>9} {:>6} {:>4} {:>4} {:>7} {:>5} {:>7} {:>9}",
        "shape",
        "fault",
        "int",
        "lat p50/p95",
        "est",
        "red/ch",
        "reb",
        "util",
        "maxwait",
        "ok",
        "int/h",
        "ms prep/pro"
    );
    for t in &m.trials {
        let _ = writeln!(
            out,
            "  {:<11} {:<17} {:>5} {:>13} {:>9} {:>6.2} {:>4} {:>3}% {:>7} {:>5} {:>7.2} {:>5}/{}",
            t.shape,
            t.fault,
            format!("{}/{}", t.integrated.0, t.integrated.1),
            format!("{}/{}", t.latency.0, t.latency.1),
            format!("{}/{}", t.latency_est.0, t.latency_est.1),
            t.redundant_per_change(),
            t.rebases,
            t.util_pct,
            t.max_wait,
            format!("{}/{}", t.correct.0, t.correct.1),
            t.per_hour(m.us_per_s),
            t.prepare_ms,
            t.promote_ms
        );
    }
    let spread = |f: fn(&Trial) -> u32| {
        let mut v: Vec<u32> = m.trials.iter().map(f).collect();
        v.sort_unstable();
        let at = |pct| stats::rank(&v, pct).unwrap_or(0);
        let workload_s = f64::from(at(50)) * 1000.0 / m.us_per_s as f64;
        format!(
            "p50 {} ms ({}..{}), {workload_s:.0} workload s",
            at(50),
            at(0),
            at(100)
        )
    };
    let _ = writeln!(
        out,
        "  host overhead, not time-compressed: prepare {} per validation; promote {} per integration",
        spread(|t| t.prepare_ms),
        spread(|t| t.promote_ms)
    );
    let _ = writeln!(
        out,
        "  each cell is one run of {} changes, so p95 is the largest value; int/h is integrations per workload hour over the makespan",
        m.trials.first().map_or(0, |t| t.integrated.1)
    );
}

fn decision(out: &mut String, r: &Report) {
    let scale = verdict::least_compressed(&r.matrices).map_or(0, |m| m.us_per_s);
    let _ = writeln!(
        out,
        "\n== 4 criteria (matrix timings from the {scale} us run)"
    );
    for c in &r.criteria {
        let _ = writeln!(out, "  {:<12} {}: {}", c.status.name(), c.name, c.rule);
        let _ = writeln!(out, "          observed: {}", c.observed);
    }
    let _ = writeln!(out, "\n== 5 recommendation");
    for s in &r.stages {
        let _ = writeln!(out, "  {:<5} {}: {}", s.decision.name(), s.name, s.scope);
        let _ = writeln!(out, "        needs: {}", s.needs.join("; "));
    }
    let _ = writeln!(
        out,
        "  preconditions for stage 2, not shown by any offline data:"
    );
    for p in PRECONDITIONS {
        let _ = writeln!(out, "    - {p}");
    }
    let _ = writeln!(out, "\n== 6 limits");
    for l in LIMITS {
        let _ = writeln!(out, "  - {l}");
    }
    let _ = writeln!(
        out,
        "\nA recommendation for a person to decide on. It authorizes nothing."
    );
}
