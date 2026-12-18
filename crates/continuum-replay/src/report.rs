//! Replay report: deterministic outcome summary (`report.txt`) and a separate,
//! machine-dependent stage-timing summary (`timings.txt`).

use crate::plan::Case;
use crate::record::{Replay, TrialRecord};
use continuum_history::dataset::Dataset;
use continuum_history::metrics::{self, Measure, Metric};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

fn rank(sorted: &[u64], pct: usize) -> Option<u64> {
    let i = (pct * sorted.len()).div_ceil(100).max(1);
    sorted.get(i - 1).copied()
}

fn dist(mut v: Vec<u64>) -> String {
    v.sort_unstable();
    match (rank(&v, 50), rank(&v, 90), v.last()) {
        (Some(p50), Some(p90), Some(max)) => format!("n={} p50={p50} p90={p90} max={max}", v.len()),
        _ => "n=0".into(),
    }
}

fn count(trials: &[&TrialRecord], outcome: &str) -> usize {
    trials.iter().filter(|t| t.outcome == outcome).count()
}

fn text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
        None => "-".into(),
    }
}

/// The deterministic report for `replay` of `history`.
pub fn render(replay: &Replay, history: &Dataset) -> String {
    let m = &replay.manifest;
    let mut out = String::new();
    let w = &mut out;
    let _ = writeln!(
        w,
        "replay of {} (history manifest sha256 {})",
        text(m.get("history_dataset")),
        text(m.get("history_manifest_sha256"))
    );
    let _ = writeln!(
        w,
        "repository {}; mainline {}",
        text(m.get("repository")),
        text(m.get("mainline"))
    );
    let _ = writeln!(
        w,
        "strategy {} with {}; up to {} revisions per change; {} identical runs per trial",
        text(m.get("strategy")),
        text(m.get("git")),
        text(m.get("max_revisions")),
        text(m.get("runs"))
    );
    if let Some(Value::Object(files)) = m.get("files") {
        for (name, digest) in files {
            let _ = writeln!(w, "  {name} sha256 {}", text(Some(digest)));
        }
    }

    let located: BTreeSet<u64> = replay.changes.iter().map(|c| c.pr).collect();
    let _ = writeln!(
        w,
        "\ncohort {} PRs; replayed {}; not replayed {}",
        history.prs.len(),
        located.len(),
        replay.gaps.len()
    );
    let mut reasons: BTreeMap<&str, usize> = BTreeMap::new();
    for g in &replay.gaps {
        *reasons.entry(g.reason.as_str()).or_default() += 1;
    }
    for (why, n) in reasons {
        let _ = writeln!(w, "  not replayed ({why}): {n}");
    }
    let stacked = replay
        .changes
        .iter()
        .filter(|c| c.variant == "stacked")
        .count();
    let _ = writeln!(
        w,
        "published changes {} ({} single, {stacked} stacked); every change republished to the identical id",
        replay.changes.len(),
        replay.changes.len() - stacked
    );

    singles(w, replay, history);
    let _ = writeln!(
        w,
        "\nclosures by case (trials: applied / conflicted with the other member / with the mainline / missing_dependency / failed)"
    );
    for case in Case::ALL.into_iter().filter(|c| *c != Case::Single) {
        let ts: Vec<&TrialRecord> = replay.trials.iter().filter(|t| t.case == case).collect();
        let source = |s: &str| {
            ts.iter()
                .filter(|t| t.conflict_source.as_deref() == Some(s))
                .count()
        };
        let unsourced = count(&ts, "conflicted") - source("member") - source("mainline");
        let _ = writeln!(
            w,
            "  {:<19} {:>4}: {} / {} / {} / {} / {}",
            case.name(),
            ts.len(),
            count(&ts, "applied"),
            source("member"),
            source("mainline") + unsourced,
            count(&ts, "missing_dependency"),
            count(&ts, "failed"),
        );
    }
    out.push_str(LIMITS);
    out
}

