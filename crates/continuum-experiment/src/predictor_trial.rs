//! The #1932 trial: a learned cost predictor against the deterministic baseline
//! and the cost oracle, with the #922 guardrails, win rule and rollback.
//!
//! One learner, fitted once per cohort on rows that end before its holdout:
//!
//! - **synthetic**: fitted on the #922 design seeds, judged on its holdout
//!   seeds. Footprint is the only feature those workloads carry.
//! - **historical**: fitted on the first half of the cohort by merge-queue
//!   entry, judged on the second half, replayed as its own workload.

use crate::predictor::{self, Features, Model, Sample, TooFewSamples};
use crate::protocol::{
    self, Arm, COMPRESSIONS, Cuts, DESIGN_SEEDS, HOLDOUT_SEEDS, Measures, Trip, Verdict, bucket,
};
use crate::run::{Condition, Run, Shape, pooled_measures};
use crate::sim::{self, Job, Mode};
use crate::workloads::{self, Origin};
use continuum_bench::frozen::Frozen;
use continuum_bench::workload::{self as bench_workload, Empirical};
use continuum_history::model::{Kind, Trigger};
use std::collections::BTreeMap;
use std::fmt::{self, Write as _};

/// Version of the learner, the split and the report layout.
pub const SCHEMA: &str = "continuum-experiment/predictor/v1";

/// Why the trial could not run.
#[derive(Debug)]
pub enum Error {
    Workload(bench_workload::Error),
    Train {
        cohort: &'static str,
        source: TooFewSamples,
    },
    Sim {
        workload: String,
        arm: &'static str,
        source: sim::Error,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Workload(e) => write!(f, "workload: {e}"),
            Error::Train { cohort, source } => write!(f, "train {cohort}: {source}"),
            Error::Sim {
                workload,
                arm,
                source,
            } => write!(f, "{workload} {arm}: {source}"),
        }
    }
}

impl std::error::Error for Error {}

/// The arms of this trial.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Policy {
    Baseline,
    CostOracle,
    Predictor,
}

impl Policy {
    pub const ALL: [Policy; 3] = [Policy::Baseline, Policy::CostOracle, Policy::Predictor];
    pub const TREATMENTS: [Policy; 2] = [Policy::CostOracle, Policy::Predictor];

    pub fn name(self) -> &'static str {
        match self {
            Policy::Baseline => Arm::Baseline.name(),
            Policy::CostOracle => Arm::CostOracle.name(),
            Policy::Predictor => "cost-predictor",
        }
    }
}

/// A job with what was known about it on arrival.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Known {
    pub job: Job,
    pub features: Features,
}

impl Known {
    fn sample(&self) -> Sample {
        Sample {
            features: self.features,
            cost_s: i64::try_from(self.job.cost_ms / 1000).unwrap_or(i64::MAX),
        }
    }
}

/// A fitted model and how well it predicts the holdout it never saw.
pub struct Fitted {
    pub model: Model,
    pub holdout_jobs: usize,
    /// Holdout mean absolute error of the model, seconds.
    pub mae_s: i64,
    /// The same for the training median alone.
    pub median_mae_s: i64,
    /// Holdout jobs given the priority their real cost would have earned.
    pub same_priority: usize,
}

impl Fitted {
    fn new(model: Model, holdout: &[Sample]) -> Self {
        let [_, median, _] = model.cost_cuts;
        let rank = |cost| bucket(cost, model.cost_cuts);
        Fitted {
            holdout_jobs: holdout.len(),
            mae_s: predictor::mean_abs_error(holdout, |f| model.predict(f)),
            median_mae_s: predictor::mean_abs_error(holdout, |_| median),
            same_priority: holdout
                .iter()
                .filter(|s| rank(model.predict(&s.features)) == rank(s.cost_s))
                .count(),
            model,
        }
    }
}

/// One treatment in one condition, paired against the baseline.
#[derive(Clone, Debug)]
pub struct Evaluation {
    pub wins: usize,
    pub of: usize,
    pub trips: Vec<Trip>,
    pub verdict: Verdict,
}

/// The cohort split: training rows end before the first holdout job arrives.
pub struct Split {
    pub train: Vec<Known>,
    /// Training candidates left out because their cost was not yet known.
    pub late: usize,
    pub holdout: Vec<Known>,
}

