//! Runs the protocol over the frozen baseline and renders the report.

use crate::contention::Contention;
use crate::protocol::{
    self, Arm, COMPRESSIONS, Cuts, DESIGN_SEEDS, HOLDOUT_SEEDS, Measures, Trip, Verdict, thresholds,
};
use crate::sim::{self, Job, Outcome};
use crate::workloads::{self, CHANGES, Historical, SHARED_PATHS};
use continuum_bench::compare::{
    self, Conditions, Distribution, MetricId, Pin, Provenance, Series, Unit,
};
use continuum_bench::frozen::Frozen;
use continuum_bench::workload::{self as bench_workload, Empirical};
use continuum_history::dataset::sha256;
use std::collections::BTreeMap;
use std::fmt::{self, Write as _};

/// Version of the protocol, the simulator and the report layout.
pub const SCHEMA: &str = "continuum-experiment/v1";
/// How every simulated metric is estimated, before its contention setting.
pub const METHOD: &str = "continuum-experiment discrete-event run of continuum-scheduler";

/// Which jobs a condition runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Shape {
    /// #919 matched workload, no shared paths.
    Disjoint,
    /// #919 matched workload, every change shares the hot paths.
    Overlapping,
    /// The #991 cohort's own merge-queue arrivals and gate costs.
    Historical,
}

impl Shape {
    pub const ALL: [Shape; 3] = [Shape::Disjoint, Shape::Overlapping, Shape::Historical];

    pub fn name(self) -> &'static str {
        match self {
            Shape::Disjoint => "disjoint",
            Shape::Overlapping => "overlapping",
            Shape::Historical => "historical",
        }
    }
}

/// A workload shape at one arrival compression.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Condition {
    pub shape: Shape,
    pub compression: u64,
}

impl fmt::Display for Condition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} x{}", self.shape.name(), self.compression)
    }
}

/// Why the experiment could not run.
#[derive(Debug)]
pub enum Error {
    Workload(bench_workload::Error),
    Sim {
        condition: String,
        arm: &'static str,
        source: sim::Error,
    },
    Compare(compare::Incomparable),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Workload(e) => write!(f, "workload: {e}"),
            Error::Sim {
                condition,
                arm,
                source,
            } => write!(f, "{condition} {arm}: {source}"),
            Error::Compare(e) => write!(f, "compare: {e}"),
        }
    }
}

impl std::error::Error for Error {}

/// One run: a labelled workload under one arm.
#[derive(Clone, Debug)]
pub struct Run {
    pub workload: String,
    pub outcome: Outcome,
    pub measures: Measures,
}

/// A treatment's evaluation in one condition, paired against the baseline.
#[derive(Clone, Debug)]
pub struct Evaluation {
    pub wins: usize,
    pub of: usize,
    pub trips: Vec<Trip>,
    pub verdict: Verdict,
}

/// Everything the protocol produced.
pub struct Experiment {
    /// How simulated runs slow each other.
    pub contention: Contention,
    pub cuts: Cuts,
    pub historical: Historical,
    /// Holdout workload digests by seed.
    pub digests: BTreeMap<u64, String>,
    pub holdout: BTreeMap<(Condition, Arm), Vec<Run>>,
    pub design: BTreeMap<(Condition, Arm), Vec<Run>>,
    pub evaluations: BTreeMap<(Condition, Arm), Evaluation>,
}

/// Every condition of the protocol, in report order.
pub(crate) fn conditions() -> Vec<Condition> {
    Shape::ALL
        .iter()
        .flat_map(|&shape| {
            COMPRESSIONS
                .iter()
                .map(move |&compression| Condition { shape, compression })
        })
        .collect()
}

fn simulate(
    cond: Condition,
    arm: Arm,
    jobs: &[Job],
    cuts: &Cuts,
    contention: &Contention,
) -> Result<Outcome, Error> {
    let jobs = arm.jobs(jobs, cuts);
    sim::simulate_with(&protocol::policy(), &jobs, arm.mode(), contention).map_err(|source| {
        Error::Sim {
            condition: cond.to_string(),
            arm: arm.name(),
            source,
        }
    })
}

