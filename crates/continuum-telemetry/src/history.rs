//! Historical snapshots: a pinned #991 dataset's metrics as observations.
//!
//! Each metric comes from `continuum_history::metrics` unchanged, with its
//! missingness. This module adds provenance (file and record), the head SHA as
//! the revision, GitHub as the clock, and the pinned manifest digest as basis.

use continuum_history::dataset::{Dataset, sha256};
use continuum_history::metrics::{self, Measure, Unit as HistoryUnit};
use continuum_history::model::Run;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use crate::TelemetryError;
use crate::model::{
    Basis, Clock, Config, Coverage, Metric, Missing, Observation, Snapshot, Source, Subject, Value,
};

/// What a history dataset covers, and what it cannot.
pub const COVERAGE: [(&str, Coverage); 6] = [
    ("pull requests, merge queue and CI runs", Coverage::Observed),
    (
        "causes of head rewrites and queue ejections",
        Coverage::NotRecorded("the timeline does not say why"),
    ),
    (
        "earlier attempts of re-run CI runs",
        Coverage::NotRecorded("only the latest attempt's timing is captured"),
    ),
    (
        "resource use and cost",
        Coverage::NotRecorded("no job-level runner, CPU, memory or billing data"),
    ),
    (
        "model and agent cost",
        Coverage::NotRecorded("the source has no agent data"),
    ),
    (
        "correctness after merge",
        Coverage::NotRecorded("no post-merge regression signal"),
    ),
];

/// Load the dataset at `dir`, verifying its pinned file digests, and the SHA-256
/// of its `manifest.json`.
pub fn load(dir: &Path) -> Result<(Dataset, String), TelemetryError> {
    let data = Dataset::load(dir)?;
    let path = dir.join("manifest.json");
    let bytes = fs::read(&path).map_err(|source| TelemetryError::Io { path, source })?;
    Ok((data, sha256(&bytes)))
}

/// Observe `data`, whose `manifest.json` has SHA-256 `manifest_sha256`. Pure.
pub fn observe(data: &Dataset, manifest_sha256: &str, config: Config) -> Snapshot {
    let mut s = Snapshot::new(
        Basis::History {
            dataset: data.manifest.dataset.clone(),
            manifest_sha256: manifest_sha256.to_owned(),
        },
        config,
    );
    s.coverage = COVERAGE.to_vec();
    let mut by_pr: BTreeMap<u64, Vec<&Run>> = BTreeMap::new();
    for r in &data.runs {
        by_pr.entry(r.pr).or_default().push(r);
    }
    for pr in &data.prs {
        let runs = by_pr.get(&pr.number).map_or(&[][..], Vec::as_slice);
        for (metric, measure) in metrics::pr(pr, runs, data.manifest.run_window_start) {
            s.push(observation(
                metric,
                measure,
                Subject::Pr(pr.number),
                &pr.head_sha,
                "prs.jsonl",
                pr.number,
            ));
        }
    }
    for run in &data.runs {
        for (metric, measure) in metrics::run(run) {
            s.push(observation(
                metric,
                measure,
                Subject::Run(run.id),
                &run.head_sha,
                "runs.jsonl",
                run.id,
            ));
        }
    }
    s
}

fn observation(
    metric: metrics::Metric,
    measure: Measure,
    subject: Subject,
    head: &str,
    file: &'static str,
    record: u64,
) -> Observation {
    let value = match measure {
        Measure::Value(v) if metric.unit() == HistoryUnit::Seconds => {
            Value::Measured(v.saturating_mul(1000))
        }
        Measure::Value(v) => Value::Measured(v),
        Measure::NotApplicable => Value::NotApplicable,
        Measure::Missing(gap) => Value::Missing(Missing::History(gap)),
    };
    let clock = (metric.unit() == HistoryUnit::Seconds).then_some(Clock::GitHub);
    Observation {
        metric: Metric::History(metric),
        subject,
        value,
        revision: Some(head.to_owned()),
        source: Source::History { file, record },
        clock,
    }
}
