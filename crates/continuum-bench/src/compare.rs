//! Series of metric distributions under pinned conditions, and the
//! comparator that sets a trial beside the frozen baseline. Pure.
//!
//! A metric is identified by name, unit **and** provenance, so an observed
//! metric is never paired with an estimated one, and PR elapsed time
//! (`pr_elapsed`) is never paired with ready-to-integration latency
//! (`integration_latency`): they are different names with different event
//! boundaries. A metric one side lacks is shown as absent, never as zero.

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};

/// Where a metric's values come from.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Provenance {
    /// Directly recorded by the source (timeline events, run records, Git).
    Observed,
    /// Computed by a model or a counterfactual run; `method` says which.
    Estimated { method: String },
}

impl fmt::Display for Provenance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Provenance::Observed => f.write_str("observed"),
            Provenance::Estimated { method } => write!(f, "estimated ({method})"),
        }
    }
}

/// The unit a metric's values are in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Unit {
    Seconds,
    Count,
}

impl Unit {
    fn label(self) -> &'static str {
        match self {
            Unit::Seconds => "s",
            Unit::Count => "count",
        }
    }
}

/// A metric's identity. Two series' rows pair only when all three fields match.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct MetricId {
    pub name: String,
    pub unit: Unit,
    pub provenance: Provenance,
}

/// Distribution of one metric: values, not-applicable and missing counts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Distribution {
    pub n: usize,
    pub not_applicable: usize,
    /// Missing values by reason; missing is never zero.
    pub missing: BTreeMap<String, usize>,
    /// Nearest-rank percentiles and range; `None` when `n == 0`.
    pub p50: Option<i64>,
    pub p90: Option<i64>,
    pub min: Option<i64>,
    pub max: Option<i64>,
}

impl Distribution {
    /// Summarizes values, with `not_applicable` and `missing` counted beside them.
    pub fn of(
        mut values: Vec<i64>,
        not_applicable: usize,
        missing: BTreeMap<String, usize>,
    ) -> Self {
        values.sort_unstable();
        Distribution {
            n: values.len(),
            not_applicable,
            missing,
            p50: rank(&values, 50),
            p90: rank(&values, 90),
            min: values.first().copied(),
            max: values.last().copied(),
        }
    }

    fn missing_label(&self) -> String {
        if self.missing.is_empty() {
            return "0".into();
        }
        let parts: Vec<String> = self
            .missing
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        parts.join(",")
    }
}

/// Nearest-rank percentile, as `continuum-history` reports it.
fn rank(sorted: &[i64], pct: usize) -> Option<i64> {
    let i = (pct * sorted.len()).div_ceil(100).max(1);
    sorted.get(i - 1).copied()
}

/// An input pinned by id and SHA-256.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pin {
    pub id: String,
    pub sha256: String,
}

impl fmt::Display for Pin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} sha256 {}", self.id, self.sha256)
    }
}

/// Everything a series' numbers depend on. Values the source does not record
/// are written as such (for example `"not recorded"`), never guessed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conditions {
    /// The cohort the metrics describe.
    pub cohort: Pin,
    /// The generated workload, when the series ran one.
    pub workload: Option<Pin>,
    /// Integration policy: queue, required checks, batching, merge method.
    pub policy: BTreeMap<String, String>,
    /// Machines, operating system and tool versions.
    pub environment: BTreeMap<String, String>,
    /// The exact commands that produced the series.
    pub commands: Vec<String>,
}

/// Metric distributions measured under one set of conditions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Series {
    pub label: String,
    pub conditions: Conditions,
    pub metrics: BTreeMap<MetricId, Distribution>,
}

/// Why two series cannot be compared at all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Incomparable {
    /// Different cohorts: the populations differ, so no row means anything.
    Cohort { baseline: Pin, trial: Pin },
    /// Different generated workloads (or one side has none).
    Workload {
        baseline: Option<Pin>,
        trial: Option<Pin>,
    },
}