type Runs = BTreeMap<(Condition, Arm), Vec<Run>>;

fn run_seeds(
    frozen: &Frozen,
    empirical: &Empirical,
    seeds: &[u64],
    cuts: &Cuts,
    contention: &Contention,
    digests: &mut BTreeMap<u64, String>,
) -> Result<Runs, Error> {
    let mut runs: Runs = BTreeMap::new();
    for cond in conditions() {
        let workloads: Vec<(String, Vec<Job>)> = match cond.shape {
            Shape::Historical => vec![(
                format!("cohort x{}", cond.compression),
                workloads::historical(frozen, cond.compression).jobs,
            )],
            shape => seeds
                .iter()
                .map(|&seed| {
                    let s = workloads::synthetic(seed, empirical);
                    digests.insert(seed, s.digest.clone());
                    let w = match shape {
                        Shape::Disjoint => &s.disjoint,
                        _ => &s.overlapping,
                    };
                    (
                        format!("seed {seed}"),
                        workloads::synthetic_jobs(w, cond.compression),
                    )
                })
                .collect(),
        };
        for arm in Arm::ALL {
            for (label, jobs) in &workloads {
                let outcome = simulate(cond, arm, jobs, cuts, contention)?;
                let measures = Measures::of(&outcome);
                runs.entry((cond, arm)).or_default().push(Run {
                    workload: label.clone(),
                    outcome,
                    measures,
                });
            }
        }
    }
    Ok(runs)
}

fn evaluate(runs: &Runs) -> BTreeMap<(Condition, Arm), Evaluation> {
    let mut out = BTreeMap::new();
    for cond in conditions() {
        let Some(base) = runs.get(&(cond, Arm::Baseline)) else {
            continue;
        };
        for arm in Arm::TREATMENTS {
            let Some(trial) = runs.get(&(cond, arm)) else {
                continue;
            };
            let mut trips = Vec::new();
            let mut wins = 0;
            for (b, t) in base.iter().zip(trial) {
                trips.extend(protocol::trips(&b.workload, &b.measures, &t.measures));
                wins += usize::from(protocol::wins(&b.measures, &t.measures));
            }
            let verdict = Verdict::of(&trips, wins, base.len());
            out.insert(
                (cond, arm),
                Evaluation {
                    wins,
                    of: base.len(),
                    trips,
                    verdict,
                },
            );
        }
    }
    out
}

/// Runs every arm in every condition on the design and holdout workloads, as
/// #922 did: simulated runs never slow each other.
pub fn run(frozen: &Frozen) -> Result<Experiment, Error> {
    run_with(frozen, &Contention::None)
}

/// [`run`] with simulated runs slowing each other as `contention` says.
pub fn run_with(frozen: &Frozen, contention: &Contention) -> Result<Experiment, Error> {
    let empirical = Empirical::from_frozen(frozen).map_err(Error::Workload)?;
    let cuts = Cuts {
        cost: workloads::quartiles(workloads::observed_gate_costs(frozen)),
        footprint: workloads::quartiles(workloads::observed_footprints(frozen)),
    };
    let mut scratch = BTreeMap::new();
    let design = run_seeds(
        frozen,
        &empirical,
        &DESIGN_SEEDS,
        &cuts,
        contention,
        &mut scratch,
    )?;
    let mut digests = BTreeMap::new();
    let holdout = run_seeds(
        frozen,
        &empirical,
        &HOLDOUT_SEEDS,
        &cuts,
        contention,
        &mut digests,
    )?;
    let evaluations = evaluate(&holdout);
    Ok(Experiment {
        contention: contention.clone(),
        cuts,
        historical: workloads::historical(frozen, 1),
        digests,
        holdout,
        design,
        evaluations,
    })
}

fn to_s(ms: u64) -> i64 {
    i64::try_from((ms + 500) / 1000).unwrap_or(i64::MAX)
}

impl Experiment {
    fn method(&self) -> String {
        format!("{METHOD}, {}", self.contention)
    }

    fn metric(&self, name: &str, unit: Unit) -> MetricId {
        MetricId {
            name: name.into(),
            unit,
            provenance: Provenance::Estimated {
                method: self.method(),
            },
        }
    }

