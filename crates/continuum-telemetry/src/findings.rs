//! Bottleneck findings from one snapshot. Pure and advisory.
//!
//! Every finding cites the observations it rests on. An `Observed` finding
//! restates what the values show; a `Hypothesis` names a possible cause that
//! the snapshot cannot establish and that needs an experiment before any
//! policy change. Nothing here, or anywhere in this crate, changes policy.

use std::collections::BTreeMap;

use crate::mainline::NEW_FAILURE;
use crate::model::{
    LiveMetric, MainlineMetric, Metric, Observation, Role, Snapshot, Subject, Unit, Value,
};

/// Whether the snapshot shows it or only suggests it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Observed,
    Hypothesis,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Observed => "observed",
            Kind::Hypothesis => "hypothesis",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    pub kind: Kind,
    /// The rule that produced it, e.g. `wait_over_work`.
    pub rule: &'static str,
    pub metric: Metric,
    pub statement: String,
    /// Indexes into the snapshot's observations, at most `config.max_support`.
    pub support: Vec<usize>,
    /// How many observations support it in all.
    pub support_total: usize,
}

/// Nearest-rank percentiles over a metric's measured or reported values. A metric
/// has only one of the two, so they are never pooled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stats {
    pub n: usize,
    pub not_applicable: usize,
    pub missing: BTreeMap<&'static str, usize>,
    pub p50: Option<i64>,
    pub p90: Option<i64>,
    pub min: Option<i64>,
    pub max: Option<i64>,
    /// Counts per class, for class metrics.
    pub classes: BTreeMap<&'static str, usize>,
}

/// Statistics of `metric` in `s`.
pub fn stats(s: &Snapshot, metric: Metric) -> Stats {
    let mut values = Vec::new();
    let mut out = Stats {
        n: 0,
        not_applicable: 0,
        missing: BTreeMap::new(),
        p50: None,
        p90: None,
        min: None,
        max: None,
        classes: BTreeMap::new(),
    };
    for (_, o) in s.of(metric) {
        match o.value {
            Value::Measured(v) | Value::Reported(v) => values.push(v),
            Value::Class(c) => *out.classes.entry(c).or_insert(0) += 1,
            Value::NotApplicable => out.not_applicable += 1,
            Value::Missing(m) => *out.missing.entry(m.label()).or_insert(0) += 1,
        }
    }
    values.sort_unstable();
    out.n = values.len() + out.classes.values().sum::<usize>();
    out.p50 = rank(&values, 50);
    out.p90 = rank(&values, 90);
    out.min = values.first().copied();
    out.max = values.last().copied();
    out
}

/// The smallest value with at least `pct`% of values at or below it.
pub fn rank(sorted: &[i64], pct: usize) -> Option<i64> {
    let i = (pct * sorted.len()).div_ceil(100).max(1);
    sorted.get(i - 1).copied()
}

/// Metrics present in `s`, in metric order.
pub fn metrics(s: &Snapshot) -> Vec<Metric> {
    let mut m: Vec<Metric> = s.observations.iter().map(|o| o.metric).collect();
    m.sort_unstable();
    m.dedup();
    m
}

/// Every finding the rules support, in a deterministic order.
pub fn findings(s: &Snapshot) -> Vec<Finding> {
    let mut out = Vec::new();
    let metrics = metrics(s);
    for &m in &metrics {
        missing_share(s, m, &mut out);
        long_tail(s, m, &mut out);
        repeat_share(s, m, &mut out);
    }
    wait_over_work(s, &metrics, &mut out);
    expiry_over_failure(s, &mut out);
    worker_share(s, &mut out);
    bypassed(s, &mut out);
    main_broken(s, &mut out);
    reverted(s, &mut out);
    out
}

fn finding(
    s: &Snapshot,
    kind: Kind,
    rule: &'static str,
    metric: Metric,
    statement: String,
    support: Vec<usize>,
) -> Finding {
    let support_total = support.len();
    Finding {
        kind,
        rule,
        metric,
        statement,
        support: support.into_iter().take(s.config.max_support).collect(),
        support_total,
    }
}

