//! `continuum-bench reference [root]` prints the frozen baseline's reference
//! text; `continuum-bench workload <seed> <changes> <shared_paths> [root]`
//! prints a matched workload pair as JSON lines. `root` is the workspace root
//! holding the pinned fixtures (default: the current directory).

use continuum_bench::frozen::{Frozen, Paths};
use continuum_bench::workload::{self, Empirical, Spec};
use std::num::NonZeroU32;
use std::path::Path;
use std::process::ExitCode;

const USAGE: &str = "usage: continuum-bench reference [root]\n       continuum-bench workload <seed> <changes> <shared_paths> [root]";

fn load(root: Option<&String>) -> Result<Frozen, String> {
    let root = Path::new(root.map_or(".", String::as_str));
    Frozen::load(&Paths::in_repo(root)).map_err(|e| e.to_string())
}

fn positive(name: &str, text: &str) -> Result<NonZeroU32, String> {
    text.parse()
        .map_err(|_| format!("{name} must be a positive integer, got {text:?}"))
}

fn run(args: &[String]) -> Result<String, String> {
    match args {
        [cmd, rest @ ..] if cmd == "reference" && rest.len() <= 1 => {
            Ok(load(rest.first())?.render())
        }
        [cmd, seed, changes, shared, rest @ ..] if cmd == "workload" && rest.len() <= 1 => {
            let spec = Spec {
                seed: seed
                    .parse()
                    .map_err(|_| format!("seed must be a u64, got {seed:?}"))?,
                changes: positive("changes", changes)?,
                shared_paths: positive("shared_paths", shared)?,
            };
            let frozen = load(rest.first())?;
            let empirical = Empirical::from_frozen(&frozen).map_err(|e| e.to_string())?;
            Ok(workload::generate(&spec, &empirical).to_jsonl())
        }
        _ => Err(USAGE.into()),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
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
