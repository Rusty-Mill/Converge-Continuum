//! The predefined protocol: arms, conditions, seeds, guardrails and rollback
//! thresholds, fixed before any holdout run, and the paired evaluation.

use crate::sim::{self, Job, Mode, Outcome};
use continuum_scheduler::{Millis, Policy, Priority, Resources};

/// Seeds used while building the harness. Reported, never used in a verdict.
pub const DESIGN_SEEDS: [u64; 2] = [92_101, 92_102];
/// Holdout seeds: verdicts come from these only.
pub const HOLDOUT_SEEDS: [u64; 8] = [
    92_201, 92_202, 92_203, 92_204, 92_205, 92_206, 92_207, 92_208,
];
/// Arrival compression: 1 = observed gaps, 4 = the same arrivals four times
/// denser (a stress load; the gaps are the observed ones divided by four).
pub const COMPRESSIONS: [u64; 2] = [1, 4];

/// Validation slots of the deterministic baseline (a small local pool).
pub const SLOTS: u32 = 2;

/// The deterministic #920 policy every arm runs. Arms change only job
/// priorities or the overlap mode, never this.
pub fn policy() -> Policy {
    let s = u64::from(SLOTS);
    Policy {
        validation: Resources {
            cpu_millis: sim::DEMAND.cpu_millis * s,
            memory_mib: sim::DEMAND.memory_mib * s,
            disk_mib: sim::DEMAND.disk_mib * s,
            slots: SLOTS,
        },
        development: Resources::ZERO,
        aging_step_ms: 600_000,
        starvation_ms: 7_200_000,
        workstream_slots: SLOTS,
        max_waiting: 4096,
    }
}

/// One policy arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Arm {
    /// #920 as built: equal priority, exclusive locks.
    Baseline,
    /// Shorter merge-gate cost first, the cost known exactly: an oracle, the
    /// most any cost predictor could give this priority rule.
    CostOracle,
    /// Smaller footprint first: a predictor available before running.
    FootprintFirst,
    /// More parallelism: overlapping work runs together, stale runs abort.
    Speculative,
}

impl Arm {
    pub const ALL: [Arm; 4] = [
        Arm::Baseline,
        Arm::CostOracle,
        Arm::FootprintFirst,
        Arm::Speculative,
    ];
    pub const TREATMENTS: [Arm; 3] = [Arm::CostOracle, Arm::FootprintFirst, Arm::Speculative];

    pub fn name(self) -> &'static str {
        match self {
            Arm::Baseline => "baseline",
            Arm::CostOracle => "cost-oracle",
            Arm::FootprintFirst => "footprint-first",
            Arm::Speculative => "speculative",
        }
    }

    /// Why a verdict for this arm cannot be deployed as is, if it cannot.
    pub fn caveat(self) -> Option<&'static str> {
        match self {
            Arm::CostOracle => Some(
                "oracle: knows each run's cost in advance; bounds what a cost predictor could give, not deployable",
            ),
            _ => None,
        }
    }

    /// The priority rule, as a series' policy records it.
    pub fn priority_rule(self) -> &'static str {
        match self {
            Arm::Baseline | Arm::Speculative => "equal (0)",
            Arm::CostOracle => "3 - quartile of exact gate cost among observed gate costs",
            Arm::FootprintFirst => "3 - quartile of footprint among observed footprints",
        }
    }

    pub fn mode(self) -> Mode {
        match self {
            Arm::Speculative => Mode::Speculative,
            _ => Mode::Locked,
        }
    }

    /// The arm's jobs: `jobs` with this arm's priorities.
    pub fn jobs(self, jobs: &[Job], cuts: &Cuts) -> Vec<Job> {
        jobs.iter()
            .map(|j| {
                let priority = match self {
                    Arm::Baseline | Arm::Speculative => Priority(0),
                    Arm::CostOracle => bucket(
                        i64::try_from(j.cost_ms / 1000).unwrap_or(i64::MAX),
                        cuts.cost,
                    ),
                    Arm::FootprintFirst => bucket(
                        i64::try_from(j.footprint).unwrap_or(i64::MAX),
                        cuts.footprint,
                    ),
                };
                Job {
                    priority,
                    ..j.clone()
                }
            })
            .collect()
    }
}

/// History-derived quartile cut points the priority arms bucket by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cuts {
    /// Observed merge-gate cost, seconds.
    pub cost: [i64; 3],
    /// Observed single-change footprint, paths.
    pub footprint: [i64; 3],
}

/// Smaller values rank higher: priority 3 at or below the first cut, 0 above
/// the last.
pub(crate) fn bucket(value: i64, cuts: [i64; 3]) -> Priority {
    let above = cuts.iter().filter(|c| value > **c).count();
    Priority(u8::try_from(3 - above).unwrap_or(0))
}

