//! `continuum-report [root]` prints the M5 comparison and go/no-go over the
//! pinned inputs under `root` (default: the current directory).

use continuum_report::{Report, render};
use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let root = match &args[..] {
        [] => ".",
        [root] => root.as_str(),
        _ => {
            eprintln!("usage: continuum-report [root]");
            return ExitCode::FAILURE;
        }
    };
    match Report::build(Path::new(root)) {
        Ok(report) => {
            print!("{}", render::render(&report));
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