fn singles(w: &mut String, replay: &Replay, history: &Dataset) {
    let ts: Vec<&TrialRecord> = replay
        .trials
        .iter()
        .filter(|t| t.case == Case::Single)
        .collect();
    let _ = writeln!(w, "\nsingle changes against successive mainline revisions");
    let _ = writeln!(
        w,
        "  trials {}: applied {}, conflicted {}, failed {}",
        ts.len(),
        count(&ts, "applied"),
        count(&ts, "conflicted"),
        count(&ts, "failed")
    );
    let mut by_pr: BTreeMap<u64, Vec<&TrialRecord>> = BTreeMap::new();
    for t in &ts {
        by_pr.entry(t.prs[0]).or_default().push(t);
    }
    let clean: BTreeSet<u64> = by_pr
        .iter()
        .filter(|(_, v)| v.iter().all(|t| t.outcome == "applied"))
        .map(|(p, _)| *p)
        .collect();
    let _ = writeln!(
        w,
        "  PRs clean at every sampled revision: {} of {}",
        clean.len(),
        by_pr.len()
    );
    let _ = writeln!(
        w,
        "  PRs needing focused resolution at some revision: {}",
        by_pr.len() - clean.len()
    );
    let _ = writeln!(
        w,
        "  mainline revisions from base to last pre-merge revision: {}",
        dist(
            by_pr
                .values()
                .map(|v| v[0].merge_index - v[0].base_index)
                .collect()
        )
    );
    let _ = writeln!(
        w,
        "  resolution paths in conflicted trials: {}",
        dist(
            ts.iter()
                .filter(|t| t.outcome == "conflicted")
                .filter_map(|t| t.resolution_paths)
                .collect()
        )
    );
    let first_conflict: Vec<u64> = by_pr
        .values()
        .filter_map(|v| {
            v.iter()
                .find(|t| t.outcome == "conflicted")
                .map(|t| t.index - t.base_index)
        })
        .collect();
    let _ = writeln!(
        w,
        "  revisions from base to first conflict: {}",
        dist(first_conflict)
    );
    let last: Vec<&&TrialRecord> = ts.iter().filter(|t| t.index == t.merge_index).collect();
    let reproduced = last
        .iter()
        .filter(|t| t.reproduces_merge == Some(true))
        .count();
    let differs = last
        .iter()
        .filter(|t| t.reproduces_merge == Some(false))
        .count();
    let applied = last.iter().filter(|t| t.outcome == "applied").count();
    let _ = writeln!(
        w,
        "  at the last pre-merge revision: applied {applied}, conflicted {} (Git's textual merge integrated these)",
        last.len() - applied
    );
    let _ = writeln!(
        w,
        "    applied candidate equals the historical merge tree: {reproduced}; differs: {differs}; not comparable (batched merge): {}",
        applied - reproduced - differs
    );
    let later = ts.iter().filter(|t| t.head_after_revision).count();
    let _ = writeln!(
        w,
        "  trials whose change head was committed after the revision (counterfactual): {later} of {}",
        ts.len()
    );
    let off = replay
        .changes
        .iter()
        .filter(|c| c.variant == "single" && !c.base_on_mainline)
        .count();
    let _ = writeln!(
        w,
        "  single changes whose merge base is off the first-parent mainline: {off} (replayed from the first mainline revision containing it)"
    );
    rework(w, history, &by_pr, &clean);
}

/// Directly observed history, after each PR's decision instant: outcomes, not inputs.
fn rework(
    w: &mut String,
    history: &Dataset,
    by_pr: &BTreeMap<u64, Vec<&TrialRecord>>,
    clean: &BTreeSet<u64>,
) {
    let _ = writeln!(
        w,
        "\nobserved history for the same PRs (outcomes from continuum-history, not replay inputs)"
    );
    let _ = writeln!(
        w,
        "  {:<34} {:>9} {:>14}",
        "", "replay clean", "replay conflict"
    );
    for (label, metric) in [
        ("head rewritten (force push)", Metric::HeadRewrites),
        ("ejected from merge queue", Metric::QueueEjections),
    ] {
        let mut cells = [[0usize; 2]; 2];
        for pr in &history.prs {
            if !by_pr.contains_key(&pr.number) {
                continue;
            }
            let ms = metrics::pr(pr, &[], i64::MIN);
            let Some(Measure::Value(v)) = ms.iter().find(|(k, _)| *k == metric).map(|(_, m)| *m)
            else {
                continue;
            };
            cells[usize::from(v > 0)][usize::from(!clean.contains(&pr.number))] += 1;
        }
        let _ = writeln!(
            w,
            "  {:<34} {:>9} {:>14}",
            format!("{label}: yes"),
            cells[1][0],
            cells[1][1]
        );
        let _ = writeln!(
            w,
            "  {:<34} {:>9} {:>14}",
            format!("{label}: no"),
            cells[0][0],
            cells[0][1]
        );
    }
}

const LIMITS: &str = "
limits
  - Application is exact and path-level (continuum-worktree): a path both the change and
    the mainline touched is a conflict, even where Git's textual merge succeeded.
  - Validation was not run; historical CI conclusions are outcomes in continuum-history.
  - Each change is the PR's final integrated head; earlier heads are not replayed. Trials at
    revisions before that head's committer time are counterfactual and flagged.
  - No CI run is a replay input: a run or attempt updated after a decision instant is an
    outcome (Rusty Mill #2036 is the negative control).
  - Pairs are adjacent merges in flight together; interface is a Cargo.toml heuristic.
  - Observed history is descriptive: no causal, speedup or cost claim. Compare replays only
    with the same strategy, Git version, sampling and history dataset.
";

/// Stage timings with the environment they were measured in.
pub fn render_timings(replay: &Replay, environment: &str) -> String {
    let mut out = format!("stage timings (microseconds), environment: {environment}\n");
    let case_of: BTreeMap<&str, Case> = replay
        .trials
        .iter()
        .map(|t| (t.subject.as_str(), t.case))
        .collect();
    for case in Case::ALL {
        let rows: Vec<_> = replay
            .timings
            .iter()
            .filter(|t| case_of.get(t.subject.as_str()) == Some(&case))
            .collect();
        let _ = writeln!(
            out,
            "  {:<19} resolve {}",
            case.name(),
            dist(rows.iter().map(|t| t.resolve_us).collect())
        );
        let _ = writeln!(
            out,
            "  {:<19} apply   {}",
            "",
            dist(rows.iter().map(|t| t.apply_us).collect())
        );
    }
    out.push_str("Single-machine wall times; not a performance claim.\n");
    out
}
