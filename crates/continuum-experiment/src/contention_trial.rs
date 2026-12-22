//! The #922 protocol rerun with measured contention (Mill Board #1933): the
//! pinned samples, the model of each profile, and every #922 verdict beside
//! the one the same workloads give once parallel runs slow each other.
//!
//! Arms, workloads, guardrails and thresholds are #922's, unchanged. The model
//! comes from the samples alone, never from a simulated outcome.

use crate::contention::{self, Samples};
use crate::protocol::{self, Arm, Measures, Verdict};
use crate::run::{self, Condition, Experiment, conditions, pooled_measures};
use continuum_bench::frozen::Frozen;
use std::fmt::{self, Write as _};
use std::path::Path;

/// The pinned samples, relative to the workspace root.
pub const SAMPLES: &str = "crates/continuum-experiment/fixtures/contention-samples.tsv";

/// Why the trial could not run.
#[derive(Debug)]
pub enum Error {
    Read(std::io::Error),
    Samples(contention::Error),
    Run(run::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Read(e) => write!(f, "{SAMPLES}: {e}"),
            Error::Samples(e) => e.fmt(f),
            Error::Run(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

/// The #922 experiment without contention, and with each measured profile.
pub struct Trial {
    pub samples: Samples,
    pub without: Experiment,
    /// Profile name and its experiment.
    pub with: Vec<(String, Experiment)>,
}

/// The pinned samples under the workspace `root`.
pub fn samples(root: &Path) -> Result<Samples, Error> {
    let text = std::fs::read_to_string(root.join(SAMPLES)).map_err(Error::Read)?;
    Samples::parse(&text).map_err(Error::Samples)
}

/// Runs the protocol once without contention and once per measured profile.
pub fn run(frozen: &Frozen, samples: Samples) -> Result<Trial, Error> {
    let without = run::run(frozen).map_err(Error::Run)?;
    let mut with = Vec::new();
    for profile in samples.profiles() {
        let model = samples.model(profile).map_err(Error::Samples)?;
        let experiment = run::run_with(frozen, &model).map_err(Error::Run)?;
        with.push((profile.to_owned(), experiment));
    }
    Ok(Trial {
        samples,
        without,
        with,
    })
}

/// `arm`'s verdict in `cond`; `None` for the baseline.
pub fn verdict(e: &Experiment, cond: Condition, arm: Arm) -> Option<&Verdict> {
    e.evaluations.get(&(cond, arm)).map(|v| &v.verdict)
}

/// `arm`'s verdict over every condition.
pub fn overall(e: &Experiment, arm: Arm) -> Verdict {
    let verdicts: Vec<Verdict> = conditions()
        .into_iter()
        .filter_map(|c| verdict(e, c, arm).cloned())
        .collect();
    Verdict::overall(&verdicts)
}

fn measures(e: &Experiment, cond: Condition, arm: Arm) -> Measures {
    pooled_measures(e.holdout.get(&(cond, arm)).map_or(&[], Vec::as_slice))
}

impl Trial {
    /// The full report. Identical inputs give identical bytes.
    pub fn render(&self) -> Result<String, Error> {
        let mut out = String::from("worker-pool contention (Mill Board #1933)\n");
        self.render_samples(&mut out)?;
        render_runs(&mut out, &self.without, None);
        for (_, experiment) in &self.with {
            render_runs(&mut out, experiment, Some(&self.without));
        }
        self.render_overall(&mut out);
        let _ = writeln!(
            out,
            "\nDescriptive only: a simulation with slowdowns measured on one host, not a measurement of a live system. Nothing here changes the policy in use."
        );
        Ok(out)
    }

    fn render_samples(&self, out: &mut String) -> Result<(), Error> {
        for note in &self.samples.notes {
            let _ = writeln!(out, "  {note}");
        }
        for profile in self.samples.profiles() {
            let _ = writeln!(out, "\n== measured slowdown, {profile}");
            let _ = writeln!(
                out,
                "  {:>5} {:>6} {:>5} {:>9} {:>7} {:>7} {:>9} {:>15}",
                "level",
                "rounds",
                "runs",
                "median ms",
                "min ms",
                "max ms",
                "slowdown",
                "round medians"
            );
            for l in self.samples.levels(profile).map_err(Error::Samples)? {
                let _ = writeln!(
                    out,
                    "  {:>5} {:>6} {:>5} {:>9} {:>7} {:>7} {:>9} {:>15}",
                    l.level,
                    l.rounds,
                    l.runs,
                    l.median_ms,
                    l.min_ms,
                    l.max_ms,
                    ratio(l.slowdown),
                    format!(
                        "{}-{}",
                        ratio(l.round_slowdown.0),
                        ratio(l.round_slowdown.1)
                    )
                );
            }
            let model = self.samples.model(profile).map_err(Error::Samples)?;
            let _ = writeln!(out, "  setting: {model}");
        }
        Ok(())
    }

    fn render_overall(&self, out: &mut String) {
        let _ = writeln!(out, "\n== overall verdicts");
        for arm in Arm::TREATMENTS {
            let was = overall(&self.without, arm);
            let _ = writeln!(out, "  {:<16} no contention: {}", arm.name(), was.name());
            for (profile, experiment) in &self.with {
                let now = overall(experiment, arm);
                let _ = writeln!(
                    out,
                    "  {:<16} {profile}: {}{}",
                    "",
                    now.name(),
                    if now == was { "" } else { "  CHANGED" }
                );
            }
        }
    }
}

/// Thousandths as a ratio with three decimals.
fn ratio(permille: u64) -> String {
    format!("{}.{:03}", permille / 1000, permille % 1000)
}

/// One row per condition and arm; verdicts that differ from `reference` say so.
fn render_runs(out: &mut String, e: &Experiment, reference: Option<&Experiment>) {
    let _ = writeln!(out, "\n== #922 holdout, {}", e.contention);
    let _ = writeln!(
        out,
        "  {:<15} {:<16} {:>7} {:>7} {:>8} {:>7} {:>6} {:>5}  verdict",
        "condition", "arm", "p50 s", "p90 s", "maxwait", "waste", "wins", "trips"
    );
    for cond in conditions() {
        for arm in Arm::ALL {
            let m = measures(e, cond, arm);
            let eval = e.evaluations.get(&(cond, arm));
            let now = verdict(e, cond, arm);
            let was = reference.and_then(|r| verdict(r, cond, arm));
            let change = match (now, was) {
                (Some(now), Some(was)) if now != was => format!("  CHANGED from {}", was.name()),
                _ => String::new(),
            };
            let _ = writeln!(
                out,
                "  {:<15} {:<16} {:>7} {:>7} {:>8} {:>7} {:>6} {:>5}  {}{change}",
                cond.to_string(),
                arm.name(),
                protocol::secs(m.p50),
                protocol::secs(m.p90),
                protocol::secs(m.max_wait),
                protocol::pct(m.wasted, m.useful),
                eval.map_or("-".into(), |v| format!("{}/{}", v.wins, v.of)),
                eval.map_or("-".into(), |v| v.trips.len().to_string()),
                now.map_or("reference", Verdict::name),
            );
        }
    }
}