impl fmt::Display for Incomparable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let show = |p: &Option<Pin>| p.as_ref().map_or("none".to_owned(), Pin::to_string);
        match self {
            Incomparable::Cohort { baseline, trial } => {
                write!(f, "cohort differs: baseline {baseline}, trial {trial}")
            }
            Incomparable::Workload { baseline, trial } => write!(
                f,
                "workload differs: baseline {}, trial {}",
                show(baseline),
                show(trial)
            ),
        }
    }
}

impl std::error::Error for Incomparable {}

/// What a differing condition is to the comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// The policy under trial: the intended difference.
    Treatment,
    /// Anything else that differs and could move the numbers.
    Confounder,
}

/// One condition that differs between baseline and trial.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Difference {
    pub role: Role,
    pub key: String,
    pub baseline: Option<String>,
    pub trial: Option<String>,
}

/// One metric side by side.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub id: MetricId,
    pub baseline: Option<Distribution>,
    pub trial: Option<Distribution>,
}

impl Row {
    /// Trial p50 minus baseline p50, when both sides have values. Descriptive.
    pub fn p50_delta(&self) -> Option<i64> {
        let b = self.baseline.as_ref()?.p50?;
        let t = self.trial.as_ref()?.p50?;
        t.checked_sub(b)
    }
}

/// A trial set beside the baseline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Comparison {
    pub baseline: String,
    pub trial: String,
    pub rows: Vec<Row>,
    pub differences: Vec<Difference>,
}

/// Standing confounders of every M5 comparison against this baseline; each
/// report lists them whether or not the conditions differ.
pub const DECLARED_CONFOUNDERS: [&str; 9] = [
    "calendar: the enrichment covers one week (2026-12-07..14); M0 covers its own cutoff window",
    "survivorship: both cohorts are merged PRs only; abandoned work is invisible",
    "M0 sampling: the latest 20 merged PRs, not chosen for representativeness",
    "policy drift: required checks and CI configuration were not captured per PR",
    "runner variance: hosted-runner type, load, cache and cost are not recorded",
    "event boundaries: PR elapsed time includes development and review; it is not integration latency",
    "rework causes: head rewrites and queue ejections are observed, their causes are not",
    "counterfactual replay: trials at revisions before a head was committed use content not yet written",
    "synthetic workloads: generated changes resample observed sizes and costs; their paths are not real files",
];

/// Sets `trial` beside `baseline`. Refuses different cohorts or workloads;
/// lists every other differing condition, policy as treatment and the rest as
/// confounders.
pub fn compare(baseline: &Series, trial: &Series) -> Result<Comparison, Incomparable> {
    let (b, t) = (&baseline.conditions, &trial.conditions);
    if b.cohort != t.cohort {
        return Err(Incomparable::Cohort {
            baseline: b.cohort.clone(),
            trial: t.cohort.clone(),
        });
    }
    if b.workload != t.workload {
        return Err(Incomparable::Workload {
            baseline: b.workload.clone(),
            trial: t.workload.clone(),
        });
    }
    let mut differences = diff(Role::Treatment, "policy", &b.policy, &t.policy);
    differences.extend(diff(
        Role::Confounder,
        "environment",
        &b.environment,
        &t.environment,
    ));
    if b.commands != t.commands {
        differences.push(Difference {
            role: Role::Confounder,
            key: "commands".into(),
            baseline: Some(b.commands.join(" ; ")),
            trial: Some(t.commands.join(" ; ")),
        });
    }
    let mut ids: Vec<&MetricId> = baseline
        .metrics
        .keys()
        .chain(trial.metrics.keys())
        .collect();
    ids.sort();
    ids.dedup();
    let rows = ids
        .into_iter()
        .map(|id| Row {
            id: id.clone(),
            baseline: baseline.metrics.get(id).cloned(),
            trial: trial.metrics.get(id).cloned(),
        })
        .collect();
    Ok(Comparison {
        baseline: baseline.label.clone(),
        trial: trial.label.clone(),
        rows,
        differences,
    })
}

