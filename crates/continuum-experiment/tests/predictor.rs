//! The #1932 cost predictor trial over the frozen baseline: a pinned report,
//! no leak from the holdout, and arms that match #922.

use continuum_bench::frozen::{Frozen, Paths};
use continuum_experiment::predictor::{Features, Model};
use continuum_experiment::predictor_trial::{self, Known, Policy, split_history};
use continuum_experiment::protocol::{Arm, Verdict};
use continuum_experiment::run::{self, Shape};
use continuum_experiment::workloads;
use continuum_history::model::Kind;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

fn frozen() -> Frozen {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    Frozen::load(&Paths::in_repo(&root)).expect("frozen baseline loads")
}

fn features(known: &[Known]) -> Vec<Features> {
    known.iter().map(|k| k.features).collect()
}

#[test]
fn report_reproduces_its_pinned_fixture() {
    let trial = predictor_trial::run(&frozen()).expect("trial runs");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/predictor-report.txt");
    assert_eq!(
        trial.render(),
        fs::read_to_string(fixture).expect("fixture")
    );
}

#[test]
fn synthetic_reference_arms_are_the_922_ones() {
    let frozen = frozen();
    let trial = predictor_trial::run(&frozen).expect("trial runs");
    let experiment = run::run(&frozen).expect("experiment runs");
    for ((cond, policy), runs) in &trial.runs {
        let arm = match policy {
            Policy::Baseline => Arm::Baseline,
            Policy::CostOracle => Arm::CostOracle,
            Policy::Predictor => continue,
        };
        if cond.shape == Shape::Historical {
            continue;
        }
        let reference = &experiment.holdout[&(*cond, arm)];
        assert_eq!(runs.len(), reference.len());
        for (a, b) in runs.iter().zip(reference) {
            assert_eq!(a.outcome, b.outcome, "{cond} {arm:?} {}", a.workload);
        }
    }
}

#[test]
fn training_rows_end_before_the_holdout_starts() {
    let frozen = frozen();
    let split = split_history(&frozen, 1);
    let h = workloads::historical(&frozen, 1);
    assert_eq!(
        split.train.len() + split.late + split.holdout.len(),
        h.jobs.len()
    );
    let first = split.holdout[0].job.index as usize;
    for k in &split.train {
        let origin = h.origins[k.job.index as usize];
        assert!(origin.gate_ended <= h.origins[first].entered, "{origin:?}");
    }
    assert_eq!(split.holdout[0].job.arrival_ms, 0);
}

/// Whatever happens after a job enters the queue changes neither its features
/// nor the model, even when it changes the job's cost.
#[test]
fn nothing_after_arrival_reaches_the_predictor() {
    let mut frozen = frozen();
    let before = split_history(&frozen, 1);
    let entered: BTreeMap<u64, i64> = workloads::historical(&frozen, 1)
        .origins
        .iter()
        .skip(before.train.len() + before.late)
        .map(|o| (o.pr, o.entered))
        .collect();
    for r in &mut frozen.history.runs {
        let after = |t: Option<i64>| t.zip(entered.get(&r.pr)).is_some_and(|(t, e)| t > *e);
        if after(r.updated_at) {
            r.updated_at = r.updated_at.map(|t| t + 5_000);
        }
    }
    let changed = split_history(&frozen, 1);
    let costs = |k: &[Known]| k.iter().map(|k| k.job.cost_ms).collect::<Vec<_>>();
    assert_ne!(costs(&before.holdout), costs(&changed.holdout));
    assert_eq!(features(&before.holdout), features(&changed.holdout));
    assert_eq!(before.train, changed.train);
}

/// Footprints come from the merged head, so they are known on arrival only if
/// no head changed after its final queue entry.
#[test]
fn no_head_changed_after_its_final_queue_entry() {
    let frozen = frozen();
    let origins = workloads::historical(&frozen, 1).origins;
    for o in origins {
        let pr = frozen.history.prs.iter().find(|p| p.number == o.pr);
        let moved = pr.expect("cohort PR").events.iter().any(|e| {
            matches!(e.kind, Kind::Committed | Kind::ForcePushed)
                && e.at.is_none_or(|at| at > o.entered)
        });
        assert!(!moved, "PR {}", o.pr);
    }
}

#[test]
fn the_predictor_is_no_better_than_the_baseline() {
    let trial = predictor_trial::run(&frozen()).expect("trial runs");
    assert_eq!(trial.synthetic.model.table, None);
    assert!(trial.historical.model.table.is_some());
    assert_eq!(trial.overall(Policy::Predictor), Verdict::NoEffect);
    for (key, runs) in &trial.runs {
        for r in runs {
            assert!(r.outcome.violations.is_empty(), "{key:?} {}", r.workload);
        }
    }
}

#[test]
fn too_little_history_is_refused() {
    assert!(Model::fit(&[]).is_err());
}
