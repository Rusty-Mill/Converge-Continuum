//! Summarize shadow records beside the M5 comparison. Pure: the same records
//! and pinned M5 inputs give the same bytes.

use crate::record::{Decision, Fit, Record};
use continuum_report::Report as M5;
use continuum_report::stats::rank;
use continuum_report::verdict::{OVERHEAD_FACTOR, REDUNDANT_PER_CHANGE};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

/// Integration latency of `jobs` (arrival, cost) served one at a time in
/// arrival order, each validated on the tip the previous one left. This is
/// the M5 matrix's serial policy, with measured costs.
pub fn serial(jobs: &[(i64, i64)]) -> Vec<i64> {
    let mut jobs = jobs.to_vec();
    jobs.sort_unstable();
    let mut free = i64::MIN;
    jobs.iter()
        .map(|&(arrival, cost)| {
            free = free.max(arrival) + cost;
            free - arrival
        })
        .collect()
}

/// The report: live pull requests, merged ones beside the merge queue, and
/// the M5 timing criteria on this evidence.
pub fn render(records: &[Record], m5: &M5) -> String {
    let (live, past): (Vec<&Record>, Vec<&Record>) = records.iter().partition(|r| r.live);
    let mut out =
        String::from("Converge stage 1 shadow run (continuum-shadow/v1), Mill Board #1920\n");
    if !live.is_empty() {
        out.push_str("\n== live: open pull requests on the branch as it was during the run\n");
        cohort(&mut out, &live);
        contention(&mut out, &live);
        queue(&mut out, &live);
    }
    if !past.is_empty() {
        out.push_str("\n== paired: merged pull requests on the tip they were queued against\n");
        cohort(&mut out, &past);
        paired(&mut out, &past, m5);
    }
    out.push_str("\n== records\n");
    rows(&mut out, records);
    out
}

fn cohort(out: &mut String, records: &[&Record]) {
    let prs: BTreeSet<u64> = records.iter().map(|r| r.pr).collect();
    let _ = writeln!(
        out,
        "  {} pull requests, {} validations or refusals",
        prs.len(),
        records.len()
    );
    let _ = writeln!(
        out,
        "  decisions: {}",
        tally(records, |r| r.decision.name().to_owned())
    );
    let _ = writeln!(
        out,
        "  fit on the base: {}",
        tally(records, |r| match r.fit {
            Fit::Exact => "exact".into(),
            Fit::Rebased { .. } => "needs a rebase".into(),
            Fit::Conflict { .. } => "conflict".into(),
        })
    );
    let ran: Vec<&Record> = records
        .iter()
        .copied()
        .filter(|r| !r.checks.is_empty())
        .collect();
    let full = ran.iter().filter(|r| r.selection.full.is_some()).count();
    let owned: Vec<i64> = ran
        .iter()
        .filter_map(|r| i64::try_from(r.selection.owned_only?).ok())
        .collect();
    let _ = writeln!(
        out,
        "  scope: {full}/{} validated every member; ignoring files no member owns, {} would select p50 {} members",
        ran.len(),
        owned.len(),
        shown(percentile(&owned, 50)),
    );
    let _ = writeln!(
        out,
        "  required check on the same head: {}",
        tally(&ran, |r| format!(
            "{} here, {} on GitHub",
            r.decision.name(),
            r.gate.as_deref().unwrap_or("unfinished")
        ))
    );
    for (name, value) in [
        ("prepare", (|r| r.prepare_ms) as fn(&Record) -> u64),
        ("validate", |r| r.run_ms),
        ("  of which checks", Record::checks_ms),
    ] {
        let values = seconds(&ran, value);
        let _ = writeln!(out, "  {name}: {}", spread(&values));
    }
}

/// Live only: which open pull requests change the same files.
fn contention(out: &mut String, records: &[&Record]) {
    let latest: BTreeMap<u64, &Record> = records.iter().map(|r| (r.pr, *r)).collect();
    let all: Vec<&Record> = latest.into_values().collect();
    let mut pairs = Vec::new();
    for (i, a) in all.iter().enumerate() {
        for b in &all[i + 1..] {
            let shared = a.paths.iter().filter(|p| b.paths.contains(p)).count();
            if shared > 0 {
                pairs.push(format!("#{}/#{} ({shared})", a.pr, b.pr));
            }
        }
    }
    let _ = writeln!(
        out,
        "  pairs changing the same files: {}{}",
        pairs.len(),
        if pairs.is_empty() {
            String::new()
        } else {
            format!(": {}", pairs.join(", "))
        }
    );
}

/// Live only: slot waits, and what moving the branch would cost.
fn queue(out: &mut String, records: &[&Record]) {
    let _ = writeln!(
        out,
        "  slot wait: {}",
        spread(&seconds(records, |r| r.queue_ms))
    );
    let stale = records
        .iter()
        .filter(|r| matches!(r.decision, Decision::Stale { .. }))
        .count();
    let promoted: BTreeSet<u64> = records
        .iter()
        .filter(|r| r.decision == Decision::Promote)
        .map(|r| r.pr)
        .collect();
    let _ = writeln!(
        out,
        "  revalidations: {stale} forced by real merges during the run; landing the {} that would promote would have made each later one stale",
        promoted.len()
    );
}

