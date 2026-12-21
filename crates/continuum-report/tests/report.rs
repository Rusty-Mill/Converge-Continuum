//! The #924 report over the pinned inputs: reproducible bytes, sections kept
//! apart, and a recommendation that never reaches stage 3.

use continuum_report::matrix::{Matrix, Source};
use continuum_report::verdict::{self, Decision, Status};
use continuum_report::{MATRIX_RUNS, Report, render};
use std::fs;
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn report() -> Report {
    Report::build(&root()).expect("report builds")
}

#[test]
fn report_reproduces_its_pinned_fixture() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/report.txt");
    let pinned = fs::read_to_string(fixture).expect("fixture");
    assert_eq!(render::render(&report()), pinned);
}

#[test]
fn every_pinned_matrix_run_is_read() {
    let r = report();
    assert_eq!(r.matrices.len(), MATRIX_RUNS.len());
    for m in &r.matrices {
        assert_eq!(m.trials.len(), 12, "{}", m.file);
    }
}

#[test]
fn deterministic_and_experimental_sections_stay_apart() {
    let text = render::render(&report());
    let first = |needle: &str| text.find(needle).expect(needle);
    let deterministic = first("== 2 deterministic");
    let experimental = first("== 3 experimental");
    assert!(deterministic < experimental);
    assert!(!text[..experimental].contains("us per workload s"));
}

#[test]
fn the_recommendation_never_reaches_stage_three() {
    let r = report();
    let last = r.stages.last().expect("stages");
    assert!(last.name.starts_with("stage 3"));
    assert_eq!(last.decision, Decision::NoGo);
    assert!(r.stages.iter().skip(1).all(|s| s.decision != Decision::Go));
}

#[test]
fn a_changed_matrix_file_is_refused() {
    let dir = std::env::temp_dir().join(format!("continuum-report-{}", std::process::id()));
    let fixtures = dir.join("crates/continuum-report/fixtures");
    fs::create_dir_all(&fixtures).expect("dir");
    // Only the matrix pins are under test: point the frozen inputs at the repo.
    for sub in [
        "crates/continuum-baseline/fixtures",
        "crates/continuum-history/fixtures",
        "crates/continuum-replay/fixtures",
    ] {
        let target = dir.join(sub);
        fs::create_dir_all(target.parent().expect("parent")).expect("dir");
        copy_dir(&root().join(sub), &target);
    }
    for pinned in MATRIX_RUNS {
        let file = pinned.file;
        let src = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures")
            .join(file);
        let mut bytes = fs::read(src).expect("read");
        bytes.push(b'\n');
        fs::write(fixtures.join(file), bytes).expect("write");
    }
    let e = Report::build(&dir).expect_err("refused");
    assert!(e.to_string().contains("differs from its pin"), "{e}");
    fs::remove_dir_all(&dir).expect("cleanup");
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("dir");
    for entry in fs::read_dir(from).expect("read dir") {
        let entry = entry.expect("entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("type").is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).expect("copy");
        }
    }
}

#[test]
fn the_historical_fixtures_cannot_produce_go() {
    let r = report();
    let historical: Vec<Matrix> = r
        .matrices
        .iter()
        .filter(|m| matches!(m.source, Source::Historical { .. }))
        .cloned()
        .collect();
    assert!(!historical.is_empty());
    let c = verdict::correctness(&r.arms, &historical);
    assert_eq!(c.status, Status::Insufficient);
    let mut criteria = r.criteria.clone();
    for k in &mut criteria {
        if k.name == "correctness" {
            *k = c.clone();
        }
    }
    assert!(
        verdict::stages(&criteria)
            .iter()
            .all(|s| s.decision == Decision::NoGo)
    );
}

#[test]
fn the_exact_source_run_covers_every_cell() {
    let r = report();
    let exact: Vec<&Matrix> = r
        .matrices
        .iter()
        .filter(|m| matches!(m.source, Source::Exact { .. }))
        .collect();
    assert_eq!(exact.len(), 1);
    assert_eq!(exact[0].evidence().count(), 12);
}