fn measured(s: &Snapshot, m: Metric) -> Vec<(usize, i64)> {
    s.of(m)
        .filter_map(|(i, o)| match o.value {
            Value::Measured(v) => Some((i, v)),
            _ => None,
        })
        .collect()
}

fn missing_share(s: &Snapshot, m: Metric, out: &mut Vec<Finding>) {
    let all: Vec<(usize, &Observation)> = s.of(m).collect();
    let missing: Vec<usize> = all
        .iter()
        .filter(|(_, o)| matches!(o.value, Value::Missing(_)))
        .map(|(i, _)| *i)
        .collect();
    let pct = share(missing.len(), all.len());
    if all.len() < s.config.min_n || pct < s.config.missing_pct {
        return;
    }
    let statement = format!(
        "{}: {} of {} values missing ({pct}%); conclusions on it are weak",
        m.name(),
        missing.len(),
        all.len()
    );
    out.push(finding(
        s,
        Kind::Observed,
        "missing_share",
        m,
        statement,
        missing,
    ));
}

fn long_tail(s: &Snapshot, m: Metric, out: &mut Vec<Finding>) {
    if m.unit() != Unit::Millis {
        return;
    }
    let v = measured(s, m);
    if v.len() < s.config.min_n {
        return;
    }
    let (Some(p50), Some(p90)) = (percentile(&v, 50), percentile(&v, 90)) else {
        return;
    };
    if p50 <= 0 || p90 < p50.saturating_mul(i64::from(s.config.tail_ratio)) {
        return;
    }
    let tail: Vec<usize> = v
        .iter()
        .filter(|&&(_, x)| x >= p90)
        .map(|&(i, _)| i)
        .collect();
    let statement = format!(
        "{}: p90 {} is at least {}x p50 {}; the slowest values dominate",
        m.name(),
        duration(p90),
        s.config.tail_ratio,
        duration(p50)
    );
    out.push(finding(s, Kind::Observed, "long_tail", m, statement, tail));
}

/// Rework and churn: the share of subjects with at least one repeat.
fn repeat_share(s: &Snapshot, m: Metric, out: &mut Vec<Finding>) {
    let role = m.role();
    if !matches!(role, Role::Rework | Role::Churn) {
        return;
    }
    let v = measured(s, m);
    let hit: Vec<usize> = v.iter().filter(|&&(_, x)| x > 0).map(|&(i, _)| i).collect();
    let pct = share(hit.len(), v.len());
    if v.len() < s.config.min_n || pct < s.config.share_pct {
        return;
    }
    let statement = format!(
        "{}: {} of {} subjects ({pct}%) had at least one",
        m.name(),
        hit.len(),
        v.len()
    );
    out.push(finding(
        s,
        Kind::Observed,
        "repeat_share",
        m,
        statement,
        hit.clone(),
    ));
    if role == Role::Churn {
        let statement = format!(
            "{}: the source does not record why; mainline movement, rework and failure \
             are all possible and need a cause-recording experiment",
            m.name()
        );
        out.push(finding(
            s,
            Kind::Hypothesis,
            "churn_cause",
            m,
            statement,
            hit,
        ));
    }
}

/// A waiting step whose median is a multiple of the median work.
fn wait_over_work(s: &Snapshot, metrics: &[Metric], out: &mut Vec<Finding>) {
    let timed = |role: Role| {
        metrics
            .iter()
            .copied()
            .filter(move |m| m.role() == role && m.unit() == Unit::Millis)
    };
    for work in timed(Role::Work) {
        let w = measured(s, work);
        let Some(work_p50) = percentile(&w, 50) else {
            continue;
        };
        if w.len() < s.config.min_n || work_p50 <= 0 {
            continue;
        }
        for wait in timed(Role::Wait) {
            let q = measured(s, wait);
            let Some(wait_p50) = percentile(&q, 50) else {
                continue;
            };
            let bound = work_p50.saturating_mul(i64::from(s.config.wait_over_work));
            if q.len() < s.config.min_n || wait_p50 < bound {
                continue;
            }
            // Both medians rest on both whole populations: cite them interleaved.
            let support = interleave(&q, &w);
            let statement = format!(
                "{} p50 {} is at least {}x {} p50 {}",
                wait.name(),
                duration(wait_p50),
                s.config.wait_over_work,
                work.name(),
                duration(work_p50)
            );
            out.push(finding(
                s,
                Kind::Observed,
                "wait_over_work",
                wait,
                statement,
                support.clone(),
            ));
            let statement = format!(
                "waiting in {} may bound throughput more than {}; confirm with a controlled \
                 change (capacity, batching or scope) before any policy change",
                wait.name(),
                work.name()
            );
            out.push(finding(
                s,
                Kind::Hypothesis,
                "wait_over_work",
                wait,
                statement,
                support,
            ));
        }
    }
}

