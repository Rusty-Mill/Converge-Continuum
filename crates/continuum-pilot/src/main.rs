//! Check a pilot plan, and rehearse or land one pull request it names. Landing
//! needs the operator's machine and a signed plan: see `docs/pilot-v1.md`.

use continuum_authority::{Clock, SystemClock};
use continuum_git::GitCli;
use continuum_kernel::GitObjectId;
use continuum_merge::{GhCli, PullNumber};
use continuum_pilot::{Plan, Site, Validated, check, land, preflight, render};
use continuum_promotion::Phase;
use continuum_shadow::engine::{Engine, Passed, Settings};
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
  continuum-pilot land <plan.json> <pull> <head> <work_dir> <toolchain_bin> [seed_target_dir]
`verify` checks the signature of the plan. `preflight` lists what holds each pull
request. `dry-run` also validates one at exactly <head> in the sandbox. These
three merge nothing. `land` validates it too, and then asks GitHub to merge
exactly <head> into the plan's branch.";

const CHECK_TIMEOUT: Duration = Duration::from_secs(45 * 60);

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
        [
            command @ ("dry-run" | "land"),
            plan,
            pull,
            head,
            ref place @ ..,
        ] => {
            let (work, toolchain, seed) = match *place {
                [work, toolchain] => (work, toolchain, None),
                [work, toolchain, seed] => (work, toolchain, Some(seed)),
                _ => return Err(USAGE.into()),
            };
            let one = One {
                pull: PullNumber(pull.parse()?),
                head: GitObjectId::from_hex(if head.len() == 64 { 2 } else { 1 }, head)?,
                work,
                toolchain,
                seed,
            };
            if command == "land" {
                one.land(plan)
            } else {
                one.dry_run(plan)
            }
        }
        _ => Err(USAGE.into()),
    }
}

fn read(path: &str) -> Fallible<Plan> {
    Ok(Plan::from_json(&std::fs::read_to_string(path)?)?)
}

fn verify(path: &str) -> Fallible<String> {
    let signed = Site::operator()?.signed(path.as_ref())?;
    Ok(format!(
        "signed by {}:\n{}\n",
        signed.plan().signer.as_str(),
        signed.plan().to_json()
    ))
}

fn list(path: &str) -> Fallible<String> {
    let plan = read(path)?;
    let findings = preflight(&plan, &GhCli, SystemClock.now().0 / 1000)?;
    Ok(render(&plan, &findings))
}

/// One pull request at the head a person named, and where to validate it.
struct One<'a> {
    pull: PullNumber,
    head: GitObjectId,
    work: &'a str,
    toolchain: &'a str,
    seed: Option<&'a str>,
}

impl One<'_> {
    fn dry_run(&self, path: &str) -> Fallible<String> {
        let plan = read(path)?;
        let mirror = self.mirror(&plan)?;
        self.validated(&plan, &mirror, |_| {
            Ok(check(&plan, self.pull, &self.head, &GhCli)?)
        })?;
        Ok(format!(
            "{} at {} passed and nothing holds it. Nothing was merged.\n",
            self.pull,
            continuum_git::hex(&self.head)
        ))
    }

    fn land(&self, path: &str) -> Fallible<String> {
        refuse_root()?;
        // Held from here to the end, so nothing else lands meanwhile.
        let mut book = Site::operator()?.signed(path.as_ref())?.book()?;
        let plan = book.plan().clone();
        let mirror = self.mirror(&plan)?;
        let mut objects = GitCli::open(mirror.dir())?;
        // An earlier merge may be unfinished. Find out before the long checks.
        book.settle(&mut objects, &GhCli)?;
        let trace = self.validated(&plan, &mirror, |passed| {
            let validated = Validated {
                job: passed.job,
                group: passed.group,
                inputs: passed.inputs,
                evidence: &passed.evidence,
                logs: &passed.logs,
            };
            let (objects, book) = (&mut objects, &mut book);
            let trace = land(self.pull, &self.head, &validated, objects, book, GhCli)?;
            Ok(trace)
        })?;
        match (&trace.phase, &trace.merged) {
            (Phase::Confirmed, Some(merged)) => Ok(format!(
                "{} landed on {} as {}.\n",
                self.pull,
                plan.branch.as_str(),
                continuum_git::hex(merged)
            )),
            (phase, _) => Err(format!(
                "{} is not known to have landed ({phase:?}). Look at it on GitHub. \
                 The next run reads the outcome before anything else.",
                self.pull
            )
            .into()),
        }
    }

    fn mirror(&self, plan: &Plan) -> Fallible<Mirror> {
        let dir = std::path::absolute(self.work)?.join("mirror.git");
        let remote = format!("https://github.com/{}", plan.repository.as_str());
        Ok(Mirror::open(&dir, &remote, plan.branch.as_str())?)
    }

    /// Check the pull request, validate its head in the sandbox, and hand what
    /// passed to `then`.
    fn validated<T>(
        &self,
        plan: &Plan,
        mirror: &Mirror,
        then: impl FnOnce(&Passed<'_>) -> Fallible<T>,
    ) -> Fallible<T> {
        let pull = self.pull;
        check(plan, pull, &self.head, &GhCli)?;
        let work = std::path::absolute(self.work)?;
        let settings = Settings {
            repository: plan.repository.as_str().to_owned(),
            // Each run has its own: a killed run's leases would block this one.
            work: work.join(format!("run-{}", SystemClock.now().0)),
            home: work.join("home"),
            toolchain: std::path::absolute(self.toolchain)?,
            seed: self.seed.map(std::path::absolute).transpose()?,
            isolation: Isolation::Sandbox,
            slots: 1,
            timeout: CHECK_TIMEOUT,
            branch: Some(plan.branch.as_str().to_owned()),
        };
        let subject = Subject {
            pr: pull.0,
            head: continuum_git::hex(&self.head),
            queued_at: None,
            merged_at: None,
            base: None,
            gate: None,
        };
        let mut engine = Engine::new(mirror, settings)?;
        engine.run(vec![subject], |r| {
            eprintln!(
                "{pull} round {}: {:?} ({} ms)",
                r.round, r.decision, r.run_ms
            );
            record::append(&work.join("records.jsonl"), r)
        })?;
        let passed = engine.passed(pull.0)?;
        then(&passed.ok_or_else(|| format!("{pull} did not pass"))?)
    }
}

/// Root passes the checks that keep others from changing the machine's files, so
/// they would mean nothing. A system that cannot tell is refused too.
fn refuse_root() -> Fallible<()> {
    #[cfg(unix)]
    let safe = std::os::unix::fs::MetadataExt::uid(&std::fs::metadata("/proc/self")?) != 0;
    #[cfg(not(unix))]
    let safe = false;
    safe.then_some(())
        .ok_or_else(|| "landing runs only on Linux and never as root".into())
}
