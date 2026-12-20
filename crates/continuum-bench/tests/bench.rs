//! The frozen baseline, the pinned workload and the comparator rules.

use continuum_bench::compare::{
    self, Distribution, Incomparable, MetricId, Pin, Provenance, Role, Series, Unit,
};
use continuum_bench::frozen::{self, Frozen, Paths};
use continuum_bench::workload::{self, Empirical, Shape, Spec};
use std::collections::BTreeMap;
use std::fs;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join(name);
    fs::read_to_string(path).expect("fixture")
}

fn frozen() -> Frozen {
    Frozen::load(&Paths::in_repo(&root())).expect("frozen baseline loads")
}

fn pinned_spec() -> Spec {
    Spec {
        seed: 919,
        changes: NonZeroU32::new(24).expect("non-zero"),
        shared_paths: NonZeroU32::new(2).expect("non-zero"),
    }
}

#[test]
fn frozen_baseline_reproduces_its_reference() {
    assert_eq!(frozen().render(), fixture("reference.txt"));
}

#[test]
fn baseline_series_matches_the_history_report() {
    // The enrichment's own pinned report states these p50s.
    let series = frozen().series();
    let p50 = |name: &str| {
        series
            .metrics
            .iter()
            .find(|(id, _)| id.name == name && id.provenance == Provenance::Observed)
            .and_then(|(_, d)| d.p50)
    };
    assert_eq!(p50("pr_elapsed"), Some(2 * 3600 + 47 * 60 + 39));
    assert_eq!(p50("integration_latency"), Some(9 * 60 + 58));
    assert_eq!(p50("queue_entries"), Some(1));
}

#[test]
fn pinned_workload_reproduces_byte_for_byte() {
    let f = frozen();
    let empirical = Empirical::from_frozen(&f).expect("observed distributions");
    let matched = workload::generate(&pinned_spec(), &empirical);
    assert_eq!(matched.to_jsonl(), fixture("workload-919-24-2.jsonl"));
    assert_eq!(matched.disjoint.overlapping_pairs(), 0);
    assert!(matched.overlapping.overlapping_pairs() > 0);
}

#[test]
fn a_workload_trial_compares_only_with_the_baseline_pinned_to_it() {
    let f = frozen();
    let empirical = Empirical::from_frozen(&f).expect("observed distributions");
    let matched = workload::generate(&pinned_spec(), &empirical);
    let mut trial = f.series();
    trial.label = "trial".into();
    trial.conditions.workload = Some(matched.pin(Shape::Overlapping));
    assert!(
        matches!(
            compare::compare(&f.series(), &trial),
            Err(Incomparable::Workload { .. })
        ),
        "the historical series ran no workload"
    );
    let base = f
        .series_for(&matched, Shape::Overlapping)
        .expect("drawn from this baseline");
    assert_eq!(base.metrics, f.series().metrics, "values unchanged");
    compare::compare(&base, &trial).expect("same cohort and workload");
    let other = f
        .series_for(&matched, Shape::Disjoint)
        .expect("drawn from this baseline");
    assert!(matches!(
        compare::compare(&other, &trial),
        Err(Incomparable::Workload { .. })
    ));
    let foreign = workload::generate(
        &pinned_spec(),
        &Empirical::new("elsewhere".into(), vec![1], vec![1], vec![1]).expect("empirical"),
    );
    assert!(f.series_for(&foreign, Shape::Overlapping).is_none());
}

#[test]
fn baseline_against_itself_has_no_differences_and_zero_deltas() {
    let s = frozen().series();
    let c = compare::compare(&s, &s).expect("comparable");
    assert!(c.differences.is_empty());
    assert!(c.rows.iter().all(|r| r.p50_delta().is_none_or(|d| d == 0)));
    assert!(compare::render(&c).contains("declared confounders:"));
}

fn series(cohort: &str, workload: Option<&str>) -> Series {
    Series {
        label: "s".into(),
        conditions: compare::Conditions {
            cohort: Pin {
                id: cohort.into(),
                sha256: "00".into(),
            },
            workload: workload.map(|w| Pin {
                id: w.into(),
                sha256: "11".into(),
            }),
            policy: BTreeMap::from([("queue".into(), "github".into())]),
            environment: BTreeMap::from([("os".into(), "linux".into())]),
            commands: vec!["run".into()],
        },
        metrics: BTreeMap::new(),
    }
}

fn id(name: &str, unit: Unit, provenance: Provenance) -> MetricId {
    MetricId {
        name: name.into(),
        unit,
        provenance,
    }
}

fn dist(values: Vec<i64>) -> Distribution {
    Distribution::of(values, 0, BTreeMap::new())
}

