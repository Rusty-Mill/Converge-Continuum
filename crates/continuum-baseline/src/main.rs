//! Summarize a Git numstat capture for the Rusty Mill baseline.

use std::io::{self, BufRead};
use std::process::ExitCode;

#[derive(Debug, Default, PartialEq, Eq)]
struct Footprint {
    paths: usize,
    binary_paths: usize,
    lines_added: u128,
    lines_deleted: u128,
}

fn measure(input: impl BufRead) -> Result<Footprint, String> {
    let mut footprint = Footprint::default();
    for (index, line) in input.split(b'\n').enumerate() {
        let row = index + 1;
        let line = line.map_err(|error| format!("could not read row {row}: {error}"))?;
        let mut fields = line.splitn(3, |byte| *byte == b'\t');
        let (Some(added), Some(deleted), Some(path)) =
            (fields.next(), fields.next(), fields.next())
        else {
            return Err(format!("row {row}: expected Git numstat counts and path"));
        };
        if path.is_empty() || path == b"\r" {
            return Err(format!("row {row}: missing path"));
        }

        footprint.paths += 1;
        if added == b"-" && deleted == b"-" {
            footprint.binary_paths += 1;
        } else {
            footprint.lines_added += u128::from(parse_count(added, row)?);
            footprint.lines_deleted += u128::from(parse_count(deleted, row)?);
        }
    }
    Ok(footprint)
}

fn parse_count(bytes: &[u8], row: usize) -> Result<u64, String> {
    let invalid_count = || format!("row {row}: invalid Git numstat line count");
    if let Ok(count) = str::from_utf8(bytes)
        && bytes.iter().all(u8::is_ascii_digit)
    {
        return count.parse().map_err(|_| invalid_count());
    }
    Err(invalid_count())
}

fn main() -> ExitCode {
    match measure(io::stdin().lock()) {
        Ok(footprint) => {
            println!("paths={}", footprint.paths);
            println!("binary_paths={}", footprint.binary_paths);
            println!("lines_added={}", footprint.lines_added);
            println!("lines_deleted={}", footprint.lines_deleted);
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
