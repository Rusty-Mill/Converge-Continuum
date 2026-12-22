//! Snapshots of what happened to integrated revisions after they landed.
//!
//! Signals come from `continuum_history::mainline` unchanged, one set per
//! landing. This module adds provenance (the landing and run records each rests
//! on), the integrated revision, and the pinned manifest digest as basis.

use continuum_history::dataset::sha256;
use continuum_history::mainline::{
    Breakage, Check, Dataset, Gap, Landing, Outcome, Recovery, outcomes,
};
use std::fs;
use std::path::Path;

use crate::TelemetryError;
use crate::model::{
    Basis, Clock, Config, Coverage, MainlineMetric, Metric, Missing, Observation, Snapshot, Source,
    Subject, Value,
};

/// What a mainline dataset covers, and what it cannot.
pub const COVERAGE: [(&str, Coverage); 6] = [
    ("mainline CI, reverts and recovery", Coverage::Observed),
    (
        "causes of a red mainline or a revert",
        Coverage::NotRecorded("CI and Git say what happened, not why"),
    ),
    (
        "elapsed time until CI was green",
        Coverage::NotRecorded("runs carry no completion time; only landing times are compared"),
    ),
    (
        "earlier attempts of re-run CI runs",
        Coverage::NotRecorded("only the latest attempt's outcome is captured"),
    ),
    (
        "defects fixed without a red mainline or a revert",
        Coverage::NotRecorded("nothing links such a fix to the revision it corrects"),
    ),
    (
        "defects CI does not check",
        Coverage::NotRecorded("no issue, incident or runtime data"),
    ),
];

/// Load the dataset at `dir`, verifying its pinned file digests, and the SHA-256
/// of its `manifest.json`.
pub fn load(dir: &Path) -> Result<(Dataset, String), TelemetryError> {
    let data = Dataset::load(dir)?;
    let path = dir.join("manifest.json");
    let bytes = fs::read(&path).map_err(|source| TelemetryError::Io { path, source })?;
    Ok((data, sha256(&bytes)))
}

/// Observe `data`, whose `manifest.json` has SHA-256 `manifest_sha256`. Pure.
pub fn observe(data: &Dataset, manifest_sha256: &str, config: Config) -> Snapshot {
    let mut s = Snapshot::new(
        Basis::History {
            dataset: data.manifest.dataset.clone(),
            manifest_sha256: manifest_sha256.to_owned(),
        },
        config,
    );
    s.coverage = COVERAGE.to_vec();
    let all = outcomes(data);
    for i in 0..all.len() {
        let view = View {
            landings: &data.landings,
            all: &all,
            i,
        };
        view.push(&mut s);
    }
    s
}

/// One landing among the others its signals refer to.
struct View<'a> {
    landings: &'a [Landing],
    all: &'a [Outcome],
    i: usize,
}

impl View<'_> {
    fn push(&self, s: &mut Snapshot) {
        use MainlineMetric as M;
        let o = &self.all[self.i];
        let own = [self.i];
        s.push(self.observation(M::MainCi, check(o.check), &own));

        // Red or not is read against the predecessor, so both are cited.
        let pair = [self.i.saturating_sub(1), self.i];
        let breaking = if o.check == Check::Failed {
            &pair[usize::from(self.i == 0)..]
        } else {
            &own[..]
        };
        s.push(self.observation(M::CiBreak, breakage(&o.breakage), breaking));

        // "First to pass" and "by revert" rest on every landing in between too.
        let last = match &o.breakage {
            Breakage::New(Ok(r)) => r.landing,
            Breakage::New(Err(_)) => self.all.len() - 1,
            _ => self.i,
        };
        let cited: Vec<usize> = (self.i..=last).collect();
        let recovery = |v: fn(&Recovery) -> Value| match &o.breakage {
            Breakage::New(Ok(r)) => v(r),
            Breakage::New(Err(g)) | Breakage::Missing(g) => missing(*g),
            Breakage::None | Breakage::AlreadyRed => Value::NotApplicable,
        };
        s.push(self.observation(M::Recovery, recovery(recovered_by), &cited));
        s.push(self.observation(
            M::TimeToPassingLanding,
            recovery(time_to_passing_landing),
            &cited,
        ));

        let (reverts, cited) = match &o.reverted {
            Ok(by) => {
                let mut cited = vec![self.i];
                cited.extend(by.iter().map(|r| r.landing));
                cited.dedup();
                (count(by.len()), cited)
            }
            Err(g) => (missing(*g), vec![self.i]),
        };
        s.push(self.observation(M::Reverts, reverts, &cited));
        s.push(self.observation(M::UnlinkedReverts, count(o.unlinked_reverts), &own));
    }

    /// `metric` of this landing, resting on the landing records `cited` and,
    /// for CI signals, on their runs.
    fn observation(&self, metric: MainlineMetric, value: Value, cited: &[usize]) -> Observation {
        let ci = !matches!(
            metric,
            MainlineMetric::Reverts | MainlineMetric::UnlinkedReverts
        );
        let sha = &self.landings[self.i].sha;
        Observation {
            metric: Metric::Mainline(metric),
            subject: Subject::Landing(sha.clone()),
            value,
            revision: Some(sha.clone()),
            source: Source::Mainline {
                landings: cited
                    .iter()
                    .map(|&j| self.landings[j].sha.clone())
                    .collect(),
                runs: cited
                    .iter()
                    .filter(|_| ci)
                    .flat_map(|&j| self.all[j].runs.iter().copied())
                    .collect(),
            },
            clock: (metric == MainlineMetric::TimeToPassingLanding).then_some(Clock::GitCommitter),
        }
    }
}

fn check(c: Check) -> Value {
    match c {
        Check::Passed => Value::Class("passed"),
        Check::PassedOnRerun => Value::Class("passed_on_rerun"),
        Check::Failed => Value::Class("failed"),
        Check::Missing(g) => missing(g),
    }
}

fn breakage(b: &Breakage) -> Value {
    match b {
        Breakage::None => Value::NotApplicable,
        Breakage::New(_) => Value::Class(NEW_FAILURE),
        Breakage::AlreadyRed => Value::Class("already_red"),
        Breakage::Missing(g) => missing(*g),
    }
}

/// The `ci_break` class of a landing the mainline turned red at.
pub(crate) const NEW_FAILURE: &str = "new_failure";

fn recovered_by(r: &Recovery) -> Value {
    Value::Class(if r.by_revert { "revert" } else { "fix_forward" })
}

fn time_to_passing_landing(r: &Recovery) -> Value {
    if r.landing_gap < 0 {
        return Value::Missing(Missing::ClockOrder);
    }
    Value::Measured(r.landing_gap.saturating_mul(1000))
}

fn count(n: usize) -> Value {
    Value::Measured(i64::try_from(n).unwrap_or(i64::MAX))
}

fn missing(g: Gap) -> Value {
    Value::Missing(Missing::Mainline(g))
}
