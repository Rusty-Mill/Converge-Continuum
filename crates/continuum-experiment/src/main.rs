//! `continuum-experiment report [root]` runs the #922 protocol over the frozen
//! baseline under `root` (default: the current directory) and prints the
//! report. `continuum-experiment contention [root]` reruns it with the
//! contention measured for #1933 and prints what changes, and
//! `continuum-experiment predictor [root]` runs the #1932 cost predictor trial.

use continuum_bench::frozen::{Frozen, Paths};
use continuum_experiment::{contention_trial, predictor_trial, run};
use std::path::Path;
use std::process::ExitCode;

const USAGE: &str = "usage: continuum-experiment <report|contention|predictor> [root]";

fn load(root: &Path) -> Result<Frozen, String> {
    Frozen::load(&Paths::in_repo(root)).map_err(|e| e.to_string())
}

fn report(root: &Path) -> Result<String, String> {
    let frozen = load(root)?;
    let experiment = run::run(&frozen).map_err(|e| e.to_string())?;
    experiment.render(&frozen).map_err(|e| e.to_string())
}

fn contention(root: &Path) -> Result<String, String> {
    let samples = contention_trial::samples(root).map_err(|e| e.to_string())?;
    let trial = contention_trial::run(&load(root)?, samples).map_err(|e| e.to_string())?;
    trial.render().map_err(|e| e.to_string())
}

fn predictor(root: &Path) -> Result<String, String> {
    let trial = predictor_trial::run(&load(root)?).map_err(|e| e.to_string())?;
    Ok(trial.render())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let root = Path::new(args.get(1).map_or(".", String::as_str));
    let result = match args.first().map(String::as_str) {
        Some("report") if args.len() <= 2 => report(root),
        Some("contention") if args.len() <= 2 => contention(root),
        Some("predictor") if args.len() <= 2 => predictor(root),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::FAILURE;
        }
    };
    match result {
        Ok(text) => {
            print!("{text}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