fn diff(
    role: Role,
    scope: &str,
    b: &BTreeMap<String, String>,
    t: &BTreeMap<String, String>,
) -> Vec<Difference> {
    let mut keys: Vec<&String> = b.keys().chain(t.keys()).collect();
    keys.sort();
    keys.dedup();
    keys.into_iter()
        .filter(|k| b.get(*k) != t.get(*k))
        .map(|k| Difference {
            role,
            key: format!("{scope}.{k}"),
            baseline: b.get(k).cloned(),
            trial: t.get(k).cloned(),
        })
        .collect()
}

/// Header and rows of one series, as the reference and comparison print them.
pub fn render_series(series: &Series) -> String {
    let mut out = String::new();
    let c = &series.conditions;
    let _ = writeln!(out, "series {}", series.label);
    let _ = writeln!(out, "  cohort {}", c.cohort);
    match &c.workload {
        Some(w) => {
            let _ = writeln!(out, "  workload {w}");
        }
        None => {
            let _ = writeln!(out, "  workload none (historical cohort)");
        }
    }
    for (scope, map) in [("policy", &c.policy), ("environment", &c.environment)] {
        for (k, v) in map {
            let _ = writeln!(out, "  {scope}.{k} = {v}");
        }
    }
    for cmd in &c.commands {
        let _ = writeln!(out, "  command {cmd}");
    }
    let _ = writeln!(
        out,
        "  {:<31} {:<5} {:<5} {:<4} {:<22} {:>7} {:>7} {:>7} {:>7}  provenance",
        "metric", "unit", "n", "n/a", "missing", "p50", "p90", "min", "max"
    );
    for (id, d) in &series.metrics {
        let _ = writeln!(
            out,
            "  {:<31} {:<5} {:<5} {:<4} {:<22} {:>7} {:>7} {:>7} {:>7}  {}",
            id.name,
            id.unit.label(),
            d.n,
            d.not_applicable,
            d.missing_label(),
            opt(d.p50),
            opt(d.p90),
            opt(d.min),
            opt(d.max),
            id.provenance
        );
    }
    out
}

fn opt(v: Option<i64>) -> String {
    v.map_or("-".into(), |v| v.to_string())
}

/// The comparison as plain text. Identical inputs give identical bytes.
pub fn render(c: &Comparison) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "comparison {} (trial) vs {} (baseline)",
        c.trial, c.baseline
    );
    let _ = writeln!(
        out,
        "  {:<31} {:<5} {:>7} {:>7} {:>9}  provenance",
        "metric", "unit", "base50", "trial50", "delta50"
    );
    for r in &c.rows {
        let side = |d: &Option<Distribution>| d.as_ref().map_or("absent".into(), |d| opt(d.p50));
        let _ = writeln!(
            out,
            "  {:<31} {:<5} {:>7} {:>7} {:>9}  {}",
            r.id.name,
            r.id.unit.label(),
            side(&r.baseline),
            side(&r.trial),
            opt(r.p50_delta()),
            r.id.provenance
        );
    }
    let _ = writeln!(out, "differing conditions:");
    if c.differences.is_empty() {
        let _ = writeln!(out, "  none");
    }
    for d in &c.differences {
        let role = match d.role {
            Role::Treatment => "treatment",
            Role::Confounder => "confounder",
        };
        let show = |v: &Option<String>| v.clone().unwrap_or_else(|| "unset".into());
        let _ = writeln!(
            out,
            "  {role} {}: {} -> {}",
            d.key,
            show(&d.baseline),
            show(&d.trial)
        );
    }
    let _ = writeln!(out, "declared confounders:");
    for c in DECLARED_CONFOUNDERS {
        let _ = writeln!(out, "  - {c}");
    }
    let _ = writeln!(
        out,
        "Descriptive only: deltas are differences of nearest-rank p50s, not speedup, cost or causal claims."
    );
    out
}
