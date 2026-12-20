//! The #922 protocol over the frozen baseline: reproducible report, correct
//! baseline runs, paired evaluation and the comparison with `Frozen::series`.

use continuum_bench::compare::{self, Provenance};
use continuum_bench::frozen::{Frozen, Paths};
use continuum_experiment::protocol::{Arm, HOLDOUT_SEEDS, Verdict};
use continuum_experiment::run::{self, Condition, Experiment, Shape};
use std::fs;
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn setup() -> (Frozen, Experiment) {
    let frozen = Frozen::load(&Paths::in_repo(&root())).expect("frozen baseline loads");
    let experiment = run::run(&frozen).expect("experiment runs");
    (frozen, experiment)
}

#[test]
fn report_reproduces_its_pinned_fixture() {
    let (frozen, experiment) = setup();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/report.txt");
    let pinned = fs::read_to_string(fixture).expect("fixture");
    assert_eq!(experiment.render(&frozen).expect("renders"), pinned);
}

#[test]
fn every_baseline_run_is_correct_and_complete() {
    let (_, experiment) = setup();
    for ((cond, arm), runs) in &experiment.holdout {
        let expected = match cond.shape {
            Shape::Historical => 1,
            _ => HOLDOUT_SEEDS.len(),
        };
        assert_eq!(runs.len(), expected, "{cond} {arm:?}");
        for r in runs {
            if *arm != Arm::Speculative {
                assert_eq!(r.outcome.wasted_ms, 0, "{cond} {arm:?} {}", r.workload);
            }
            assert!(
                r.outcome.violations.is_empty(),
                "{cond} {arm:?} {}: {:?}",
                r.workload,
                r.outcome.violations
            );
            assert_eq!(
                r.outcome.latency.len(),
                r.outcome.runs.len(),
                "every job passed"
            );
        }
    }
}

#[test]
fn speculation_is_a_no_op_without_overlap_and_rolled_back_with_it() {
    let (_, experiment) = setup();
    let cond = |shape, compression| Condition { shape, compression };
    let base = &experiment.holdout[&(cond(Shape::Disjoint, 1), Arm::Baseline)];
    let spec = &experiment.holdout[&(cond(Shape::Disjoint, 1), Arm::Speculative)];
    for (b, s) in base.iter().zip(spec) {
        assert_eq!(b.outcome.latency, s.outcome.latency, "{}", b.workload);
    }
    let eval = &experiment.evaluations[&(cond(Shape::Overlapping, 1), Arm::Speculative)];
    assert_eq!(eval.verdict, Verdict::Disabled);
    assert!(eval.trips.iter().any(|t| t.guardrail == "waste"));
}

#[test]
fn series_compare_with_the_frozen_baseline_without_pairing_estimates() {
    let (frozen, experiment) = setup();
    let hist = Condition {
        shape: Shape::Historical,
        compression: 1,
    };
    let base = experiment.series(&frozen, hist, Arm::Baseline);
    let c = compare::compare(&frozen.series(), &base).expect("same cohort, no workload");
    for row in &c.rows {
        let estimated = matches!(row.id.provenance, Provenance::Estimated { .. });
        if row.id.name.starts_with("sim_") {
            assert!(estimated && row.baseline.is_none() && row.trial.is_some());
        }
    }
    // Synthetic conditions carry a workload pin, so the historical-only
    // frozen baseline refuses them; treatments compare against their own
    // baseline arm on the same pin, with only policy as treatment.
    let synth = Condition {
        shape: Shape::Overlapping,
        compression: 4,
    };
    let synth_base = experiment.series(&frozen, synth, Arm::Baseline);
    assert!(compare::compare(&frozen.series(), &synth_base).is_err());
    let trial = experiment.series(&frozen, synth, Arm::CostOracle);
    let c = compare::compare(&synth_base, &trial).expect("same pins");
    assert!(
        c.differences
            .iter()
            .all(|d| d.role == compare::Role::Treatment && d.key == "policy.priority")
    );
}

#[test]
fn identical_inputs_give_identical_reports() {
    let (frozen, a) = setup();
    let b = run::run(&frozen).expect("runs");
    assert_eq!(a.render(&frozen).ok(), b.render(&frozen).ok());
}
