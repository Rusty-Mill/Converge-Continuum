//! Reproduce the audited M0 sample footprints (#891) with the pinned CLI.
//!
//! `fixtures/m0-2026-11-08/samples.tsv` pins each sample's raw numstat and
//! CLI stdout digests as the #891 report recorded them. The raw captures were
//! re-derived from Rusty Mill with the contract's exact `git diff --numstat`
//! command and match those digests byte for byte.

use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/m0-2026-11-08")
}

fn hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn measure(input: &[u8]) -> Vec<u8> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_continuum-baseline"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start baseline binary");
    child
        .stdin
        .take()
        .expect("open stdin")
        .write_all(input)
        .expect("write sample");
    let output = child.wait_with_output().expect("collect output");
    assert!(output.status.success());
    output.stdout
}

#[test]
fn pinned_m0_samples_reproduce_their_audited_footprints() {
    let table = std::fs::read_to_string(dir().join("samples.tsv")).expect("samples.tsv");
    let rows: Vec<Vec<&str>> = table
        .lines()
        .skip(1)
        .map(|l| l.split('\t').collect())
        .collect();
    assert_eq!(
        rows.len(),
        2,
        "the #891 report reproduced exactly two samples"
    );
    for row in rows {
        let [
            pr,
            _parent,
            _merge,
            raw,
            stdout,
            paths,
            binary,
            added,
            deleted,
        ] = row[..]
        else {
            panic!("samples.tsv row has {} fields", row.len());
        };
        let capture = std::fs::read(dir().join(format!("pr{pr}.numstat"))).expect("capture");
        assert_eq!(hex(&capture), raw, "PR {pr} raw capture");
        let out = measure(&capture);
        assert_eq!(hex(&out), stdout, "PR {pr} CLI stdout");
        let expected = format!(
            "paths={paths}\nbinary_paths={binary}\nlines_added={added}\nlines_deleted={deleted}\n"
        );
        assert_eq!(String::from_utf8(out).expect("utf-8"), expected, "PR {pr}");
    }
}
