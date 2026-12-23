//! Mainline snapshots over the pinned #1930 dataset and small built ones.

use continuum_history::mainline::{Dataset, Landing, MainRun, Manifest, Revert, Target};
use continuum_history::time::DAY;
use continuum_telemetry::findings::{self, Kind};
use continuum_telemetry::mainline;
use continuum_telemetry::model::{
    Basis, Clock, Config, Coverage, MainlineMetric as M, Metric, Observation, Snapshot, Source,
    Subject, Value,
};
use continuum_telemetry::report;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

fn crate_dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn dataset_dir() -> PathBuf {
    crate_dir().join("../continuum-history/fixtures/converge-continuum-2026w51")
}

fn pinned() -> Snapshot {
    let (data, digest) = mainline::load(&dataset_dir()).expect("load pinned dataset");
    mainline::observe(&data, &digest, Config::default())
}

/// The observation of `metric` whose revision starts with `sha`.
fn of<'a>(s: &'a Snapshot, metric: M, sha: &str) -> &'a Observation {
    s.of(Metric::Mainline(metric))
        .map(|(_, o)| o)
        .find(|o| o.revision.as_deref().is_some_and(|r| r.starts_with(sha)))
        .expect("observation")
}

/// Landings `a`, `b`, … one hour apart, each with the given run conclusion.
fn dataset(conclusions: &[&str], reverts: &[(usize, usize)], captured_after: i64) -> Dataset {
    let sha = |i: usize| format!("{i:040x}");
    let landings: Vec<Landing> = (1..=conclusions.len())
        .map(|i| Landing {
            sha: sha(i),
            parent: Some(sha(i - 1)),
            landed_at: i as i64 * 3600,
            pr: None,
            contains: Vec::new(),
            reverts: reverts
                .iter()
                .filter(|(by, _)| *by == i)
                .map(|(_, target)| Revert {
                    by: sha(i),
                    target: Target::Commit(sha(*target)),
                })
                .collect(),
        })
        .collect();
    let runs = conclusions
        .iter()
        .zip(1..)
        .map(|(c, i)| MainRun {
            id: i as u64,
            workflow_id: 1,
            head_sha: sha(i),
            attempt: 1,
            created_at: None,
            updated_at: None,
            conclusion: Some((*c).to_owned()),
            step_failed: (*c == "failure").then_some(true),
        })
        .collect();
    let manifest = Manifest {
        dataset: "built".into(),
        repo: "o/r".into(),
        branch: "main".into(),
        tip: sha(conclusions.len()),
        window_start: 0,
        captured_at: captured_after,
        follow_up_days: 1,
        unlinked_runs: 0,
        pages: Vec::new(),
        files: BTreeMap::new(),
    };
    Dataset::new(manifest, landings, runs).expect("consistent")
}

/// A snapshot of [`dataset`].
fn built(conclusions: &[&str], reverts: &[(usize, usize)], captured_after: i64) -> Snapshot {
    let data = dataset(conclusions, reverts, captured_after);
    mainline::observe(&data, "digest", Config::default())
}

#[test]
fn pinned_snapshot_reproduces_its_report() {
    let s = pinned();
    assert!(matches!(&s.basis, Basis::History { dataset, .. }
        if dataset == "converge-continuum-2026w51"));
    let path = crate_dir().join("fixtures/converge-continuum-2026w51/report.txt");
    // A Windows checkout may convert line endings; the report itself uses `\n`.
    let expected = fs::read_to_string(path)
        .expect("pinned report")
        .replace("\r\n", "\n");
    assert_eq!(report::render(&s), expected);
}

#[test]
fn a_regression_cites_its_records_and_the_integrated_revision() {
    let s = pinned();
    // PR #31 landed a duplicate workspace member; PR #36 fixed it forward.
    let sha = "e47dc8be0bb79769f104f9e700d288d69a8f709b";
    let broke = of(&s, M::CiBreak, sha);
    assert_eq!(broke.value, Value::Class("new_failure"));
    assert_eq!(broke.revision.as_deref(), Some(sha));
    assert_eq!(broke.subject, Subject::Landing(sha.into()));
    let Source::Mainline { landings, runs } = &broke.source else {
        panic!("{:?}", broke.source);
    };
    assert_eq!(landings.len(), 2, "its predecessor and itself");
    assert_eq!(landings[1], sha);
    assert!(runs.contains(&50081136525));
    assert_eq!(of(&s, M::Recovery, sha).value, Value::Class("fix_forward"));
    let green = of(&s, M::TimeToPassingLanding, sha);
    assert_eq!(green.value, Value::Measured(12_911_000));
    assert_eq!(green.clock, Some(Clock::GitCommitter));
    let Source::Mainline { landings, .. } = &green.source else {
        panic!("{:?}", green.source);
    };
    assert!(landings[1].starts_with("1e0ac42"), "{landings:?}");
    let lines = report::observations_jsonl(&s);
    assert!(lines.contains(&format!(
        "\"subject\":{{\"landing\":\"{sha}\"}},\"value\":{{\"class\":\"new_failure\"}}"
    )));
}

