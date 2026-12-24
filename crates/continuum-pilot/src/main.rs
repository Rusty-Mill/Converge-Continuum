//! List what holds each pull request a pilot plan names. Reads only.

use continuum_merge::GhCli;
use continuum_pilot::{Plan, preflight, render};
use std::error::Error;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

const USAGE: &str = "usage: continuum-pilot preflight <plan.json>";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.as_slice() {
        [command, plan] if command == "preflight" => run(plan),
        _ => Err(USAGE.into()),
    };
    match result {
        Ok(report) => {
            print!("{report}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("continuum-pilot: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(path: &str) -> Result<String, Box<dyn Error>> {
    let plan = Plan::from_json(&std::fs::read_to_string(path)?)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let findings = preflight(&plan, GhCli, now)?;
    Ok(render(&plan, &findings))
}