/// More expiries than failure reports suggests leases, not checks, cause the rework.
fn expiry_over_failure(s: &Snapshot, out: &mut Vec<Finding>) {
    let total = |m: LiveMetric| -> (i64, Vec<usize>) {
        let v = measured(s, Metric::Live(m));
        let ids = v.iter().filter(|&&(_, x)| x > 0).map(|&(i, _)| i).collect();
        (v.iter().map(|&(_, x)| x).sum(), ids)
    };
    let (expired, ids) = total(LiveMetric::ExpiredAttempts);
    let (failed, _) = total(LiveMetric::FailedAttempts);
    if expired == 0 || expired <= failed {
        return;
    }
    let statement = format!(
        "{expired} attempts expired against {failed} reported failures; lease TTLs or \
         worker liveness, not the checks, may cause most rework"
    );
    let metric = Metric::Live(LiveMetric::ExpiredAttempts);
    out.push(finding(
        s,
        Kind::Hypothesis,
        "expiry_over_failure",
        metric,
        statement,
        ids,
    ));
}

/// Claims per worker, from attempt ends.
fn worker_share(s: &Snapshot, out: &mut Vec<Finding>) {
    let metric = Metric::Live(LiveMetric::AttemptEnd);
    let mut per: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (i, o) in s.of(metric) {
        if let Subject::Attempt {
            worker: Some(w), ..
        } = &o.subject
        {
            per.entry(w.as_str()).or_default().push(i);
        }
    }
    if per.len() < 2 {
        return;
    }
    let (mut most, mut least) = (("", 0usize), ("", usize::MAX));
    for (w, ids) in &per {
        if ids.len() > most.1 {
            most = (w, ids.len());
        }
        if ids.len() < least.1 {
            least = (w, ids.len());
        }
    }
    let claims: usize = per.values().map(Vec::len).sum();
    if claims < s.config.min_n || most.1 < least.1.saturating_mul(s.config.fairness_ratio as usize)
    {
        return;
    }
    let statement = format!(
        "worker {} took {} claims and worker {} took {} of {claims} across {} workers",
        most.0,
        most.1,
        least.0,
        least.1,
        per.len()
    );
    let support = per.get(most.0).cloned().unwrap_or_default();
    out.push(finding(
        s,
        Kind::Observed,
        "worker_share",
        metric,
        statement,
        support,
    ));
}

/// Claims that passed over jobs ready earlier. The coordinator has no
/// priorities by design; this only shows what callers chose.
fn bypassed(s: &Snapshot, out: &mut Vec<Finding>) {
    let metric = Metric::Live(LiveMetric::Bypassed);
    let v = measured(s, metric);
    let hit: Vec<usize> = v.iter().filter(|&&(_, x)| x > 0).map(|&(i, _)| i).collect();
    if hit.is_empty() {
        return;
    }
    let passed: i64 = v.iter().map(|&(_, x)| x).sum();
    let statement = format!(
        "{} of {} claims passed over {passed} earlier-ready jobs; Mill Board ordering, \
         not the coordinator, chose them",
        hit.len(),
        v.len()
    );
    out.push(finding(
        s,
        Kind::Observed,
        "bypassed",
        metric,
        statement,
        hit,
    ));
}