#[test]
fn what_was_not_observed_is_missing() {
    let s = pinned();
    // Jobs of this run never started (Actions billing), so it says nothing about the code.
    let label = |m, sha| match of(&s, m, sha).value {
        Value::Missing(m) => m.label(),
        ref v => panic!("{v:?}"),
    };
    assert_eq!(label(M::MainCi, "00ffa4c"), "no_step_failed");
    assert_eq!(label(M::CiBreak, "00ffa4c"), "no_step_failed");
    // Still running, and landed minutes before the capture.
    assert_eq!(label(M::MainCi, "7f88e11"), "run_unfinished");
    assert_eq!(label(M::Reverts, "7f88e11"), "follow_up_open");
    // Reverts named inside a PR that landed them together are not regressions.
    let old = of(&s, M::Reverts, "4f052d2");
    assert_eq!(old.value, Value::Measured(0));
}

#[test]
fn causes_are_hypotheses_over_the_observed_evidence() {
    let s = built(
        &["success", "failure", "success"],
        &[(3, 2)],
        3600 + DAY, // only the first landing was followed up
    );
    let found = findings::findings(&s);
    let kind = |rule| {
        let f = found.iter().find(|f| f.rule == rule).expect(rule);
        (f.kind, f.support.clone(), f.statement.clone())
    };
    for (seen, cause) in [
        ("main_broken", "main_broken_cause"),
        ("reverted", "reverted_cause"),
    ] {
        let (observed, cited, statement) = kind(seen);
        assert_eq!(observed, Kind::Observed);
        assert!(
            statement.contains(&format!("{:040x}", 2)[..12]),
            "{statement}"
        );
        let (hypothesis, same, _) = kind(cause);
        assert_eq!((hypothesis, same), (Kind::Hypothesis, cited));
    }
    let two = format!("{:040x}", 2);
    assert_eq!(of(&s, M::Recovery, &two).value, Value::Class("revert"));
    let reverts = of(&s, M::Reverts, &two);
    assert_eq!(reverts.value, Value::Measured(1));
    let Source::Mainline { landings, runs } = &reverts.source else {
        panic!("{:?}", reverts.source);
    };
    assert_eq!(landings, &[two, format!("{:040x}", 3)]);
    assert!(runs.is_empty(), "a revert rests on commits, not CI");
}

#[test]
fn a_recovery_cites_every_landing_up_to_the_green_one() {
    // 3 reverts 2 but stays red; 4 passes.
    let conclusions = ["success", "failure", "failure", "success", "success"];
    let s = built(&conclusions, &[(3, 2)], 30 * DAY);
    let sha = |i: usize| format!("{i:040x}");
    for metric in [M::Recovery, M::TimeToPassingLanding] {
        let want = Source::Mainline {
            landings: vec![sha(2), sha(3), sha(4)],
            runs: vec![2, 3, 4],
        };
        assert_eq!(of(&s, metric, &sha(2)).source, want);
    }
    assert_eq!(of(&s, M::Recovery, &sha(2)).value, Value::Class("revert"));
    // Still red rests on every later landing not having passed.
    let s = built(&conclusions[..3], &[], 30 * DAY);
    let Source::Mainline { landings, .. } = &of(&s, M::Recovery, &sha(2)).source else {
        panic!("mainline source");
    };
    assert_eq!(landings, &[sha(2), sha(3)]);
}

#[test]
fn time_to_passing_landing_ignores_when_the_runs_finished() {
    // Landings 1 h apart whose runs were last updated days later and far apart.
    let conclusions = ["success", "failure", "success"];
    let at = |runs: [i64; 3]| {
        let mut data = dataset(&conclusions, &[], 30 * DAY);
        for (run, t) in data.runs.iter_mut().zip(runs) {
            run.created_at = Some(t - 60);
            run.updated_at = Some(t);
        }
        mainline::observe(&data, "digest", Config::default())
    };
    let broke = format!("{:040x}", 2);
    for runs in [[4_000, 8_000, 12_000], [4_000, 2 * DAY, 9 * DAY]] {
        let s = at(runs);
        let gap = of(&s, M::TimeToPassingLanding, &broke);
        assert_eq!(gap.value, Value::Measured(3_600_000));
        assert_eq!(gap.clock, Some(Clock::GitCommitter));
        // The time CI took to turn green is declared absent, never estimated.
        assert!(s.coverage.iter().any(|(area, c)| {
            *area == "elapsed time until CI was green" && matches!(c, Coverage::NotRecorded(_))
        }));
    }
}

#[test]
fn a_green_mainline_reports_no_regression_finding() {
    let s = built(&["success"; 6], &[], 30 * DAY);
    assert_eq!(findings::findings(&s), Vec::new());
    assert!(
        s.of(Metric::Mainline(M::Reverts))
            .all(|(_, o)| o.value == Value::Measured(0))
    );
}