#[test]
fn refuses_a_different_cohort_or_workload() {
    let b = series("a", None);
    assert!(matches!(
        compare::compare(&b, &series("b", None)),
        Err(Incomparable::Cohort { .. })
    ));
    assert!(matches!(
        compare::compare(&b, &series("a", Some("w"))),
        Err(Incomparable::Workload { .. })
    ));
}

#[test]
fn observed_never_pairs_with_estimated_nor_elapsed_with_integration() {
    let mut b = series("a", None);
    let mut t = series("a", None);
    let observed = id("rework", Unit::Count, Provenance::Observed);
    let estimated = id(
        "rework",
        Unit::Count,
        Provenance::Estimated {
            method: "model".into(),
        },
    );
    b.metrics.insert(observed.clone(), dist(vec![1, 2, 3]));
    b.metrics.insert(
        id("pr_elapsed", Unit::Seconds, Provenance::Observed),
        dist(vec![100]),
    );
    t.metrics.insert(estimated.clone(), dist(vec![0]));
    t.metrics.insert(
        id("integration_latency", Unit::Seconds, Provenance::Observed),
        dist(vec![10]),
    );
    let c = compare::compare(&b, &t).expect("comparable");
    assert_eq!(c.rows.len(), 4, "four distinct metrics, none paired");
    assert!(c.rows.iter().all(|r| r.p50_delta().is_none()));
    assert!(
        c.rows
            .iter()
            .all(|r| r.baseline.is_none() || r.trial.is_none())
    );
    let text = compare::render(&c);
    assert!(text.contains("absent"));
}

#[test]
fn missing_is_kept_apart_from_zero() {
    let missing = BTreeMap::from([("missing_time".to_owned(), 2)]);
    let d = Distribution::of(vec![], 1, missing);
    assert_eq!((d.n, d.not_applicable, d.p50), (0, 1, None));
    assert_eq!(d.missing.get("missing_time"), Some(&2));
}

#[test]
fn policy_differences_are_treatment_and_the_rest_confounders() {
    let b = series("a", Some("w"));
    let mut t = series("a", Some("w"));
    t.conditions
        .policy
        .insert("queue".into(), "continuum".into());
    t.conditions
        .environment
        .insert("os".into(), "windows".into());
    t.conditions.commands = vec!["run --other".into()];
    let both = id("pr_elapsed", Unit::Seconds, Provenance::Observed);
    let mut bb = b.clone();
    bb.metrics.insert(both.clone(), dist(vec![100, 200, 300]));
    t.metrics.insert(both.clone(), dist(vec![50, 60, 70]));
    let c = compare::compare(&bb, &t).expect("comparable");
    let roles: Vec<(Role, &str)> = c
        .differences
        .iter()
        .map(|d| (d.role, d.key.as_str()))
        .collect();
    assert_eq!(
        roles,
        vec![
            (Role::Treatment, "policy.queue"),
            (Role::Confounder, "environment.os"),
            (Role::Confounder, "commands"),
        ]
    );
    let row = c.rows.iter().find(|r| r.id == both).expect("row");
    assert_eq!(row.p50_delta(), Some(-140));
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("mkdir");
    for e in fs::read_dir(from).expect("read_dir") {
        let e = e.expect("entry");
        fs::copy(e.path(), to.join(e.file_name())).expect("copy");
    }
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("continuum-bench-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    dir
}

#[test]
fn refuses_a_tampered_m0_capture_or_sample_table() {
    let paths = Paths::in_repo(&root());
    let dir = scratch("m0");
    copy_dir(&paths.m0, &dir);
    let capture = dir.join("pr1566.numstat");
    let mut bytes = fs::read(&capture).expect("capture");
    bytes.push(b'\n');
    fs::write(&capture, &bytes).expect("tamper");
    let err = frozen::M0::load(&dir).expect_err("tampered capture refused");
    assert!(
        err.to_string().starts_with("pr1566.numstat: sha256"),
        "{err}"
    );

    copy_dir(&paths.m0, &dir);
    let table = dir.join("samples.tsv");
    let text = fs::read_to_string(&table)
        .expect("table")
        .replace("\t345\t", "\t346\t");
    fs::write(&table, text).expect("tamper");
    let err = frozen::M0::load(&dir).expect_err("tampered table refused");
    assert!(err.to_string().starts_with("samples.tsv: sha256"), "{err}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn refuses_a_history_dataset_other_than_the_pinned_one() {
    let mut paths = Paths::in_repo(&root());
    let dir = scratch("history");
    copy_dir(&paths.history, &dir);
    let manifest = dir.join("manifest.json");
    let text = fs::read_to_string(&manifest).expect("manifest") + "\n";
    fs::write(&manifest, text).expect("tamper");
    paths.history = dir.clone();
    let err = Frozen::load(&paths).expect_err("other dataset refused");
    assert!(
        err.to_string().starts_with("history manifest.json: sha256"),
        "{err}"
    );
    let _ = fs::remove_dir_all(&dir);
}