/// Landings the mainline turned red at. One is worth reporting, so no `min_n`.
fn main_broken(s: &Snapshot, out: &mut Vec<Finding>) {
    let metric = Metric::Mainline(MainlineMetric::CiBreak);
    let hit: Vec<usize> = s
        .of(metric)
        .filter(|(_, o)| o.value == Value::Class(NEW_FAILURE))
        .map(|(i, _)| i)
        .collect();
    regression(
        s,
        metric,
        ("main_broken", "main_broken_cause"),
        "turned the mainline red after a passing predecessor",
        "a defect in the landing, a flaky test and the environment are all possible; read \
         the failed run before calling it a regression",
        hit,
        out,
    );
}

/// Landings a later landing reverted, in whole or in part.
fn reverted(s: &Snapshot, out: &mut Vec<Finding>) {
    let metric = Metric::Mainline(MainlineMetric::Reverts);
    let hit = measured(s, metric)
        .into_iter()
        .filter(|&(_, n)| n > 0)
        .map(|(i, _)| i)
        .collect();
    regression(
        s,
        metric,
        ("reverted", "reverted_cause"),
        "were reverted by a later landing",
        "a defect, a change of plan and a temporary back-out are all possible; the source \
         does not record which",
        hit,
        out,
    );
}

/// What was seen after `hit` landed, naming each integrated revision, and its
/// unproven cause as a separate hypothesis over the same evidence.
fn regression(
    s: &Snapshot,
    metric: Metric,
    (rule, cause_rule): (&'static str, &'static str),
    seen: &str,
    causes: &str,
    hit: Vec<usize>,
    out: &mut Vec<Finding>,
) {
    if hit.is_empty() {
        return;
    }
    let revisions: Vec<&str> = hit
        .iter()
        .take(s.config.max_support)
        .filter_map(|&i| s.observations[i].revision.as_deref())
        .map(|sha| sha.get(..12).unwrap_or(sha))
        .collect();
    let unobserved = s
        .of(metric)
        .filter(|(_, o)| matches!(o.value, Value::Missing(_)))
        .count();
    let statement = format!(
        "{}: {} of {} landings {seen} ({unobserved} not observed): {}",
        metric.name(),
        hit.len(),
        s.of(metric).count(),
        revisions.join(" ")
    );
    out.push(finding(
        s,
        Kind::Observed,
        rule,
        metric,
        statement,
        hit.clone(),
    ));
    let statement = format!("{}: {causes}", metric.name());
    out.push(finding(
        s,
        Kind::Hypothesis,
        cause_rule,
        metric,
        statement,
        hit,
    ));
}

/// Indexes of `a` and `b` alternately, so a bounded citation shows both.
fn interleave(a: &[(usize, i64)], b: &[(usize, i64)]) -> Vec<usize> {
    let mut out = Vec::with_capacity(a.len() + b.len());
    for i in 0..a.len().max(b.len()) {
        out.extend(a.get(i).map(|&(x, _)| x));
        out.extend(b.get(i).map(|&(x, _)| x));
    }
    out
}

fn percentile(v: &[(usize, i64)], pct: usize) -> Option<i64> {
    let mut sorted: Vec<i64> = v.iter().map(|&(_, x)| x).collect();
    sorted.sort_unstable();
    rank(&sorted, pct)
}

fn share(part: usize, whole: usize) -> u32 {
    if whole == 0 {
        return 0;
    }
    u32::try_from(part.saturating_mul(100) / whole).unwrap_or(u32::MAX)
}

/// `1d02h03m`, `2h03m04s`, `3m04s` or `250ms`.
pub fn duration(ms: i64) -> String {
    if ms < 1000 {
        return format!("{ms}ms");
    }
    let s = ms / 1000;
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
        assert_eq!(rank(&[], 50), None);
    }

    #[test]
    fn durations() {
        assert_eq!(duration(250), "250ms");
        assert_eq!(duration(3_723_000), "1h02m03s");
        assert_eq!(duration(90_061_000), "1d01h01m");
    }

    #[test]
    fn share_rounds_down_and_handles_empty() {
        assert_eq!((share(1, 3), share(0, 0), share(5, 5)), (33, 0, 100));
    }
}