/// Everything the trial produced.
pub struct Trial {
    pub synthetic: Fitted,
    pub historical: Fitted,
    /// Historical training candidates whose cost was not known in time.
    pub late: usize,
    pub runs: BTreeMap<(Condition, Policy), Vec<Run>>,
    pub evaluations: BTreeMap<(Condition, Policy), Evaluation>,
}

/// The features of `origin`'s PR that existed when it entered the queue.
fn historical_features(frozen: &Frozen, origin: &Origin, footprint: u64) -> Features {
    let commits = frozen
        .history
        .prs
        .iter()
        .find(|p| p.number == origin.pr)
        .map(|p| {
            p.events
                .iter()
                .filter(|e| e.kind == Kind::Committed)
                .filter(|e| e.at.is_some_and(|at| at <= origin.entered))
                .count()
        });
    let pr_ci_s = frozen
        .history
        .runs
        .iter()
        .filter(|r| r.trigger == Trigger::PullRequest && r.pr == origin.pr)
        .filter(|r| r.conclusion.as_deref() == Some("success"))
        .filter_map(|r| Some((r.updated_at?, r.id, workloads::execution(r)?)))
        .filter(|(ended, _, _)| *ended <= origin.entered)
        .max()
        .map(|(_, _, s)| s);
    Features {
        footprint: i64::try_from(footprint).ok(),
        commits: commits.and_then(|n| i64::try_from(n).ok()),
        pr_ci_s,
    }
}

/// Splits the cohort in half by merge-queue entry. The holdout keeps its own
/// gaps and overlap keys; its first arrival is time zero.
pub fn split_history(frozen: &Frozen, compression: u64) -> Split {
    let h = workloads::historical(frozen, compression);
    let half = h.jobs.len() / 2;
    let cutoff = h.origins.get(half).map(|o| o.entered);
    let mut known: Vec<(Known, Origin)> = h
        .jobs
        .into_iter()
        .zip(h.origins)
        .map(|(job, origin)| {
            let features = historical_features(frozen, &origin, job.footprint);
            (Known { job, features }, origin)
        })
        .collect();
    let mut holdout: Vec<Known> = known.split_off(half).into_iter().map(|(k, _)| k).collect();
    let start = holdout.first().map_or(0, |k| k.job.arrival_ms);
    for k in &mut holdout {
        k.job.arrival_ms -= start;
    }
    let train: Vec<Known> = known
        .into_iter()
        .filter(|(_, o)| cutoff.is_some_and(|c| o.gate_ended <= c))
        .map(|(k, _)| k)
        .collect();
    Split {
        late: half - train.len(),
        train,
        holdout,
    }
}

fn synthetic(seeds: &[u64], empirical: &Empirical, cond: Condition) -> Vec<(String, Vec<Known>)> {
    seeds
        .iter()
        .map(|&seed| {
            let s = workloads::synthetic(seed, empirical);
            let w = match cond.shape {
                Shape::Overlapping => &s.overlapping,
                _ => &s.disjoint,
            };
            let jobs = workloads::synthetic_jobs(w, cond.compression)
                .into_iter()
                .map(|job| Known {
                    features: Features {
                        footprint: i64::try_from(job.footprint).ok(),
                        ..Features::default()
                    },
                    job,
                })
                .collect();
            (format!("seed {seed}"), jobs)
        })
        .collect()
}

fn samples<'a>(known: impl IntoIterator<Item = &'a Known>) -> Vec<Sample> {
    known.into_iter().map(Known::sample).collect()
}

fn fit(cohort: &'static str, train: &[Sample], holdout: &[Sample]) -> Result<Fitted, Error> {
    let model = Model::fit(train).map_err(|source| Error::Train { cohort, source })?;
    Ok(Fitted::new(model, holdout))
}

/// `known` as `policy` would submit it.
fn prioritized(policy: Policy, known: &[Known], oracle: &Cuts, model: &Model) -> Vec<Job> {
    let plain: Vec<Job> = known.iter().map(|k| k.job.clone()).collect();
    match policy {
        Policy::Baseline => Arm::Baseline.jobs(&plain, oracle),
        Policy::CostOracle => Arm::CostOracle.jobs(&plain, oracle),
        Policy::Predictor => known
            .iter()
            .map(|k| Job {
                priority: bucket(model.predict(&k.features), model.cost_cuts),
                ..k.job.clone()
            })
            .collect(),
    }
}

