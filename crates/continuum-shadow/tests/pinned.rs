//! The pinned shadow run still gives its pinned report.

use continuum_shadow::record::{Decision, load};
use continuum_shadow::report::render;
use std::path::Path;

#[test]
fn the_pinned_run_reproduces_its_report() {
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    let run = here.join("fixtures/2026-12-24");
    let mut records = load(&run.join("live.jsonl")).expect("live records");
    records.extend(load(&run.join("merged.jsonl")).expect("merged records"));
    assert!(
        records
            .iter()
            .all(|r| !matches!(r.decision, Decision::Error { .. })),
        "a pinned run holds decisions, not failures to decide"
    );
    let m5 = continuum_report::Report::build(&here.join("../..")).expect("pinned M5 inputs");
    let pinned = std::fs::read_to_string(run.join("report.txt")).expect("pinned report");
    assert_eq!(render(&records, &m5), pinned);
}
