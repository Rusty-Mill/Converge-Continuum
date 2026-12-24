//! Check a pilot plan, or rehearse landing one pull request it names. Merging is
//! left out on purpose: see "Before the first real landing" in `docs/pilot-v1.md`.

use continuum_authority::{Clock, SystemClock};
use continuum_kernel::GitObjectId;
use continuum_merge::{GhCli, PullNumber};
use continuum_pilot::{Plan, Site, check, preflight, render};
use continuum_shadow::engine::{Engine, Settings};
use continuum_shadow::intake::Subject;
use continuum_shadow::mirror::Mirror;
use continuum_shadow::record;
use continuum_shadow::sandbox::Isolation;
use std::error::Error;
use std::process::ExitCode;
use std::time::Duration;

const USAGE: &str = "usage:
  continuum-pilot verify <plan.json>
  continuum-pilot preflight <plan.json>
  continuum-pilot dry-run <plan.json> <pull> <head> <work_dir> <toolchain_bin> [seed_target_dir]
`verify` checks both signatures of the plan. `preflight` lists what holds each pull request. `dry-run` also validates one at
exactly <head> in the sandbox. None of them merges anything.";

const CHECK_TIMEOUT: Duration = Duration::from_secs(45 * 60);

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args[..] {
        ["verify", plan] => verify(plan),
        ["preflight", plan] => list(plan),
        ["dry-run", plan, pull, head, work, toolchain, ref seed @ ..] if seed.len() <= 1 => {
            let place = Place {
                work,
                toolchain,
                seed: seed.first().copied(),
            };
            dry_run(plan, pull, head, &place)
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

/// Where a dry run validates.
struct Place<'a> {
    work: &'a str,
    toolchain: &'a str,
    seed: Option<&'a str>,
}

fn read(path: &str) -> Result<Plan, Box<dyn Error>> {
    Ok(Plan::from_json(&std::fs::read_to_string(path)?)?)
}

fn verify(path: &str) -> Result<String, Box<dyn Error>> {
    let signed = Site::operator()?.signed(path.as_ref())?;
    let [one, two] = &signed.plan().signers;
    Ok(format!(
        "signed by {} and {}:\n{}\n",
        one.as_str(),
        two.as_str(),
        signed.plan().to_json()
    ))
}

fn list(path: &str) -> Result<String, Box<dyn Error>> {
    let plan = read(path)?;
    let findings = preflight(&plan, &GhCli, SystemClock.now().0 / 1000)?;
    Ok(render(&plan, &findings))
}

fn dry_run(
    path: &str,
    pull: &str,
    head: &str,
    place: &Place<'_>,
) -> Result<String, Box<dyn Error>> {
    let plan = read(path)?;
    let pull = PullNumber(pull.parse()?);
    let commit = GitObjectId::from_hex(if head.len() == 64 { 2 } else { 1 }, head)?;
    let work = std::path::absolute(place.work)?;
    let repository = plan.repository.as_str();
    let remote = format!("https://github.com/{repository}");
    let mirror = Mirror::open(&work.join("mirror.git"), &remote, plan.branch.as_str())?;
    check(&plan, pull, &commit, &GhCli)?;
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
    if engine.passed(pull.0)?.is_none() {
        return Err(format!("{pull} did not pass").into());
    }
    check(&plan, pull, &commit, &GhCli)?;
    Ok(format!(
        "{pull} at {head} passed and nothing holds it. Nothing was merged.\n"
    ))
}