    fn holdout_pin(&self, cond: Condition) -> Option<Pin> {
        if cond.shape == Shape::Historical {
            return None;
        }
        let joined: String = self
            .digests
            .iter()
            .map(|(seed, d)| format!("{seed} {d}\n"))
            .collect();
        let seeds: Vec<String> = self.digests.keys().map(u64::to_string).collect();
        Some(Pin {
            id: format!(
                "continuum-experiment/holdout {} x{} seeds {}",
                cond.shape.name(),
                cond.compression,
                seeds.join(",")
            ),
            sha256: sha256(joined.as_bytes()),
        })
    }

    /// The arm's pooled holdout runs in `cond` as a continuum-bench series.
    pub fn series(&self, frozen: &Frozen, cond: Condition, arm: Arm) -> Series {
        let runs = self
            .holdout
            .get(&(cond, arm))
            .map_or(&[][..], Vec::as_slice);
        let pooled = |f: &dyn Fn(&Outcome) -> Vec<i64>| -> Vec<i64> {
            runs.iter().flat_map(|r| f(&r.outcome)).collect()
        };
        let missing: BTreeMap<String, usize> = match cond.shape {
            Shape::Historical => {
                let mut m = BTreeMap::new();
                for reason in self.historical.excluded.values() {
                    *m.entry((*reason).replace(' ', "_")).or_insert(0) += 1;
                }
                m
            }
            _ => BTreeMap::new(),
        };
        let dist = |v: Vec<i64>| Distribution::of(v, 0, missing.clone());
        let mut metrics = BTreeMap::new();
        metrics.insert(
            self.metric("sim_latency", Unit::Seconds),
            dist(pooled(&|o| o.latency.values().map(|v| to_s(*v)).collect())),
        );
        metrics.insert(
            self.metric("sim_wait", Unit::Seconds),
            dist(pooled(&|o| o.wait.values().map(|v| to_s(*v)).collect())),
        );
        metrics.insert(
            self.metric("sim_runs", Unit::Count),
            dist(pooled(&|o| {
                o.runs.values().map(|v| i64::from(*v)).collect()
            })),
        );
        metrics.insert(
            self.metric("sim_wasted_per_workload", Unit::Seconds),
            Distribution::of(
                runs.iter().map(|r| to_s(r.outcome.wasted_ms)).collect(),
                0,
                BTreeMap::new(),
            ),
        );
        Series {
            label: format!("{} {cond}", arm.name()),
            conditions: self.conditions(frozen, cond, arm),
            metrics,
        }
    }

