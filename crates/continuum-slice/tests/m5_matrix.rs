//! The M5 scale, failure and recovery matrix (Mill Board #923), asserted on
//! correctness only: timings are reported by `examples/m5_matrix.rs`, never
//! asserted. See `docs/scale-matrix-v1.md`.

mod matrix;
mod slice;

use continuum_bench::compare;
use continuum_bench::workload::{Change, Shape};
use matrix::*;
use slice::support;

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

/// Two changes on one hot path; the second also writes a path of its own.
fn hot_pair() -> Vec<Change> {
    let change = |index, paths: &[&str]| Change {
        index,
        arrival_s: 0,
        paths: paths.iter().map(|p| (*p).to_owned()).collect(),
        gate_cost_s: 1,
    };
    vec![change(0, &["hot"]), change(1, &["hot", "own"])]
}

/// The files one commit writes; `None` removes the path.
type Step<'a> = &'a [(&'a str, Option<String>)];

/// A repository whose main holds `steps`, one commit each on a root commit.
/// Returns its head too.
fn history(steps: &[Step]) -> (support::Repo, String) {
    let repo = support::Repo::new();
    let mut head = repo.commit(None, &[support::put("100644", "base", b"base\n")]);
    for step in steps {
        let files: Vec<support::File> = step
            .iter()
            .map(|(path, bytes)| ("100644", *path, bytes.as_ref().map(|b| b.as_bytes())))
            .collect();
        head = repo.commit(Some(&head), &files);
    }
    (repo, head)
}

#[test]
fn a_legitimate_rebase_replays_the_workload() {
    let w = |index, rev| Some(content(index, rev));
    // Change 1 conflicted on `hot`, so its agent delivered revision 1.
    let (repo, head) = history(&[&[("hot", w(0, 0))], &[("hot", w(1, 1)), ("own", w(1, 1))]]);
    let workload = hot_pair();
    assert!(replays_workload(
        &repo,
        &head,
        &workload,
        &[(0, 0), (1, 1)],
        None
    ));
    // The same history is refused when revision 0 was the one admitted, when
    // the changes landed in the other order, and when one is not accounted for.
    for admitted in [&[(0, 0), (1, 0)][..], &[(1, 1), (0, 0)], &[(1, 1)]] {
        assert!(!replays_workload(&repo, &head, &workload, admitted, None));
    }
}

#[test]
fn a_wrong_revision_overwritten_before_the_tip_is_refused() {
    let w = |index, rev| Some(content(index, rev));
    let second: Step = &[("hot", w(1, 1)), ("own", w(1, 1))];
    let (good, good_head) = history(&[&[("hot", w(0, 0))], second]);
    let (bad, bad_head) = history(&[&[("hot", w(0, 7))], second]);
    assert_eq!(
        good.tree(&good_head),
        bad.tree(&bad_head),
        "the final tree cannot tell them apart"
    );
    let admitted = [(0, 0), (1, 1)];
    let replays = |repo, head: &str| replays_workload(repo, head, &hot_pair(), &admitted, None);
    assert!(replays(&good, &good_head));
    assert!(!replays(&bad, &bad_head));
}

#[test]
fn a_commit_that_writes_anything_else_is_refused() {
    let w = |index, rev| Some(content(index, rev));
    let first: Step = &[("hot", w(0, 0))];
    let second: Step = &[("hot", w(1, 0)), ("own", w(1, 0))];
    let wrong: [&[Step]; 6] = [
        // An extra path, a lost path, a removed path.
        &[first, &[second, &[("other", w(1, 0))]].concat()],
        &[first, &second[..1]],
        &[first, &[second, &[("base", None)]].concat()],
        // Other bytes on one path only, down to a missing newline.
        &[
            first,
            &[("hot", w(1, 0)), ("own", Some("change 1 rev 0".into()))],
        ],
        // A change missing, and a commit too many.
        &[first],
        &[first, second, &[("own", w(1, 1))]],
    ];
    let replays = |steps: &[Step]| {
        let (repo, head) = history(steps);
        replays_workload(&repo, &head, &hot_pair(), &[(0, 0), (1, 0)], None)
    };
    assert!(replays(&[first, second]));
    for steps in wrong {
        assert!(!replays(steps), "{steps:?}");
    }
}

#[test]
fn only_the_named_external_commit_is_left_out() {
    let w = |index, rev| Some(content(index, rev));
    let (repo, outside) = history(&[&[("hot", w(0, 0))], &[("EXTERNAL.md", Some("x\n".into()))]]);
    let bytes = content(1, 1);
    let head = repo.commit(
        Some(&outside),
        &[
            support::put("100644", "hot", bytes.as_bytes()),
            support::put("100644", "own", bytes.as_bytes()),
        ],
    );
    let replays = |external: Option<&str>| {
        replays_workload(&repo, &head, &hot_pair(), &[(0, 0), (1, 1)], external)
    };
    assert!(replays(Some(&outside)));
    assert!(!replays(None));
}
