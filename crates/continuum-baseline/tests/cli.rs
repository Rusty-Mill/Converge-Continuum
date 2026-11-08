//! Exercise the baseline tool through its stdin and stdout interface.

use std::io::Write;
use std::process::{Command, Output, Stdio};

fn run(fixture: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_continuum-baseline"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start baseline binary");

    child
        .stdin
        .take()
        .expect("open stdin")
        .write_all(fixture)
        .expect("write fixture");
    child.wait_with_output().expect("collect baseline output")
}

#[test]
fn measures_text_and_binary_paths() {
    let output = run(include_bytes!("fixtures/mixed.numstat"));
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout)
            .unwrap()
            .replace("\r\n", "\n"),
        "paths=3\nbinary_paths=1\nlines_added=12\nlines_deleted=3\n",
    );
}

#[test]
fn measures_an_empty_diff() {
    let output = run(include_bytes!("fixtures/empty.numstat"));
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout)
            .unwrap()
            .replace("\r\n", "\n"),
        "paths=0\nbinary_paths=0\nlines_added=0\nlines_deleted=0\n",
    );
}

#[test]
fn rejects_invalid_input_without_a_partial_report() {
    let output = run(include_bytes!("fixtures/invalid.numstat"));
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("row 2: invalid Git numstat line count"),
    );
}