/// Guardrails and rollback thresholds. Every check compares a treatment with
/// the baseline on the same (paired) workload.
pub mod thresholds {
    use continuum_scheduler::Millis;

    /// Fairness: treatment p90 latency may exceed the baseline's by at most
    /// this percentage, plus [`SLACK_MS`].
    pub const P90_PCT: u64 = 110;
    /// Fairness: treatment max wait may exceed the baseline's by at most this
    /// percentage, plus [`SLACK_MS`].
    pub const MAX_WAIT_PCT: u64 = 125;
    /// Absolute allowance, so a baseline value of zero does not trip on noise.
    pub const SLACK_MS: Millis = 60_000;
    /// Efficiency: aborted run time may be at most this percentage of passing
    /// run time.
    pub const WASTE_PCT: u64 = 5;
    /// A seed is a win when treatment p50 latency is at least this percentage
    /// below the baseline's.
    pub const WIN_PCT: u64 = 1;
    /// A condition's treatment is a candidate when it wins on at least this
    /// percentage of its workloads and trips nothing.
    pub const WIN_SHARE_PCT: usize = 75;
}

/// Measures of one run, in milliseconds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Measures {
    pub p50: Millis,
    pub p90: Millis,
    pub max_wait: Millis,
    pub wasted: Millis,
    pub useful: Millis,
    pub violations: Vec<String>,
}

fn nearest_rank(sorted: &[Millis], pct: usize) -> Millis {
    let i = (pct * sorted.len()).div_ceil(100).max(1);
    sorted.get(i - 1).copied().unwrap_or(0)
}

impl Measures {
    pub fn of(out: &Outcome) -> Self {
        let mut lat: Vec<Millis> = out.latency.values().copied().collect();
        lat.sort_unstable();
        Measures {
            p50: nearest_rank(&lat, 50),
            p90: nearest_rank(&lat, 90),
            max_wait: out.wait.values().copied().max().unwrap_or(0),
            wasted: out.wasted_ms,
            useful: out.useful_ms,
            violations: out.violations.clone(),
        }
    }
}

/// A guardrail a treatment broke on one workload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trip {
    pub workload: String,
    pub guardrail: &'static str,
    pub baseline: String,
    pub trial: String,
}

fn within(trial: Millis, base: Millis, pct: u64) -> bool {
    let limit = base.saturating_mul(pct) / 100 + thresholds::SLACK_MS;
    trial <= limit
}

/// Every guardrail `trial` breaks against `base` on `workload`.
pub fn trips(workload: &str, base: &Measures, trial: &Measures) -> Vec<Trip> {
    let mut out = Vec::new();
    let mut trip = |guardrail, baseline: String, trial: String| {
        out.push(Trip {
            workload: workload.to_owned(),
            guardrail,
            baseline,
            trial,
        });
    };
    if !trial.violations.is_empty() {
        trip("correctness", "0".into(), trial.violations.join("; "));
    }
    if !within(trial.p90, base.p90, thresholds::P90_PCT) {
        trip("p90 latency", secs(base.p90), secs(trial.p90));
    }
    if !within(trial.max_wait, base.max_wait, thresholds::MAX_WAIT_PCT) {
        trip("max wait", secs(base.max_wait), secs(trial.max_wait));
    }
    if trial.wasted.saturating_mul(100) > trial.useful.saturating_mul(thresholds::WASTE_PCT) {
        trip(
            "waste",
            format!("limit {}%", thresholds::WASTE_PCT),
            pct(trial.wasted, trial.useful),
        );
    }
    out
}

/// Whether `trial` wins on p50 latency against `base`.
pub fn wins(base: &Measures, trial: &Measures) -> bool {
    trial.p50.saturating_mul(100) <= base.p50.saturating_mul(100 - thresholds::WIN_PCT)
        && trial.p50 < base.p50
}

/// A treatment's verdict in one condition, or overall.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// A guardrail tripped: the policy is switched off; the baseline stays.
    Disabled,
    /// No guardrail tripped and it did not win often enough: baseline stays.
    NoEffect,
    /// No guardrail tripped and it won on enough paired workloads. A candidate
    /// for a separately authorized live trial, never an automatic change.
    Candidate,
}