fn evaluate(base: &[Run], trial: &[Run]) -> Evaluation {
    let pairs = || base.iter().zip(trial);
    let trips: Vec<Trip> = pairs()
        .flat_map(|(b, t)| protocol::trips(&b.workload, &b.measures, &t.measures))
        .collect();
    let wins = pairs()
        .filter(|(b, t)| protocol::wins(&b.measures, &t.measures))
        .count();
    Evaluation {
        wins,
        of: base.len(),
        verdict: Verdict::of(&trips, wins, base.len()),
        trips,
    }
}

fn conditions() -> impl Iterator<Item = Condition> {
    Shape::ALL.into_iter().flat_map(|shape| {
        COMPRESSIONS
            .into_iter()
            .map(move |compression| Condition { shape, compression })
    })
}

/// Fits both models, then runs every arm on every holdout workload.
pub fn run(frozen: &Frozen) -> Result<Trial, Error> {
    let empirical = Empirical::from_frozen(frozen).map_err(Error::Workload)?;
    // The oracle keeps its #922 cut points, which come from the whole cohort.
    let oracle = Cuts {
        cost: workloads::quartiles(workloads::observed_gate_costs(frozen)),
        footprint: workloads::quartiles(workloads::observed_footprints(frozen)),
    };
    // Shape and compression change neither footprint nor cost.
    let plain = Condition {
        shape: Shape::Disjoint,
        compression: 1,
    };
    let rows = |seeds: &[u64]| -> Vec<Sample> {
        let workloads = synthetic(seeds, &empirical, plain);
        samples(workloads.iter().flat_map(|(_, jobs)| jobs))
    };
    let synthetic_fit = fit("synthetic", &rows(&DESIGN_SEEDS), &rows(&HOLDOUT_SEEDS))?;
    let split = split_history(frozen, 1);
    let historical_fit = fit(
        "historical",
        &samples(&split.train),
        &samples(&split.holdout),
    )?;

    let mut runs: BTreeMap<(Condition, Policy), Vec<Run>> = BTreeMap::new();
    let mut evaluations = BTreeMap::new();
    for cond in conditions() {
        let (workloads, model) = match cond.shape {
            Shape::Historical => (
                vec![(
                    format!("cohort 2nd half x{}", cond.compression),
                    split_history(frozen, cond.compression).holdout,
                )],
                &historical_fit.model,
            ),
            _ => (
                synthetic(&HOLDOUT_SEEDS, &empirical, cond),
                &synthetic_fit.model,
            ),
        };
        for policy in Policy::ALL {
            let mut arm = Vec::new();
            for (label, known) in &workloads {
                let jobs = prioritized(policy, known, &oracle, model);
                let outcome =
                    sim::simulate(&protocol::policy(), &jobs, Mode::Locked).map_err(|source| {
                        Error::Sim {
                            workload: format!("{cond} {label}"),
                            arm: policy.name(),
                            source,
                        }
                    })?;
                arm.push(Run {
                    workload: label.clone(),
                    measures: Measures::of(&outcome),
                    outcome,
                });
            }
            if let Some(base) = runs.get(&(cond, Policy::Baseline)) {
                evaluations.insert((cond, policy), evaluate(base, &arm));
            }
            runs.insert((cond, policy), arm);
        }
    }
    Ok(Trial {
        synthetic: synthetic_fit,
        historical: historical_fit,
        late: split.late,
        runs,
        evaluations,
    })
}

impl Trial {
    /// `policy`'s verdict over every condition.
    pub fn overall(&self, policy: Policy) -> Verdict {
        let verdicts: Vec<Verdict> = conditions()
            .filter_map(|c| self.evaluations.get(&(c, policy)))
            .map(|e| e.verdict.clone())
            .collect();
        Verdict::overall(&verdicts)
    }