/// Merged pull requests: Converge's serial latency beside the merge queue's
/// on the same pull requests, and the M5 timing criteria.
fn paired(out: &mut String, records: &[&Record], m5: &M5) {
    let ran: Vec<&Record> = records
        .iter()
        .copied()
        .filter(|r| r.decision == Decision::Promote && r.queued_at.is_some())
        .collect();
    let jobs = |cost: fn(&Record) -> u64| -> Vec<(i64, i64)> {
        ran.iter()
            .filter_map(|r| Some((r.queued_at?, secs(cost(r)))))
            .collect()
    };
    let mine = serial(&jobs(|r| r.prepare_ms + r.run_ms));
    let ideal = serial(&jobs(Record::checks_ms));
    let github: Vec<i64> = ran
        .iter()
        .filter_map(|r| Some(r.merged_at? - r.queued_at?))
        .collect();
    let _ = writeln!(
        out,
        "  latency from the final queue entry, {} that would promote:",
        ran.len()
    );
    let _ = writeln!(
        out,
        "    Converge, estimated from measured costs, one at a time: {}",
        spread(&mine)
    );
    let _ = writeln!(
        out,
        "    the same with the checks alone (no overhead): {}",
        spread(&ideal)
    );
    let _ = writeln!(out, "    GitHub merge queue, observed: {}", spread(&github));
    let base = &m5.baseline;
    let _ = writeln!(
        out,
        "    M5 baseline week, from the first queue entry: p50 {} s, p95 {} s over {}",
        base.latency_p50.value, base.latency_p95.value, base.merged
    );
    let half = |v: &[i64], pct| percentile(v, pct);
    let _ = writeln!(out, "  M5 timing criteria on this cohort:");
    criterion(
        out,
        "overhead",
        &format!("p50 at most {OVERHEAD_FACTOR}x the zero-overhead estimate"),
        half(&mine, 50)
            .zip(half(&ideal, 50))
            .map(|(a, b)| (format!("{a} vs {b}"), a <= OVERHEAD_FACTOR * b)),
    );
    criterion(
        out,
        "tail latency",
        &format!("p95 at most the M5 baseline's {} s", base.latency_p95.value),
        half(&mine, 95).map(|a| (a.to_string(), a <= base.latency_p95.value)),
    );
    let _ = writeln!(
        out,
        "    redundant work (at most {REDUNDANT_PER_CHANGE:.1} per change): NOT MEASURED; one at a time never revalidates, by construction"
    );
}

fn criterion(out: &mut String, name: &str, rule: &str, seen: Option<(String, bool)>) {
    let (observed, status) = match seen {
        Some((text, true)) => (text, "met"),
        Some((text, false)) => (text, "NOT met"),
        None => ("nothing".to_owned(), "INSUFFICIENT"),
    };
    let _ = writeln!(out, "    {name} ({rule}): {observed}: {status}");
}

fn rows(out: &mut String, records: &[Record]) {
    let _ = writeln!(
        out,
        "  {:<6} {:<8} {:<8} {:>2} {:<8} {:<7} {:>5} {:>7} {:>7} {:>7} {:<9} github",
        "pr",
        "head",
        "base",
        "rd",
        "fit",
        "scope",
        "owned",
        "prep s",
        "wait s",
        "run s",
        "decision"
    );
    for r in records {
        let fit = match r.fit {
            Fit::Exact => "exact",
            Fit::Rebased { .. } => "rebased",
            Fit::Conflict { .. } => "conflict",
        };
        let scope = match (&r.selection.full, r.checks.is_empty()) {
            (_, true) => "-".to_owned(),
            (Some(_), _) => "all".to_owned(),
            (None, _) => r.selection.selected.to_string(),
        };
        let owned = r
            .selection
            .owned_only
            .map_or("-".to_owned(), |n| n.to_string());
        let _ = writeln!(
            out,
            "  #{:<5} {:.8} {:.8} {:>2} {:<8} {:<7} {:>5} {:>7} {:>7} {:>7} {:<9} {}{}",
            r.pr,
            r.head,
            r.base,
            r.round,
            fit,
            scope,
            owned,
            secs(r.prepare_ms),
            secs(r.queue_ms),
            secs(r.run_ms),
            r.decision.name(),
            r.gate.as_deref().unwrap_or("unfinished"),
            match r.merged_at.zip(r.queued_at) {
                Some((m, q)) => format!(", merged {} s after queueing", m - q),
                None => String::new(),
            }
        );
    }
}

fn tally(records: &[&Record], key: impl Fn(&Record) -> String) -> String {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for r in records {
        *counts.entry(key(r)).or_insert(0) += 1;
    }
    let parts: Vec<String> = counts.iter().map(|(k, n)| format!("{n} {k}")).collect();
    if parts.is_empty() {
        "none".into()
    } else {
        parts.join("; ")
    }
}

fn seconds(records: &[&Record], value: impl Fn(&Record) -> u64) -> Vec<i64> {
    records.iter().map(|r| secs(value(r))).collect()
}

fn secs(ms: u64) -> i64 {
    i64::try_from(ms.div_ceil(1000)).unwrap_or(i64::MAX)
}

fn percentile(values: &[i64], pct: usize) -> Option<i64> {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    rank(&sorted, pct)
}

fn shown(v: Option<i64>) -> String {
    v.map_or("n/a".into(), |v| v.to_string())
}

fn spread(values: &[i64]) -> String {
    let at = |pct| shown(percentile(values, pct));
    format!("p50 {} s, p95 {} s, max {} s", at(50), at(95), at(100))
}
