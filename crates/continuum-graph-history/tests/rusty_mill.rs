//! The committed Rusty Mill fixture, rerun offline: rebuild equivalence, the
//! direct-owner check and pinned answers all hold on real history.
use continuum_graph_history::capture::outputs;
use continuum_graph_history::fixture::Fixture;
use continuum_graph_history::sha256;
use std::path::{Path, PathBuf};

const DATASET: &str = "rusty-mill-2026w50";

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join(DATASET)
}

#[test]
fn real_history_reproduces_its_pinned_answers() {
    let fixture = Fixture::load(&fixture_dir()).expect("load fixture");
    let history = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../continuum-history/fixtures")
        .join(DATASET)
        .join("manifest.json");
    let pinned = sha256(&std::fs::read(history).expect("history manifest"));
    assert_eq!(pinned, fixture.manifest.history_sha256, "history pin");

    let sample = fixture.sample().expect("decode");
    assert_eq!(sample.steps.len(), fixture.revisions.len());
    assert!(sample.steps[0].change.is_none());
    assert!(sample.steps[1..].iter().all(|step| step.change.is_some()));

    // `run` itself fails on any rebuild mismatch or unreached direct owner.
    let (files, outcome) = outputs(&fixture).expect("run");
    assert_eq!(files, fixture.outputs, "answers or report drifted");
    assert_eq!(outcome.answers.len(), sample.steps.len() - 1);
    assert!(outcome.answers.iter().all(|answer| !answer.truncated));
    assert!(outcome.checkpoints >= 2);
}

#[test]
fn a_tampered_file_is_refused() {
    let dir = std::env::temp_dir().join(format!("graph-history-tamper-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    for entry in std::fs::read_dir(fixture_dir()).expect("fixture") {
        let entry = entry.expect("entry");
        std::fs::copy(entry.path(), dir.join(entry.file_name())).expect("copy");
    }
    let path = dir.join("revisions.jsonl");
    let text = std::fs::read_to_string(&path).expect("revisions");
    std::fs::write(&path, text.replacen("\"prs\":[", "\"prs\":[1,", 1)).expect("write");
    let refused = Fixture::load(&dir);
    std::fs::remove_dir_all(&dir).expect("cleanup");
    assert!(refused.is_err());
}