    /// The full report. Identical inputs give identical bytes.
    pub fn render(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "cost predictor trial ({SCHEMA}), Mill Board #1932");
        let _ = writeln!(
            out,
            "protocol: #922 baseline policy, guardrails, win rule and rollback (docs/policy-experiments-v1.md)"
        );
        let _ = writeln!(
            out,
            "cost-predictor priority: 3 - quartile of predicted gate cost among training gate costs"
        );
        let _ = writeln!(
            out,
            "synthetic: trained on design seeds {DESIGN_SEEDS:?}, judged on holdout seeds {HOLDOUT_SEEDS:?}"
        );
        let _ = writeln!(
            out,
            "historical: trained on the first half of the cohort by merge-queue entry ({} dropped: cost not known before the holdout starts), judged on the second half",
            self.late
        );
        render_fit(&mut out, "synthetic", &self.synthetic);
        render_fit(&mut out, "historical", &self.historical);
        for cond in conditions() {
            self.render_condition(&mut out, cond);
        }
        let _ = writeln!(out, "\n== overall verdicts (holdout)");
        for policy in Policy::TREATMENTS {
            let caveat = match policy {
                Policy::CostOracle => Arm::CostOracle.caveat(),
                _ => None,
            };
            let _ = writeln!(
                out,
                "  {:<16} {}{}",
                policy.name(),
                self.overall(policy).name(),
                caveat.map_or(String::new(), |c| format!("; {c}"))
            );
        }
        let _ = writeln!(
            out,
            "  baseline         retained: nothing here changes production scheduling"
        );
        out
    }

    fn render_condition(&self, out: &mut String, cond: Condition) {
        let _ = writeln!(out, "\n== {cond} (holdout)");
        let _ = writeln!(
            out,
            "  {:<16} {:>7} {:>7} {:>8} {:>6} {:>5}  verdict",
            "arm", "p50 s", "p90 s", "maxwait", "wins", "trips"
        );
        for policy in Policy::ALL {
            let key = (cond, policy);
            let pooled = pooled_measures(self.runs.get(&key).map_or(&[][..], Vec::as_slice));
            let (wins, trips, verdict) = match self.evaluations.get(&key) {
                Some(e) => (
                    format!("{}/{}", e.wins, e.of),
                    e.trips.len().to_string(),
                    e.verdict.name(),
                ),
                None => ("-".into(), "-".into(), "reference"),
            };
            let _ = writeln!(
                out,
                "  {:<16} {:>7} {:>7} {:>8} {:>6} {:>5}  {}",
                policy.name(),
                protocol::secs(pooled.p50),
                protocol::secs(pooled.p90),
                protocol::secs(pooled.max_wait),
                wins,
                trips,
                verdict
            );
        }
        for policy in Policy::TREATMENTS {
            let trips = self.evaluations.get(&(cond, policy)).map(|e| &e.trips);
            for t in trips.into_iter().flatten() {
                let _ = writeln!(
                    out,
                    "  trip {} {}: {} baseline {} trial {}",
                    policy.name(),
                    t.workload,
                    t.guardrail,
                    t.baseline,
                    t.trial
                );
            }
        }
    }
}

fn render_fit(out: &mut String, cohort: &str, fitted: &Fitted) {
    let m = &fitted.model;
    let _ = writeln!(
        out,
        "\n== model, {cohort} ({} training jobs, {} holdout jobs)",
        m.trained_on, fitted.holdout_jobs
    );
    let scores: Vec<String> = m
        .scores
        .iter()
        .map(|s| format!("{} {}", s.feature.map_or("median", |f| f.name()), s.mae_s))
        .collect();
    let _ = writeln!(
        out,
        "  training cross-validated mean abs error s: {}",
        scores.join(", ")
    );
    let _ = match &m.table {
        Some(t) => writeln!(
            out,
            "  uses {}: cuts {:?} predict s {:?}",
            t.feature.name(),
            t.cuts,
            t.bins
        ),
        None => writeln!(
            out,
            "  uses no feature: none beat the median, so every job gets the same priority"
        ),
    };
    let _ = writeln!(out, "  training cost quartiles s {:?}", m.cost_cuts);
    let _ = writeln!(
        out,
        "  holdout mean abs error s: model {}, training median {}; {}/{} jobs got the priority their real cost would earn",
        fitted.mae_s, fitted.median_mae_s, fitted.same_priority, fitted.holdout_jobs
    );
}