    fn conditions(&self, frozen: &Frozen, cond: Condition, arm: Arm) -> Conditions {
        let p = protocol::policy();
        let policy = [
            ("scheduler", "continuum-scheduler v1 (#920)".to_owned()),
            ("validation_slots", p.validation.slots.to_string()),
            ("aging_step_ms", p.aging_step_ms.to_string()),
            ("starvation_ms", p.starvation_ms.to_string()),
            ("priority", arm.priority_rule().to_owned()),
            ("overlap", arm.mode().name().to_owned()),
        ];
        let arrivals = match cond.compression {
            1 => "observed gaps".to_owned(),
            c => format!("observed gaps / {c} (stress)"),
        };
        let environment = [
            ("simulator", self.method()),
            ("arrivals", arrivals),
            (
                "gate_cost",
                "observed first-attempt merge_group ci_execution".to_owned(),
            ),
        ];
        let map = |pairs: &[(&str, String)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.clone()))
                .collect()
        };
        Conditions {
            cohort: frozen.cohort(),
            workload: self.holdout_pin(cond),
            policy: map(&policy),
            environment: map(&environment),
            commands: vec!["cargo run --locked -q -p continuum-experiment -- report".into()],
        }
    }

    /// The full report. Identical inputs give identical bytes.
    pub fn render(&self, frozen: &Frozen) -> Result<String, Error> {
        let mut out = String::new();
        self.render_protocol(&mut out);
        for cond in conditions() {
            self.render_condition(&mut out, cond);
        }
        self.render_summary(&mut out);
        self.render_design(&mut out);
        let hist = Condition {
            shape: Shape::Historical,
            compression: 1,
        };
        let base = self.series(frozen, hist, Arm::Baseline);
        let _ = writeln!(
            out,
            "\n== simulated baseline beside the frozen baseline (#919)"
        );
        out.push_str(&compare::render(
            &compare::compare(&frozen.series(), &base).map_err(Error::Compare)?,
        ));
        for cond in conditions() {
            let base = self.series(frozen, cond, Arm::Baseline);
            let _ = writeln!(
                out,
                "\n== treatments vs baseline series, {cond} (pooled holdout)"
            );
            for arm in Arm::TREATMENTS {
                let c = compare::compare(&base, &self.series(frozen, cond, arm))
                    .map_err(Error::Compare)?;
                for r in &c.rows {
                    let p50 = |d: &Option<Distribution>| {
                        d.as_ref()
                            .and_then(|d| d.p50)
                            .map_or("-".into(), |v| v.to_string())
                    };
                    let delta = r.p50_delta().map_or("-".into(), |v| format!("{v:+}"));
                    let _ = writeln!(
                        out,
                        "  {:<16} {:<24} base50 {:>6} trial50 {:>6} delta50 {:>6}",
                        arm.name(),
                        r.id.name,
                        p50(&r.baseline),
                        p50(&r.trial),
                        delta
                    );
                }
                let treatment: Vec<String> = c.differences.iter().map(|d| d.key.clone()).collect();
                let _ = writeln!(
                    out,
                    "  {:<16} differing: {}",
                    arm.name(),
                    treatment.join(", ")
                );
            }
        }
        let _ = writeln!(
            out,
            "\nDescriptive only: a simulation of the scheduler over resampled and historical arrivals, not a measurement of a live system."
        );
        Ok(out)
    }

    fn render_protocol(&self, out: &mut String) {
        let p = protocol::policy();
        let _ = writeln!(out, "policy experiment ({SCHEMA}), Mill Board #922");
        let _ = writeln!(
            out,
            "baseline policy: continuum-scheduler v1, {} validation slots, aging step {} ms, starvation {} ms, exclusive lock per footprint key",
            p.validation.slots, p.aging_step_ms, p.starvation_ms
        );
        let _ = writeln!(out, "arms:");
        for arm in Arm::ALL {
            let _ = writeln!(
                out,
                "  {:<16} priority {}; overlap {}",
                arm.name(),
                arm.priority_rule(),
                arm.mode().name()
            );
        }
        let _ = writeln!(
            out,
            "history cut points: gate cost s {:?}, footprint paths {:?}",
            self.cuts.cost, self.cuts.footprint
        );
        let _ = writeln!(
            out,
            "synthetic workloads: #919 matched pairs, {CHANGES} changes, {SHARED_PATHS} shared paths"
        );
        let _ = writeln!(
            out,
            "  design seeds {DESIGN_SEEDS:?} (reported, no verdict)"
        );
        for (seed, d) in &self.digests {
            let _ = writeln!(out, "  holdout seed {seed} workload sha256 {d}");
        }
        let h = &self.historical;
        let mut reasons: BTreeMap<&str, usize> = BTreeMap::new();
        for r in h.excluded.values() {
            *reasons.entry(r).or_insert(0) += 1;
        }
        let _ = writeln!(
            out,
            "historical workload: {} merged PRs as jobs, {} overlapping pairs from the replay; excluded {:?}",
            h.jobs.len(),
            h.overlap_pairs,
            reasons
        );
        let _ = writeln!(out, "arrival compressions {COMPRESSIONS:?}");
        let _ = writeln!(
            out,
            "guardrails (each paired workload, treatment vs baseline): correctness = no violation; p90 latency <= {}% + {} s; max wait <= {}% + {} s; waste <= {}% of passing run time",
            thresholds::P90_PCT,
            thresholds::SLACK_MS / 1000,
            thresholds::MAX_WAIT_PCT,
            thresholds::SLACK_MS / 1000,
            thresholds::WASTE_PCT
        );
        let _ = writeln!(
            out,
            "rollback: any trip disables the treatment in that condition and overall; win = p50 latency >= {}% lower; candidate = no trip and wins on >= {}% of workloads",
            thresholds::WIN_PCT,
            thresholds::WIN_SHARE_PCT
        );
    }

    fn render_condition(&self, out: &mut String, cond: Condition) {
        let _ = writeln!(out, "\n== {cond} (holdout)");
        let _ = writeln!(
            out,
            "  {:<16} {:>7} {:>7} {:>8} {:>7} {:>6} {:>5}  verdict",
            "arm", "p50 s", "p90 s", "maxwait", "waste", "wins", "trips"
        );
        for arm in Arm::ALL {
            let runs = self
                .holdout
                .get(&(cond, arm))
                .map_or(&[][..], Vec::as_slice);
            let pooled = pooled_measures(runs);
            let (wins, trips, verdict) = match self.evaluations.get(&(cond, arm)) {
                Some(e) => (
                    format!("{}/{}", e.wins, e.of),
                    e.trips.len().to_string(),
                    e.verdict.name(),
                ),
                None => ("-".into(), "-".into(), "reference"),
            };
            let _ = writeln!(
                out,
                "  {:<16} {:>7} {:>7} {:>8} {:>7} {:>6} {:>5}  {}",
                arm.name(),
                protocol::secs(pooled.p50),
                protocol::secs(pooled.p90),
                protocol::secs(pooled.max_wait),
                protocol::pct(pooled.wasted, pooled.useful),
                wins,
                trips,
                verdict
            );
        }
        for arm in Arm::TREATMENTS {
            let Some(e) = self.evaluations.get(&(cond, arm)) else {
                continue;
            };
            for t in &e.trips {
                let _ = writeln!(
                    out,
                    "  trip {} {}: {} baseline {} trial {}",
                    arm.name(),
                    t.workload,
                    t.guardrail,
                    t.baseline,
                    t.trial
                );
            }
        }
    }

    fn render_summary(&self, out: &mut String) {
        let _ = writeln!(out, "\n== overall verdicts (holdout)");
        for arm in Arm::TREATMENTS {
            let verdicts: Vec<Verdict> = conditions()
                .into_iter()
                .filter_map(|c| self.evaluations.get(&(c, arm)).map(|e| e.verdict.clone()))
                .collect();
            let caveat = arm.caveat().map_or(String::new(), |c| format!("; {c}"));
            let _ = writeln!(
                out,
                "  {:<16} {}{caveat}",
                arm.name(),
                Verdict::overall(&verdicts).name()
            );
        }
        let _ = writeln!(
            out,
            "  baseline         retained: the deterministic #920 policy stays the default; nothing here changes production scheduling"
        );
    }

    fn render_design(&self, out: &mut String) {
        let _ = writeln!(
            out,
            "\n== design seeds (not used for verdicts): pooled p50 latency s"
        );
        for cond in conditions()
            .into_iter()
            .filter(|c| c.shape != Shape::Historical)
        {
            let cells: Vec<String> = Arm::ALL
                .iter()
                .map(|&arm| {
                    let runs = self.design.get(&(cond, arm)).map_or(&[][..], Vec::as_slice);
                    format!(
                        "{} {}",
                        arm.name(),
                        protocol::secs(pooled_measures(runs).p50)
                    )
                })
                .collect();
            let _ = writeln!(out, "  {cond}: {}", cells.join(", "));
        }
    }
}

/// Measures over every job of `runs` pooled together.
pub(crate) fn pooled_measures(runs: &[Run]) -> Measures {
    let mut all = Outcome::default();
    for (n, r) in runs.iter().enumerate() {
        let offset = u32::try_from(n).unwrap_or(u32::MAX).saturating_mul(1 << 16);
        for (i, v) in &r.outcome.latency {
            all.latency.insert(offset.saturating_add(*i), *v);
        }
        for (i, v) in &r.outcome.wait {
            all.wait.insert(offset.saturating_add(*i), *v);
        }
        all.wasted_ms += r.outcome.wasted_ms;
        all.useful_ms += r.outcome.useful_ms;
        all.violations.extend(r.outcome.violations.iter().cloned());
    }
    Measures::of(&all)
}
