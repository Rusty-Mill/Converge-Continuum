//! `continuum-history capture …` pins a cohort; `continuum-history report <dir>`
//! verifies a dataset and prints its report; `continuum-history mainline …` pins
//! what happened to a branch's landings.

use continuum_history::capture::Fetch;
use continuum_history::capture::{self, Request};
use continuum_history::dataset::{Dataset, Manifest, sha256};
use continuum_history::gh::GhCli;
use continuum_history::raw::RawDir;
use continuum_history::{mainline, report, time};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};
use std::{env, fs};

const USAGE: &str = "usage:
  continuum-history capture <owner/repo> <base> <window_start> <cutoff> <lookback_days> <dataset> <out_dir> [raw_dir]
  continuum-history reproject <dataset_dir> <raw_dir> <out_dir>
  continuum-history report <dataset_dir>
  continuum-history mainline <owner/repo> <branch> <window_start> <follow_up_days> <dataset> <out_dir> [raw_dir]
times are YYYY-MM-DDTHH:MM:SSZ; the cohort is PRs merged in [window_start, cutoff)";

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("report") if args.len() == 2 => report_cmd(Path::new(&args[1])),
        Some("capture") if (8..=9).contains(&args.len()) => capture_cmd(&args[1..]),
        Some("reproject") if args.len() == 4 => reproject_cmd(&args[1..]),
        Some("mainline") if (7..=8).contains(&args.len()) => mainline_cmd(&args[1..]),
        _ => Err(USAGE.to_owned()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("continuum-history: {e}");
            ExitCode::FAILURE
        }
    }
}

fn report_cmd(dir: &Path) -> Result<(), String> {
    let data = Dataset::load(dir).map_err(|e| e.to_string())?;
    print!("{}", report::render(&data));
    Ok(())
}

fn capture_cmd(a: &[String]) -> Result<(), String> {
    let ts = |s: &str| time::parse(s).ok_or_else(|| format!("bad time `{s}`\n{USAGE}"));
    let req = Request {
        repo: a[0].clone(),
        base: a[1].clone(),
        window_start: ts(&a[2])?,
        cutoff: ts(&a[3])?,
        run_lookback_days: a[4]
            .parse()
            .map_err(|_| format!("bad lookback `{}`", a[4]))?,
        dataset: a[5].clone(),
        captured_at: now()?,
    };
    if req.cutoff <= req.window_start || req.run_lookback_days < 0 {
        return Err("need window_start < cutoff and lookback_days >= 0".into());
    }
    let mut cap = capture::capture(&GhCli, &req).map_err(|e| e.to_string())?;
    let out = PathBuf::from(&a[6]);
    cap.dataset.write(&out).map_err(|e| e.to_string())?;
    if let Some(raw_dir) = a.get(7) {
        keep_raw(Path::new(raw_dir), &cap.raw)?;
    }
    finish(&out)
}

fn mainline_cmd(a: &[String]) -> Result<(), String> {
    let req = mainline::Request {
        repo: a[0].clone(),
        branch: a[1].clone(),
        window_start: time::parse(&a[2]).ok_or_else(|| format!("bad time `{}`\n{USAGE}", a[2]))?,
        follow_up_days: a[3]
            .parse()
            .map_err(|_| format!("bad follow-up days `{}`", a[3]))?,
        dataset: a[4].clone(),
        captured_at: now()?,
    };
    let mut cap = mainline::capture(&GhCli, &req).map_err(|e| e.to_string())?;
    let out = Path::new(&a[5]);
    cap.dataset.write(out).map_err(|e| e.to_string())?;
    if let Some(raw_dir) = a.get(6) {
        keep_raw(Path::new(raw_dir), &cap.raw)?;
    }
    let data = mainline::Dataset::load(out).map_err(|e| e.to_string())?;
    println!(
        "{}: {} landings, {} runs ({} unlinked) on {} {}",
        data.manifest.dataset,
        data.landings.len(),
        data.runs.len(),
        data.manifest.unlinked_runs,
        data.manifest.repo,
        data.manifest.branch
    );
    Ok(())
}

/// Re-projects a dataset offline from its kept raw responses, with the same
/// request and capture time. The pages read must equal the source manifest's.
fn reproject_cmd(a: &[String]) -> Result<(), String> {
    let source = Manifest::load(Path::new(&a[0])).map_err(|e| e.to_string())?;
    let req = Request {
        dataset: source.dataset.clone(),
        repo: source.repo.clone(),
        base: source.base.clone(),
        window_start: source.window_start,
        cutoff: source.cutoff,
        run_lookback_days: (source.window_start - source.run_window_start) / time::DAY,
        captured_at: source.captured_at,
    };
    let raw = RawDir::new(PathBuf::from(&a[1]), &source.pages).map_err(|e| e.to_string())?;
    let fetch: &dyn Fetch = &raw;
    let mut cap = capture::capture(fetch, &req).map_err(|e| e.to_string())?;
    if cap.dataset.manifest.pages != source.pages {
        return Err("re-projection read different pages than the source manifest pins".into());
    }
    let out = PathBuf::from(&a[2]);
    cap.dataset.write(&out).map_err(|e| e.to_string())?;
    finish(&out)
}

/// Reloads a written dataset (verifying digests) and writes its report.
fn finish(out: &Path) -> Result<(), String> {
    let data = Dataset::load(out).map_err(|e| e.to_string())?;
    let text = report::render(&data);
    fs::write(out.join("report.txt"), &text).map_err(|e| e.to_string())?;
    print!("{text}");
    Ok(())
}

/// Raw responses keyed by their digest; the manifest maps each path to one.
fn keep_raw(dir: &Path, raw: &[(String, Vec<u8>)]) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for (_, bytes) in raw {
        let path = dir.join(format!("{}.json", sha256(bytes)));
        fs::write(&path, bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(())
}

fn now() -> Result<i64, String> {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_secs();
    i64::try_from(secs).map_err(|e| e.to_string())
}
