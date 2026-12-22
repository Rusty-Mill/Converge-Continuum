//! The #1933 contention model from its pinned samples, and the #922 protocol
//! rerun with it.

use continuum_bench::frozen::{Frozen, Paths};
use continuum_experiment::contention::Contention;
use continuum_experiment::contention_trial::{self, Trial, overall};
use continuum_experiment::protocol::{Arm, Verdict};
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn trial() -> Trial {
    let frozen = Frozen::load(&Paths::in_repo(&root())).expect("frozen baseline loads");
    let samples = contention_trial::samples(&root()).expect("pinned samples");
    contention_trial::run(&frozen, samples).expect("trial runs")
}

#[test]
fn report_reproduces_its_pinned_fixture() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/contention-report.txt");
    let pinned = std::fs::read_to_string(fixture).expect("fixture");
    assert_eq!(trial().render().expect("renders"), pinned);
}

#[test]
fn contended_runs_stay_correct_and_are_never_faster_than_alone() {
    let trial = trial();
    assert_eq!(trial.without.contention, Contention::None);
    assert_eq!(trial.with.len(), 2, "both measured profiles");
    for (profile, experiment) in &trial.with {
        assert!(matches!(experiment.contention, Contention::Measured(_)));
        for (key, runs) in &experiment.holdout {
            for (slowed, alone) in runs.iter().zip(&trial.without.holdout[key]) {
                let what = format!("{profile} {key:?} {}", slowed.workload);
                assert!(slowed.outcome.violations.is_empty(), "{what}");
                assert_eq!(
                    slowed.outcome.latency.len(),
                    alone.outcome.latency.len(),
                    "{what}: every job passed"
                );
                assert!(
                    slowed.outcome.useful_ms >= alone.outcome.useful_ms,
                    "{what}"
                );
            }
        }
    }
}

#[test]
fn speculation_stays_rolled_back_with_contention() {
    for (profile, experiment) in &trial().with {
        assert_eq!(
            overall(experiment, Arm::Speculative),
            Verdict::Disabled,
            "{profile}"
        );
    }
}
