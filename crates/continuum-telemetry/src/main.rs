//! `continuum-telemetry journal|history|mainline <dir>` prints a snapshot's report;
//! `observations journal|history|mainline <dir>` prints its observation lines;
//! `correlate <journal_dir> <history_dir>` compares their timed roles.

use continuum_journal::Journal;
use continuum_telemetry::model::{Config, Snapshot};
use continuum_telemetry::{TelemetryError, history, live, mainline, report};
use std::env;
use std::path::Path;
use std::process::ExitCode;

const USAGE: &str = "usage:
  continuum-telemetry journal <journal_dir>
  continuum-telemetry history <dataset_dir>
  continuum-telemetry mainline <dataset_dir>
  continuum-telemetry observations (journal|history|mainline) <dir>
  continuum-telemetry correlate <journal_dir> <dataset_dir>
reads only; the journal must not be open in another process";

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match a.as_slice() {
        [source @ ("journal" | "history" | "mainline"), dir] => {
            snapshot(source, dir).map(|s| report::render(&s))
        }
        ["observations", source, dir] => {
            snapshot(source, dir).map(|s| report::observations_jsonl(&s))
        }
        ["correlate", journal, data] => snapshot("journal", journal).and_then(|left| {
            let right = snapshot("history", data)?;
            Ok(report::render_correlation(&left, &right))
        }),
        _ => Err(USAGE.to_owned()),
    };
    match result {
        Ok(text) => {
            print!("{text}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("continuum-telemetry: {e}");
            ExitCode::FAILURE
        }
    }
}

fn snapshot(source: &str, dir: &str) -> Result<Snapshot, String> {
    let dir = Path::new(dir);
    let config = Config::default();
    let taken: Result<Snapshot, TelemetryError> = match source {
        "journal" => {
            if !dir.is_dir() {
                return Err(format!("{}: no journal here", dir.display()));
            }
            Journal::open(dir)
                .map_err(TelemetryError::from)
                .and_then(|(journal, _)| live::observe(&journal, config))
        }
        "history" => {
            history::load(dir).map(|(data, digest)| history::observe(&data, &digest, config))
        }
        "mainline" => {
            mainline::load(dir).map(|(data, digest)| mainline::observe(&data, &digest, config))
        }
        _ => return Err(USAGE.to_owned()),
    };
    taken.map_err(|e| e.to_string())
}
