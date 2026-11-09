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

#[test]
fn measures_crlf_and_an_unterminated_final_row() {
    let output = run(b"12\t0\tsrc/lib.rs\r\n-\t-\timage.bin");
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert_eq!(
        String::from_utf8(output.stdout)
            .unwrap()
            .replace("\r\n", "\n"),
        "paths=2\nbinary_paths=1\nlines_added=12\nlines_deleted=0\n",
    );
}

#[test]
fn sums_counts_beyond_u64_without_truncation() {
    let output = run(b"18446744073709551615\t18446744073709551615\ta\n1\t1\tb\n");
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert_eq!(
        String::from_utf8(output.stdout)
            .unwrap()
            .replace("\r\n", "\n"),
        "paths=2\nbinary_paths=0\nlines_added=18446744073709551616\nlines_deleted=18446744073709551616\n",
    );
}

#[test]
fn rejects_malformed_rows_without_a_partial_report() {
    let cases: &[(&[u8], &str)] = &[
        (b"1\t0", "expected Git numstat counts and path"),
        (b"1\t0\t", "missing path"),
        (b"1\t0\t\r\n", "missing path"),
        (b"\t0\tpath\n", "invalid Git numstat line count"),
        (b"1\t\tpath\n", "invalid Git numstat line count"),
        (b"-1\t0\tpath\n", "invalid Git numstat line count"),
        (b"+1\t0\tpath\n", "invalid Git numstat line count"),
        (b"1\t-\tpath\n", "invalid Git numstat line count"),
        (b"-\t1\tpath\n", "invalid Git numstat line count"),
        (
            b"18446744073709551616\t0\tpath\n",
            "invalid Git numstat line count",
        ),
        (b"\xff\t0\tpath\n", "invalid Git numstat line count"),
        (b"\n", "expected Git numstat counts and path"),
    ];
    for &(bad_row, message) in cases {
        let mut fixture = b"1\t0\tvalid-path\n".to_vec();
        fixture.extend_from_slice(bad_row);
        let output = run(&fixture);
        assert!(!output.status.success(), "accepted {bad_row:?}");
        assert!(output.stdout.is_empty(), "partial report for {bad_row:?}");
        assert_eq!(
            String::from_utf8(output.stderr)
                .unwrap()
                .replace("\r\n", "\n"),
            format!("row 2: {message}\n"),
            "wrong diagnostic for {bad_row:?}",
        );
    }
}
