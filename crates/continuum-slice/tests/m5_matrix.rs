//! The M5 scale, failure and recovery matrix (Mill Board #923), asserted on
//! correctness only: timings are reported by `examples/m5_matrix.rs`, never
//! asserted. See `docs/scale-matrix-v1.md`.

mod matrix;
mod slice;

use continuum_bench::compare;
use continuum_bench::workload::Shape;
use matrix::*;
use std::collections::BTreeSet;

/// A small frozen workload, fast enough for CI: 6 changes, 2 hot paths, a
/// quarter of a millisecond per workload second.
fn bench() -> Bench {
    Bench::load(923, 6, 2)
}

const US_PER_S: u64 = 250;

fn trial(shape: Shape, fault: Fault) -> TrialRun {
    let run = matrix::run(
        &bench(),
        Trial {
            shape,
            fault,
            us_per_s: US_PER_S,
        },
    );
    for (what, ok) in &run.correctness {
        assert!(
            ok,
            "{} {}: {what}\n{:#?}",
            shape.name(),
            fault.name(),
            run.notes
        );
    }
    assert_eq!(run.integrations, run.changes);
    run
}

#[test]
fn disjoint_changes_integrate_without_rebases() {
    let run = trial(Shape::Disjoint, Fault::None);
    assert!(run.rebases.iter().all(|r| *r == 0), "{:?}", run.rebases);
}

#[test]
fn overlapping_changes_are_rebased_by_their_agents() {
    let run = trial(Shape::Overlapping, Fault::None);
    assert!(
        run.rebases.iter().sum::<i64>() > 0,
        "hot paths conflict on a moved head"
    );
}

#[test]
fn a_restart_with_validations_in_flight_loses_nothing() {
    let run = trial(Shape::Overlapping, Fault::Restart);
    assert!(
        run.notes.iter().any(|n| n.starts_with("restart:")),
        "{:?}",
        run.notes
    );
}

#[test]
fn a_lost_lease_is_run_elsewhere_and_its_late_result_discarded() {
    let run = trial(Shape::Disjoint, Fault::LostLease);
    assert!(
        run.endings.get("aborted").copied().unwrap_or(0) >= 1,
        "{:?}",
        run.endings
    );
}

#[test]
fn a_stale_ref_diverges_and_the_external_commit_is_kept() {
    let run = trial(Shape::Disjoint, Fault::StaleRef);
    assert!(
        run.notes.iter().any(|n| n.contains("diverged")),
        "{:?}",
        run.notes
    );
}

#[test]
fn a_partition_after_send_is_recovered_without_resending() {
    let run = trial(Shape::Overlapping, Fault::Partition);
    assert!(
        run.notes.iter().any(|n| n.starts_with("recovered")),
        "{:?}",
        run.notes
    );
    assert_eq!(run.updates_sent, run.changes);
}

#[test]
fn repeated_delivery_runs_and_records_everything_once() {
    // Duplicates of arrivals, definitions, submissions, promotions and
    // integration records are asserted inside the run; the totals here.
    let run = trial(Shape::Disjoint, Fault::Repeat);
    assert_eq!(run.updates_sent, run.changes, "one update per change");
    assert!(run.validations.iter().all(|v| *v >= 1));
}

#[test]
fn trials_compare_with_the_frozen_baseline_and_each_other() {
    let bench = bench();
    let env = environment();
    let base_run = trial(Shape::Disjoint, Fault::None);
    let faulted = trial(Shape::Disjoint, Fault::Repeat);
    let reference = series(&bench, &base_run, &env);
    let other = series(&bench, &faulted, &env);
    let frozen = bench
        .frozen
        .series_for(&bench.matched, Shape::Disjoint)
        .expect("workload drawn from the frozen baseline");
    let c = compare::compare(&frozen, &reference).expect("same cohort and workload");
    let paired = c
        .rows
        .iter()
        .find(|r| r.id.name == "integration_latency" && r.baseline.is_some() && r.trial.is_some())
        .expect("observed latency pairs with the baseline");
    assert!(paired.p50_delta().is_some());
    assert!(
        c.rows
            .iter()
            .filter(|r| r.id.name == "integration_latency")
            .any(|r| r.baseline.is_none()),
        "the estimate never pairs with an observed baseline value"
    );
    let c = compare::compare(&reference, &other).expect("same workload");
    assert!(
        c.differences
            .iter()
            .any(|d| d.key == "policy.fault" && d.role == compare::Role::Treatment)
    );
}

#[test]
fn only_a_full_replay_of_the_frozen_workload_matches_it() {
    let bench = bench();
    for shape in [Shape::Disjoint, Shape::Overlapping] {
        let workload = &bench.matched.get(shape).changes;
        let steps: Vec<_> = workload
            .iter()
            .map(|c| (c.index, written(c).into_iter().collect::<BTreeSet<_>>()))
            .collect();
        assert!(replays_workload(workload, &steps));
        let mut reordered = steps.clone();
        reordered.reverse();
        assert!(replays_workload(workload, &reordered), "any serial order");

        let mut extra_path = steps.clone();
        extra_path[0].1.insert("not/in/the/workload".into());
        let mut lost_path = steps.clone();
        lost_path[0].1.pop_first();
        let mut twice = steps.clone();
        twice.push(steps[0].clone());
        for wrong in [&extra_path, &lost_path, &twice, &steps[1..].to_vec()] {
            assert!(!replays_workload(workload, wrong), "{wrong:?}");
        }
    }
}
