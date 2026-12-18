//! `continuum-replay run …` replays a history dataset against a local clone;
//! `continuum-replay report …` verifies a replay and prints its report.

use continuum_history::dataset::{Dataset, sha256};
use continuum_replay::record::Replay;
use continuum_replay::replay::{self, Options};
use continuum_replay::repo::Repo;
use continuum_replay::report;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::{env, fs};

const USAGE: &str = "usage:
  continuum-replay run <history_dir> <git_clone> <out_dir> [max_revisions=6] [runs=2]
  continuum-replay report <history_dir> <replay_dir>";

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("run") if (4..=6).contains(&args.len()) => run(&args[1..]),
        Some("report") if args.len() == 3 => show(Path::new(&args[1]), Path::new(&args[2])),
        _ => Err(USAGE.to_owned()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("continuum-replay: {e}");
            ExitCode::FAILURE
        }
    }
}

fn load_history(dir: &Path) -> Result<(Dataset, String), String> {
    let data = Dataset::load(dir).map_err(|e| e.to_string())?;
    let bytes = fs::read(dir.join("manifest.json")).map_err(|e| e.to_string())?;
    Ok((data, sha256(&bytes)))
}

fn show(history: &Path, dir: &Path) -> Result<(), String> {
    let (history, digest) = load_history(history)?;
    let replay = Replay::load(dir)?;
    replay.verify_history(&digest)?;
    print!("{}", report::render(&replay, &history));
    Ok(())
}

fn run(a: &[String]) -> Result<(), String> {
    let (history, digest) = load_history(Path::new(&a[0]))?;
    let number = |i: usize, default: u64| -> Result<u64, String> {
        a.get(i).map_or(Ok(default), |s| {
            s.parse().map_err(|_| format!("bad number `{s}`"))
        })
    };
    let opt = Options {
        repository: format!("github:{}", history.manifest.repo),
        mainline: format!("refs/heads/{}", history.manifest.base),
        max_revisions: usize::try_from(number(3, 6)?).map_err(|e| e.to_string())?,
        runs: number(4, 2)?.max(1),
    };
    let scratch = env::temp_dir().join(format!("continuum-replay-{}", std::process::id()));
    let _ = fs::remove_dir_all(&scratch);
    let result = replay::run(&history, &digest, Repo::new(&a[1]), &scratch, &opt);
    let _ = fs::remove_dir_all(&scratch);
    let mut replay = result?;
    let out = PathBuf::from(&a[2]);
    replay.write(&out)?;
    let loaded = Replay::load(&out)?;
    let text = report::render(&loaded, &history);
    fs::write(out.join("report.txt"), &text).map_err(|e| e.to_string())?;
    let environment = format!(
        "{} {}, {} CPUs, {}",
        env::consts::OS,
        env::consts::ARCH,
        std::thread::available_parallelism().map_or(0, usize::from),
        loaded
            .manifest
            .get("git")
            .and_then(|v| v.as_str())
            .unwrap_or("git unknown"),
    );
    fs::write(
        out.join("timings.txt"),
        report::render_timings(&loaded, &environment),
    )
    .map_err(|e| e.to_string())?;
    print!("{text}");
    Ok(())
}