impl Verdict {
    pub fn name(&self) -> &'static str {
        match self {
            Verdict::Disabled => "disabled (rollback)",
            Verdict::NoEffect => "no effect (keep baseline)",
            Verdict::Candidate => "candidate (needs a live-trial permission)",
        }
    }

    /// The verdict over paired workloads.
    pub fn of(trips: &[Trip], wins: usize, of: usize) -> Self {
        if !trips.is_empty() {
            return Verdict::Disabled;
        }
        if wins * 100 >= of * thresholds::WIN_SHARE_PCT && of > 0 {
            return Verdict::Candidate;
        }
        Verdict::NoEffect
    }

    /// Overall: disabled anywhere is disabled; otherwise a candidate anywhere.
    pub fn overall(verdicts: &[Verdict]) -> Self {
        if verdicts.contains(&Verdict::Disabled) {
            return Verdict::Disabled;
        }
        if verdicts.contains(&Verdict::Candidate) {
            return Verdict::Candidate;
        }
        Verdict::NoEffect
    }
}

/// Milliseconds as whole seconds, rounded to nearest.
pub fn secs(ms: Millis) -> String {
    ((ms + 500) / 1000).to_string()
}

pub fn pct(part: Millis, whole: Millis) -> String {
    if whole == 0 {
        return "-".into();
    }
    format!("{:.1}%", part as f64 * 100.0 / whole as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(p50: Millis, p90: Millis, max_wait: Millis, wasted: Millis) -> Measures {
        Measures {
            p50,
            p90,
            max_wait,
            wasted,
            useful: 1_000_000,
            violations: Vec::new(),
        }
    }

    #[test]
    fn buckets_rank_small_values_first() {
        let cuts = [10, 20, 30];
        assert_eq!(bucket(5, cuts), Priority(3));
        assert_eq!(bucket(10, cuts), Priority(3));
        assert_eq!(bucket(11, cuts), Priority(2));
        assert_eq!(bucket(30, cuts), Priority(1));
        assert_eq!(bucket(31, cuts), Priority(0));
    }

    #[test]
    fn guardrails_trip_only_past_their_thresholds() {
        let base = m(100_000, 1_000_000, 1_000_000, 0);
        assert!(trips("w", &base, &m(90_000, 1_160_000, 1_310_000, 50_000)).is_empty());
        let names = |t: Vec<Trip>| t.into_iter().map(|t| t.guardrail).collect::<Vec<_>>();
        assert_eq!(
            names(trips("w", &base, &m(90_000, 1_161_000, 1_311_000, 50_001))),
            ["p90 latency", "max wait", "waste"]
        );
        let mut broken = m(1, 1, 1, 0);
        broken.violations.push("job 3 passed twice".into());
        assert_eq!(names(trips("w", &base, &broken)), ["correctness"]);
    }

    #[test]
    fn zero_baselines_get_the_absolute_slack() {
        let base = m(0, 0, 0, 0);
        assert!(trips("w", &base, &m(0, 60_000, 60_000, 0)).is_empty());
        assert_eq!(trips("w", &base, &m(0, 60_001, 0, 0)).len(), 1);
    }

    #[test]
    fn a_win_needs_a_one_percent_lower_median() {
        let base = m(100_000, 0, 0, 0);
        assert!(wins(&base, &m(99_000, 0, 0, 0)));
        assert!(!wins(&base, &m(99_001, 0, 0, 0)));
        assert!(!wins(&m(0, 0, 0, 0), &m(0, 0, 0, 0)));
    }

    #[test]
    fn verdicts_roll_back_on_any_trip() {
        let trip = Trip {
            workload: "w".into(),
            guardrail: "waste",
            baseline: String::new(),
            trial: String::new(),
        };
        assert_eq!(Verdict::of(&[trip], 8, 8), Verdict::Disabled);
        assert_eq!(Verdict::of(&[], 6, 8), Verdict::Candidate);
        assert_eq!(Verdict::of(&[], 5, 8), Verdict::NoEffect);
        assert_eq!(Verdict::of(&[], 0, 0), Verdict::NoEffect);
        assert_eq!(
            Verdict::overall(&[Verdict::Candidate, Verdict::Disabled]),
            Verdict::Disabled
        );
        assert_eq!(
            Verdict::overall(&[Verdict::NoEffect, Verdict::Candidate]),
            Verdict::Candidate
        );
    }

    #[test]
    fn arms_change_only_priorities_or_mode() {
        let job = Job {
            index: 0,
            arrival_ms: 0,
            cost_ms: 300_000,
            keys: ["a".to_owned()].into(),
            footprint: 50,
            priority: Priority(0),
        };
        let cuts = Cuts {
            cost: [200, 400, 800],
            footprint: [2, 4, 8],
        };
        let p = |arm: Arm| arm.jobs(std::slice::from_ref(&job), &cuts)[0].priority;
        assert_eq!(p(Arm::Baseline), Priority(0));
        assert_eq!(p(Arm::CostOracle), Priority(2));
        assert_eq!(p(Arm::FootprintFirst), Priority(0));
        assert_eq!(Arm::Speculative.mode(), Mode::Speculative);
        assert_eq!(Arm::CostOracle.mode(), Mode::Locked);
    }
}
