//! Check a pilot plan, and rehearse or land one pull request it names. Landing
//! needs the operator's machine and a signed, activated plan: see
//! `docs/pilot-v1.md`.

use continuum_authority::{Clock, SystemClock};
use continuum_kernel::GitObjectId;
use continuum_merge::{GhCli, PullNumber};
use continuum_pilot::{Plan, Runner, Site, Tools, preflight, render};
use std::error::Error;
use std::process::ExitCode;

const USAGE: &str = "usage:
  continuum-pilot verify <plan.json>
  continuum-pilot preflight <plan.json>
  continuum-pilot dry-run <plan.json> <pull> <head> <work_dir> <toolchain_bin> [seed_target_dir]
  continuum-pilot land <plan.json> <pull> <head> <work_dir>
`verify` checks the plan's signature and says whether it is activated.
`preflight` lists what holds each pull request. `dry-run` also validates one at
exactly <head> in the sandbox. These three merge nothing. `land` validates it
too, and then asks GitHub to merge exactly <head> into the plan's branch.";

type Fallible<T> = Result<T, Box<dyn Error>>;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match run(&args) {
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

fn run(args: &[&str]) -> Fallible<String> {
    match *args {
        ["verify", plan] => verify(plan),
        ["preflight", plan] => list(plan),
        ["dry-run", plan, pull, head, work, toolchain, ref seed @ ..] if seed.len() <= 1 => {
            let (pull, commit) = (PullNumber(pull.parse()?), oid(head)?);
            let tools = Tools {
                toolchain: std::path::absolute(toolchain)?,
                seed: seed.first().map(std::path::absolute).transpose()?,
            };
            Runner::live(work.as_ref())?.dry_run(&read(plan)?, pull, &commit, &tools)?;
            Ok(format!(
                "{pull} at {head} passed and nothing holds it. Nothing was merged.\n"
            ))
        }
        ["land", plan, pull, head, work] => {
            let (pull, commit) = (PullNumber(pull.parse()?), oid(head)?);
            let site = Site::operator()?;
            let merged = Runner::live(work.as_ref())?.land(&site, plan.as_ref(), pull, &commit)?;
            Ok(format!(
                "{pull} landed as {}.\n",
                continuum_git::hex(&merged)
            ))
        }
        _ => Err(USAGE.into()),
    }
}

fn oid(hex: &str) -> Fallible<GitObjectId> {
    let format = if hex.len() == 64 { 2 } else { 1 };
    Ok(GitObjectId::from_hex(format, hex)?)
}

fn read(path: &str) -> Fallible<Plan> {
    Ok(Plan::from_json(&std::fs::read_to_string(path)?)?)
}

fn verify(path: &str) -> Fallible<String> {
    let signed = Site::operator()?.signed(path.as_ref())?;
    let state = match signed.active() {
        Ok(()) => "activated: `land` can merge under it".to_owned(),
        Err(e) => e.to_string(),
    };
    Ok(format!(
        "signed by {}:\n{}\n{state}\n",
        signed.plan().signer.as_str(),
        signed.plan().to_json()
    ))
}

fn list(path: &str) -> Fallible<String> {
    let plan = read(path)?;
    let findings = preflight(&plan, &GhCli, SystemClock.now().0 / 1000)?;
    Ok(render(&plan, &findings))
}
