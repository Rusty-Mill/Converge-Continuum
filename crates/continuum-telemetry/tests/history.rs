//! Historical snapshots over the pinned #991 dataset.

use continuum_history::dataset::Dataset;
use continuum_history::metrics::Metric as H;
use continuum_telemetry::findings::{self, Kind};
use continuum_telemetry::history;
use continuum_telemetry::model::{Basis, Clock, Config, Metric, Source, Subject, Value};
use continuum_telemetry::report;
use std::fs;
use std::path::{Path, PathBuf};

const MANIFEST_SHA256: &str = "f9257e7f528a6023279dc4b0d8b5211bae75f6322387ea66245639e62ad6f166";

fn dataset_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../continuum-history/fixtures/rusty-mill-2026w50")
}

fn snapshot() -> continuum_telemetry::model::Snapshot {
    let (data, digest) = history::load(&dataset_dir()).expect("load pinned dataset");
    history::observe(&data, &digest, Config::default())
}

#[test]
fn pinned_snapshot_reproduces_its_report() {
    let s = snapshot();
    assert_eq!(
        s.basis,
        Basis::History {
            dataset: "rusty-mill-2026w50".into(),
            manifest_sha256: MANIFEST_SHA256.into(),
        }
    );
    let pinned =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/rusty-mill-2026w50/report.txt");
    // A Windows checkout may convert line endings; the report itself uses `\n`.
    let expected = fs::read_to_string(pinned)
        .expect("pinned report")
        .replace("\r\n", "\n");
    assert_eq!(report::render(&s), expected);
}

#[test]
fn observations_keep_record_provenance_revision_and_units() {
    let s = snapshot();
    let first = &s.observations[0];
    assert_eq!(first.metric, Metric::History(H::PrElapsed));
    assert_eq!(first.subject, Subject::Pr(2036));
    assert_eq!(
        first.source,
        Source::History {
            file: "prs.jsonl",
            record: 2036
        }
    );
    assert_eq!(
        first.revision.as_deref(),
        Some("9d6bf9f8ead9b7a225db398c28c5578fe67a103a")
    );
    assert_eq!(first.clock, Some(Clock::GitHub));
    // Seconds become milliseconds; counts stay counts and carry no clock.
    let st = findings::stats(&s, Metric::History(H::CiExecution));
    assert_eq!(st.p50, Some(545_000));
    assert_eq!(st.missing.get("later_attempt"), Some(&9));
    let rewrites = s
        .observations
        .iter()
        .find(|o| o.metric == Metric::History(H::HeadRewrites))
        .expect("rewrites");
    assert_eq!(rewrites.clock, None);
    assert!(matches!(rewrites.value, Value::Measured(_)));
}

#[test]
fn findings_distinguish_observations_from_hypotheses() {
    let s = snapshot();
    let found = findings::findings(&s);
    let churn = found
        .iter()
        .find(|f| f.rule == "churn_cause")
        .expect("churn hypothesis");
    assert_eq!(churn.kind, Kind::Hypothesis);
    assert_eq!(churn.metric, Metric::History(H::QueueEjections));
    let observed = found
        .iter()
        .find(|f| f.rule == "repeat_share" && f.metric == churn.metric)
        .expect("churn observation");
    assert_eq!(observed.kind, Kind::Observed);
    assert_eq!(observed.support_total, 67);
    // Review-ready to merge is end to end, so it is never compared as waiting.
    assert!(
        !found
            .iter()
            .any(|f| f.metric == Metric::History(H::ReviewReadyToMerge)
                && f.rule == "wait_over_work")
    );
    for f in found.iter().filter(|f| f.rule != "wait_over_work") {
        for &i in &f.support {
            assert_eq!(s.observations[i].metric, f.metric, "{}", f.rule);
        }
    }
}

#[test]
fn a_tampered_record_file_is_refused() {
    let dir = std::env::temp_dir().join(format!("continuum-telemetry-h-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("mkdir");
    for f in ["manifest.json", "prs.jsonl", "runs.jsonl"] {
        fs::copy(dataset_dir().join(f), dir.join(f)).expect("copy");
    }
    let prs = dir.join("prs.jsonl");
    let mut text = fs::read_to_string(&prs).expect("read");
    text.push('\n');
    fs::write(&prs, text).expect("write");
    let refused = history::load(&dir).is_err();
    let _ = fs::remove_dir_all(&dir);
    assert!(refused);
}

#[test]
fn correlation_lines_up_roles_across_sources() {
    let s = snapshot();
    let (data, _) = history::load(&dataset_dir()).expect("load");
    let other = history::observe(&data, "other", Config::default());
    let rows = report::correlate(&s, &other);
    let roles: Vec<&str> = rows.iter().map(|r| r.role.name()).collect();
    assert_eq!(roles, ["wait", "work", "integration"]);
    assert_eq!(rows[1].left, rows[1].right);
    let _ = Dataset::load(&dataset_dir()).expect("dataset loads independently");
}
