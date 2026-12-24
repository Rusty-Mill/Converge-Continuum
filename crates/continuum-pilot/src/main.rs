//! Check a pilot plan, or land one pull request it names.

use continuum_authority::{Clock, SystemClock};
use continuum_git::GitCli;
use continuum_kernel::GitObjectId;
use continuum_merge::{GhCli, PullNumber};
use continuum_pilot::{Book, Plan, Validated, check, land, preflight, render};
use continuum_shadow::engine::{Engine, Settings};
use continuum_shadow::intake::Subject;
use continuum_shadow::mirror::Mirror;
use continuum_shadow::record;
use continuum_shadow::sandbox::Isolation;
use std::error::Error;
use std::process::ExitCode;
use std::time::Duration;

const USAGE: &str = "usage:
  continuum-pilot preflight <plan.json>
  continuum-pilot land <plan.json> <pull> <head> <work_dir> <toolchain_bin> [--seed <target_dir>] [--execute]
`preflight` lists what holds each pull request. `land` validates one at exactly
<head> in the sandbox. Without --execute it stops there and merges nothing.";

const CHECK_TIMEOUT: Duration = Duration::from_secs(45 * 60);

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args[..] {
        ["preflight", plan] => list(plan),
        ["land", plan, pull, head, work, toolchain, ref rest @ ..] => {
            options(rest).and_then(|(seed, execute)| {
                let place = Place {
                    work,
                    toolchain,
                    seed,
                };
                land_one(plan, pull, head, &place, execute)
            })
        }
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

/// Where a landing validates.
struct Place<'a> {
    work: &'a str,
    toolchain: &'a str,
    seed: Option<&'a str>,
}

fn options<'a>(rest: &[&'a str]) -> Result<(Option<&'a str>, bool), Box<dyn Error>> {
    match *rest {
        [] => Ok((None, false)),
        ["--execute"] => Ok((None, true)),
        ["--seed", seed] => Ok((Some(seed), false)),
        ["--seed", seed, "--execute"] => Ok((Some(seed), true)),
        _ => Err(USAGE.into()),
    }
}

fn read(path: &str) -> Result<Plan, Box<dyn Error>> {
    Ok(Plan::from_json(&std::fs::read_to_string(path)?)?)
}

fn list(path: &str) -> Result<String, Box<dyn Error>> {
    let plan = read(path)?;
    let findings = preflight(&plan, &GhCli, SystemClock.now().0 / 1000)?;
    Ok(render(&plan, &findings))
}

fn land_one(
    path: &str,
    pull: &str,
    head: &str,
    place: &Place<'_>,
    execute: bool,
) -> Result<String, Box<dyn Error>> {
    let plan = read(path)?;
    let pull = PullNumber(pull.parse()?);
    let commit = GitObjectId::from_hex(if head.len() == 64 { 2 } else { 1 }, head)?;
    let work = std::path::absolute(place.work)?;
    // Opened only to land, and held throughout, so two landings cannot overlap.
    let mut book = match execute {
        true => Some(Book::open(&work.join("pilot"), &plan)?),
        false => None,
    };
    let repository = plan.repository.as_str();
    let remote = format!("https://github.com/{repository}");
    let mirror = Mirror::open(&work.join("mirror.git"), &remote, plan.branch.as_str())?;
    let mut objects = GitCli::open(mirror.dir())?;
    if let Some(book) = &mut book {
        book.settle(&plan, &mut objects, &GhCli)?;
    }
    check(&plan, pull, &GhCli)?;
    let settings = Settings {
        repository: repository.to_owned(),
        // Each run has its own: a killed run's leases would block this one.
        work: work.join(format!("run-{}", SystemClock.now().0)),
        home: work.join("home"),
        toolchain: std::path::absolute(place.toolchain)?,
        seed: place.seed.map(std::path::absolute).transpose()?,
        isolation: Isolation::Sandbox,
        slots: 1,
        timeout: CHECK_TIMEOUT,
        branch: Some(plan.branch.as_str().to_owned()),
    };
    let subject = Subject {
        pr: pull.0,
        head: head.to_owned(),
        queued_at: None,
        merged_at: None,
        base: None,
        gate: None,
    };
    let mut engine = Engine::new(&mirror, settings)?;
    engine.run(vec![subject], |r| {
        eprintln!(
            "{pull} round {}: {:?} ({} ms)",
            r.round, r.decision, r.run_ms
        );
        record::append(&work.join("records.jsonl"), r)
    })?;
    let passed = engine.passed(pull.0)?;
    let passed = passed.ok_or_else(|| format!("{pull} did not pass; nothing was merged"))?;

    let Some(book) = &mut book else {
        check(&plan, pull, &GhCli)?;
        return Ok(format!(
            "{pull} at {head} passed and nothing holds it. Dry run: nothing was merged.\n"
        ));
    };
    let validated = Validated {
        job: passed.job,
        group: passed.group,
        inputs: passed.inputs,
        evidence: &passed.evidence,
        logs: &passed.logs,
    };
    let trace = land(&plan, pull, &commit, &validated, &mut objects, book, GhCli)?;
    let merged = trace.merged.as_ref().map(continuum_git::hex);
    Ok(format!(
        "{pull} at {head}: {:?}, merge commit {}, operation {}\n",
        trace.phase,
        merged.as_deref().unwrap_or("none"),
        trace.operation.hex()
    ))
}
