//! `continuum-graph-history capture <history> <clone> <checkout> <out>`
//! `continuum-graph-history check <fixture> <history>`
//!
//! `capture` builds a fixture from a local clone (see `docs/graph-history-v1.md`).
//! `check` reruns a committed fixture offline, requires its outputs to match
//! the pinned ones byte for byte, and prints the report and timings.
use continuum_graph_history::capture::{Options, capture, outputs};
use continuum_graph_history::fixture::Fixture;
use continuum_graph_history::{Error, report, sha256};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["capture", history, clone, checkout, out] => {
            let cargo =
                std::env::var_os("CARGO").map_or_else(|| PathBuf::from("cargo"), PathBuf::from);
            let options = Options {
                history: Path::new(history),
                clone: Path::new(clone),
                checkout: Path::new(checkout),
                out: Path::new(out),
                cargo: &cargo,
            };
            capture(&options).and_then(|_| check(Path::new(out), Path::new(history)))
        }
        ["check", fixture, history] => check(Path::new(fixture), Path::new(history)),
        _ => {
            eprintln!("usage: continuum-graph-history capture <history> <clone> <checkout> <out>");
            eprintln!("       continuum-graph-history check <fixture> <history>");
            return ExitCode::FAILURE;
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn check(dir: &Path, history: &Path) -> Result<(), Error> {
    let fixture = Fixture::load(dir)?;
    let pinned = sha256(&std::fs::read(history.join("manifest.json"))?);
    if pinned != fixture.manifest.history_sha256 {
        return Err(Error::Fixture(
            "history manifest differs from the pinned one".to_owned(),
        ));
    }
    let (files, outcome) = outputs(&fixture)?;
    if files != fixture.outputs {
        return Err(Error::Check(
            "outputs differ from the pinned ones".to_owned(),
        ));
    }
    print!("{}", files["report.txt"]);
    print!("{}", report::timings(&outcome.timings));
    Ok(())
}
