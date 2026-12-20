//! `continuum-experiment report [root]` runs the #922 protocol over the frozen
//! baseline under `root` (default: the current directory) and prints the
//! report.

use continuum_bench::frozen::{Frozen, Paths};
use continuum_experiment::run;
use std::path::Path;
use std::process::ExitCode;

const USAGE: &str = "usage: continuum-experiment report [root]";

fn report(root: &Path) -> Result<String, String> {
    let frozen = Frozen::load(&Paths::in_repo(root)).map_err(|e| e.to_string())?;
    let experiment = run::run(&frozen).map_err(|e| e.to_string())?;
    experiment.render(&frozen).map_err(|e| e.to_string())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let root = match &args[..] {
        [cmd] if cmd == "report" => ".",
        [cmd, root] if cmd == "report" => root.as_str(),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::FAILURE;
        }
    };
    match report(Path::new(root)) {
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
