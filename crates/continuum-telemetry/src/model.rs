//! Typed observations with provenance. Pure.
//!
//! An [`Observation`] is one metric of one subject, with where it came from
//! (journal events or a history record), whose clock timed it and the source
//! revision it is about. Nothing missing is ever counted as zero: a value is
//! measured, a class, not applicable, or missing with its reason.

use continuum_coordinator::{JobId, Name};
use continuum_cost::{Model, Purpose};
use continuum_history::mainline;
use continuum_history::metrics::{Gap, Metric as HistoryMetric, Unit as HistoryUnit};
use continuum_kernel::ChangeId;
use continuum_validation::Unmeasured;
use sha2::{Digest as _, Sha256};

/// Snapshot schema written by this crate.
pub const SCHEMA: &str = "continuum-telemetry/v1";
/// Analyzer name recorded in every snapshot.
pub const ANALYZER: &str = "continuum-telemetry";

/// A metric projected from `coordinator.*`, `validation.*`, `promotion.*`,
/// `merge.*`, `application.*`, `group.*` and `agent-cost.*` journal events.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LiveMetric {
    /// Submission, or the end of the previous attempt, to this attempt's claim.
    QueueWait,
    /// Claim to start.
    StartDelay,
    /// Start to success, failure report or lease expiry.
    Execution,
    /// How the attempt ended.
    AttemptEnd,
    /// Jobs that became ready earlier and were still queued when this attempt was claimed.
    Bypassed,
    /// Claims of the job.
    Attempts,
    /// Attempts ended by a failure report: directly observed rework.
    FailedAttempts,
    /// Attempts whose lease ran out: directly observed rework.
    ExpiredAttempts,
    /// Success to the `integrated` record.
    IntegrationLag,
    /// Where the job stands at the snapshot's basis.
    JobOutcome,
    /// Where the promotion operation stands at the snapshot's basis.
    PromotionOutcome,
    /// Conditional ref updates the promotion operation recorded.
    PromotionAttempts,
    /// Durable intent to the operation's final outcome.
    IntentToOutcome,
    /// `merge.landed` events on one stream.
    MergeLandings,
    /// User and kernel CPU time of one recorded check, rounded up to a millisecond.
    CheckCpu,
    /// Largest resident set of any one process of a check (runners on Linux).
    CheckPeakResident,
    /// Most memory a check's processes had committed at once (runners on Windows).
    CheckPeakCommitted,
    /// Uncached input tokens agents reported for a change.
    ReportedInputTokens,
    /// Output tokens agents reported for a change.
    ReportedOutputTokens,
    /// Input tokens read from a prompt cache, as reported.
    ReportedCacheReadTokens,
    /// Input tokens written to a prompt cache, as reported.
    ReportedCacheWriteTokens,
    /// Money agents reported spending on a change.
    ReportedCost,
    /// How an attempt to apply a closure onto its expected base ended.
    ApplicationOutcome,
    /// 1 when the attempt retries an earlier one, else 0: directly observed rework.
    ApplicationRetry,
    /// Transactions an integration group pins.
    GroupTransactions,
    /// Changes an integration group carries.
    GroupChanges,
}

impl LiveMetric {
    pub const ALL: [LiveMetric; 26] = [
        LiveMetric::QueueWait,
        LiveMetric::StartDelay,
        LiveMetric::Execution,
        LiveMetric::AttemptEnd,
        LiveMetric::Bypassed,
        LiveMetric::Attempts,
        LiveMetric::FailedAttempts,
        LiveMetric::ExpiredAttempts,
        LiveMetric::IntegrationLag,
        LiveMetric::JobOutcome,
        LiveMetric::PromotionOutcome,
        LiveMetric::PromotionAttempts,
        LiveMetric::IntentToOutcome,
        LiveMetric::MergeLandings,
        LiveMetric::ReportedInputTokens,
        LiveMetric::ReportedOutputTokens,
        LiveMetric::ReportedCacheReadTokens,
        LiveMetric::ReportedCacheWriteTokens,
        LiveMetric::ReportedCost,
        LiveMetric::CheckCpu,
        LiveMetric::CheckPeakResident,
        LiveMetric::CheckPeakCommitted,
        LiveMetric::ApplicationOutcome,
        LiveMetric::ApplicationRetry,
        LiveMetric::GroupTransactions,
        LiveMetric::GroupChanges,
    ];

    pub fn name(self) -> &'static str {
        match self {
            LiveMetric::QueueWait => "queue_wait",
            LiveMetric::StartDelay => "start_delay",
            LiveMetric::Execution => "execution",
            LiveMetric::AttemptEnd => "attempt_end",
            LiveMetric::Bypassed => "bypassed",
            LiveMetric::Attempts => "attempts",
            LiveMetric::FailedAttempts => "failed_attempts",
            LiveMetric::ExpiredAttempts => "expired_attempts",
            LiveMetric::IntegrationLag => "integration_lag",
            LiveMetric::JobOutcome => "job_outcome",
            LiveMetric::PromotionOutcome => "promotion_outcome",
            LiveMetric::PromotionAttempts => "promotion_attempts",
            LiveMetric::IntentToOutcome => "intent_to_outcome",
            LiveMetric::MergeLandings => "merge_landings",
            LiveMetric::ReportedInputTokens => "reported_input_tokens",
            LiveMetric::ReportedOutputTokens => "reported_output_tokens",
            LiveMetric::ReportedCacheReadTokens => "reported_cache_read_tokens",
            LiveMetric::ReportedCacheWriteTokens => "reported_cache_write_tokens",
            LiveMetric::ReportedCost => "reported_cost",
            LiveMetric::CheckCpu => "check_cpu",
            LiveMetric::CheckPeakResident => "check_peak_resident",
            LiveMetric::CheckPeakCommitted => "check_peak_committed",
            LiveMetric::ApplicationOutcome => "application_outcome",
            LiveMetric::ApplicationRetry => "application_retry",
            LiveMetric::GroupTransactions => "group_transactions",
            LiveMetric::GroupChanges => "group_changes",
        }
    }
}

/// A signal about an integrated revision after it landed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MainlineMetric {
    /// Mainline CI on exactly the integrated revision.
    MainCi,
    /// Whether the mainline turned red at it or already was.
    CiBreak,
    /// How the first later landing that passed came about.
    Recovery,
    /// That landing's committer date minus this one's: a gap between landings,
    /// not the time CI took to turn green.
    TimeToPassingLanding,
    /// Later landings' reverts of it or of a commit it brought in.
    Reverts,
    /// Reverts it carries whose target is not in the dataset.
    UnlinkedReverts,
}

impl MainlineMetric {
    pub const ALL: [MainlineMetric; 6] = [
        MainlineMetric::MainCi,
        MainlineMetric::CiBreak,
        MainlineMetric::Recovery,
        MainlineMetric::TimeToPassingLanding,
        MainlineMetric::Reverts,
        MainlineMetric::UnlinkedReverts,
    ];

    pub fn name(self) -> &'static str {
        match self {
            MainlineMetric::MainCi => "main_ci",
            MainlineMetric::CiBreak => "ci_break",
            MainlineMetric::Recovery => "recovery",
            MainlineMetric::TimeToPassingLanding => "time_to_passing_landing",
            MainlineMetric::Reverts => "reverts",
            MainlineMetric::UnlinkedReverts => "unlinked_reverts",
        }
    }
}

/// Any metric a snapshot can hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Metric {
    Live(LiveMetric),
    History(HistoryMetric),
    Mainline(MainlineMetric),
}

/// How a metric's values read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    Millis,
    Count,
    /// Millionths of a US dollar.
    MicroUsd,
    Bytes,
    /// A label such as `succeeded`; never averaged.
    Class,
}

/// What a metric says about the flow, so sources can be compared by role.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    /// Time spent waiting for capacity or people.
    Wait,
    /// Time spent doing the work.
    Work,
    /// Time from done to landed, or end to end.
    Integration,
    /// Work repeated for a recorded reason (a failure, an expiry, a re-run).
    Rework,
    /// Changes whose cause the source does not record (head rewrites, queue ejections).
    Churn,
    /// How much happened.
    Volume,
    /// How work was shared out.
    Fairness,
    /// Resources consumed. CPU time is not elapsed time, so it is not `Work`.
    Cost,
    Outcome,
}

impl Role {
    pub fn name(self) -> &'static str {
        match self {
            Role::Wait => "wait",
            Role::Work => "work",
            Role::Integration => "integration",
            Role::Rework => "rework",
            Role::Churn => "churn",
            Role::Volume => "volume",
            Role::Fairness => "fairness",
            Role::Cost => "cost",
            Role::Outcome => "outcome",
        }
    }
}

impl Metric {
    /// `live.queue_wait`, `history.ci_execution` or `mainline.main_ci`.
    pub fn name(self) -> String {
        match self {
            Metric::Live(m) => format!("live.{}", m.name()),
            Metric::History(m) => format!("history.{}", m.name()),
            Metric::Mainline(m) => format!("mainline.{}", m.name()),
        }
    }

    pub fn unit(self) -> Unit {
        match self {
            Metric::Live(m) => match m {
                LiveMetric::QueueWait
                | LiveMetric::StartDelay
                | LiveMetric::Execution
                | LiveMetric::IntegrationLag
                | LiveMetric::IntentToOutcome
                | LiveMetric::CheckCpu => Unit::Millis,
                LiveMetric::CheckPeakResident | LiveMetric::CheckPeakCommitted => Unit::Bytes,
                LiveMetric::AttemptEnd
                | LiveMetric::JobOutcome
                | LiveMetric::PromotionOutcome
                | LiveMetric::ApplicationOutcome => Unit::Class,
                LiveMetric::ReportedCost => Unit::MicroUsd,
                _ => Unit::Count,
            },
            Metric::History(m) => match m.unit() {
                HistoryUnit::Seconds => Unit::Millis,
                HistoryUnit::Count => Unit::Count,
            },
            Metric::Mainline(m) => match m {
                MainlineMetric::MainCi | MainlineMetric::CiBreak | MainlineMetric::Recovery => {
                    Unit::Class
                }
                MainlineMetric::TimeToPassingLanding => Unit::Millis,
                MainlineMetric::Reverts | MainlineMetric::UnlinkedReverts => Unit::Count,
            },
        }
    }

    pub fn role(self) -> Role {
        use HistoryMetric as H;
        match self {
            Metric::Live(m) => match m {
                LiveMetric::QueueWait | LiveMetric::StartDelay => Role::Wait,
                LiveMetric::Execution => Role::Work,
                LiveMetric::IntegrationLag | LiveMetric::IntentToOutcome => Role::Integration,
                LiveMetric::FailedAttempts
                | LiveMetric::ExpiredAttempts
                | LiveMetric::ApplicationRetry => Role::Rework,
                LiveMetric::Bypassed => Role::Fairness,
                LiveMetric::AttemptEnd
                | LiveMetric::JobOutcome
                | LiveMetric::PromotionOutcome
                | LiveMetric::ApplicationOutcome => Role::Outcome,
                LiveMetric::Attempts
                | LiveMetric::PromotionAttempts
                | LiveMetric::MergeLandings
                | LiveMetric::GroupTransactions
                | LiveMetric::GroupChanges => Role::Volume,
                LiveMetric::ReportedInputTokens
                | LiveMetric::ReportedOutputTokens
                | LiveMetric::ReportedCacheReadTokens
                | LiveMetric::ReportedCacheWriteTokens
                | LiveMetric::ReportedCost => Role::Cost,
                LiveMetric::CheckCpu
                | LiveMetric::CheckPeakResident
                | LiveMetric::CheckPeakCommitted => Role::Cost,
            },
            Metric::History(m) => match m {
                H::FinalQueueWait | H::CiQueue | H::OutOfQueue => Role::Wait,
                H::CiExecution => Role::Work,
                // Review-ready to merge spans development, CI and queue time: end to end, not waiting.
                H::PrElapsed | H::IntegrationLatency | H::ReviewReadyToMerge => Role::Integration,
                H::PrCiReruns | H::FailedQueueAnchorRuns | H::CommitsAfterReview => Role::Rework,
                H::HeadRewrites | H::QueueEjections => Role::Churn,
                H::QueueEntries | H::PrCiRuns | H::QueueAnchorRuns => Role::Volume,
            },
            Metric::Mainline(MainlineMetric::UnlinkedReverts) => Role::Volume,
            Metric::Mainline(_) => Role::Outcome,
        }
    }
}

/// Why a value is missing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Missing {
    /// The interval had not ended at the snapshot's basis.
    Open,
    /// The interval would be negative: the clock readings disagree.
    ClockOrder,
    /// An event that bounds the interval records no time.
    Untimed,
    /// The history source cannot support it, for this reason.
    History(Gap),
    /// No agent reported it for this change.
    NotReported,
    /// Some of the reports added up here leave it out, so the total is unknown.
    PartlyReported,
    /// Nothing was observed after the landing, for this reason.
    Mainline(mainline::Gap),
    /// The validation runner did not measure it, for this reason.
    Usage(Unmeasured),
}

impl Missing {
    pub fn label(self) -> &'static str {
        match self {
            Missing::Open => "open",
            Missing::ClockOrder => "clock_order",
            Missing::Untimed => "untimed",
            Missing::History(g) => g.label(),
            Missing::NotReported => "not_reported",
            Missing::PartlyReported => "partly_reported",
            Missing::Mainline(g) => g.label(),
            Missing::Usage(why) => match why {
                Unmeasured::NotRun => "not_run",
                Unmeasured::NotRecorded => "not_recorded",
                Unmeasured::Unsupported => "unsupported_platform",
                Unmeasured::Killed => "killed",
                Unmeasured::BelowRunner => "below_runner",
                Unmeasured::BelowResolution => "below_resolution",
                Unmeasured::Refused => "refused_by_os",
            },
        }
    }
}

/// One observation's value. Times are milliseconds, memory is bytes and money is
/// millionths of a US dollar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Value {
    Measured(i64),
    /// A number an agent stated about itself; nothing here checked it.
    Reported(i64),
    Class(&'static str),
    /// The measured activity did not happen (e.g. execution of an attempt never started).
    NotApplicable,
    Missing(Missing),
}

/// What an observation is about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Subject {
    Job(JobId),
    /// One claim of a job, by the worker that held its lease.
    Attempt {
        job: JobId,
        attempt: u8,
        worker: Option<Name>,
    },
    /// A journal stream, e.g. a promotion operation, an application attempt or a group.
    Stream(String),
    /// Spend on one exact change revision, for one purpose on one model. Both are
    /// `None` when no agent reported any; `model` alone when a report names none.
    Spend {
        change: ChangeId,
        purpose: Option<Purpose>,
        model: Option<Model>,
    },
    /// One required check of the recorded validation run at journal sequence `run`.
    Check {
        run: u64,
        check: String,
    },
    Pr(u64),
    Run(u64),
    /// An integrated revision, by commit SHA.
    Landing(String),
}

/// A journal event an observation was derived from: its position, kind and payload schema.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventRef {
    pub seq: u64,
    pub kind: &'static str,
    pub schema: u16,
}

/// Where an observation came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Journal {
        stream: String,
        events: Vec<EventRef>,
    },
    /// A record of a pinned history dataset: `prs.jsonl` by PR number, `runs.jsonl` by run id.
    History { file: &'static str, record: u64 },
    /// Records of a pinned mainline dataset: `landings.jsonl` by SHA (the subject
    /// first, unless its predecessor is cited) and `main_runs.jsonl` by run id.
    Mainline {
        landings: Vec<String>,
        runs: Vec<u64>,
    },
}

/// Whose clock timed the observation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Clock {
    /// The coordinator's injected clock, stored in each event.
    Coordinator,
    /// The promoter's injected clock, stored beside each `promotion.*` transition.
    Promotion,
    /// GitHub's API timestamps, whole seconds.
    GitHub,
    /// Committer dates of Git commits, whole seconds: GitHub's clock for a merge
    /// made there, the committer's own for a pushed commit.
    GitCommitter,
    /// The runner's operating system, accounting CPU time to the check.
    ProcessCpu,
}

impl Clock {
    pub fn name(self) -> &'static str {
        match self {
            Clock::Coordinator => "coordinator",
            Clock::Promotion => "promotion",
            Clock::GitHub => "github",
            Clock::GitCommitter => "git_committer",
            Clock::ProcessCpu => "process_cpu",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Observation {
    pub metric: Metric,
    pub subject: Subject,
    pub value: Value,
    /// The exact input it is about: a job's subject (e.g. `group/<id>@<version>`),
    /// a promotion's candidate commit, a check's validation key, a change ID,
    /// an application's closure, a group's identity, a PR's or
    /// run's head SHA, or the integrated revision. `None` when the source names none.
    pub revision: Option<String>,
    pub source: Source,
    /// `None` for counts and sizes, which no clock timed.
    pub clock: Option<Clock>,
}

/// What a snapshot was taken over.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Basis {
    /// The journal up to and including `seq`, whose chained digest is `digest` (hex).
    Journal { seq: u64, digest: String },
    /// A pinned history dataset and the SHA-256 of its `manifest.json`.
    History {
        dataset: String,
        manifest_sha256: String,
    },
}

/// Thresholds and bounds. Every snapshot records them and their digest, so a
/// finding can be traced to the exact configuration that produced it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// Observations kept; the rest are counted in [`Snapshot::dropped`].
    pub max_observations: usize,
    /// Observation indexes a finding cites; the rest are counted.
    pub max_support: usize,
    /// Fewest values a rule needs before it says anything.
    pub min_n: usize,
    /// Wait p50 at least this multiple of work p50 is reported.
    pub wait_over_work: u32,
    /// p90 at least this multiple of p50 is a long tail.
    pub tail_ratio: u32,
    /// Share of subjects (percent) with rework or churn that is reported.
    pub share_pct: u32,
    /// Share of values (percent) missing that is reported.
    pub missing_pct: u32,
    /// Most-loaded worker's claims at least this multiple of the least-loaded's.
    pub fairness_ratio: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            max_observations: 100_000,
            max_support: 10,
            min_n: 5,
            wait_over_work: 2,
            tail_ratio: 4,
            share_pct: 20,
            missing_pct: 10,
            fairness_ratio: 2,
        }
    }
}

impl Config {
    /// SHA-256 (hex) of the canonical encoding of every field, in declaration order.
    pub fn digest(&self) -> String {
        let mut hash = Sha256::new();
        hash.update(b"converge.continuum/telemetry-config\0");
        for v in [
            self.max_observations as u64,
            self.max_support as u64,
            self.min_n as u64,
        ] {
            hash.update(v.to_be_bytes());
        }
        for v in [
            self.wait_over_work,
            self.tail_ratio,
            self.share_pct,
            self.missing_pct,
            self.fairness_ratio,
        ] {
            hash.update(v.to_be_bytes());
        }
        hex(&hash.finalize())
    }
}

/// How a part of the system is covered by a snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Coverage {
    Observed,
    /// Only what agents state about themselves, with this limit.
    ReportedOnly(&'static str),
    /// Events are counted; their payloads are not decoded, for this reason.
    CountedOnly(&'static str),
    /// No source in this snapshot records it, for this reason.
    NotRecorded(&'static str),
}

/// One run of the analyzer over one basis. Advisory: nothing reads it to change policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub basis: Basis,
    pub analyzer_version: &'static str,
    pub config: Config,
    pub observations: Vec<Observation>,
    /// Observations not kept because `config.max_observations` was reached.
    pub dropped: usize,
    /// Journal sequence numbers, in order, of `coordinator.*`, `promotion.*`,
    /// `application.*` and `group.*` events their owning crate refused on replay,
    /// `validation.evidence` events the evidence store could not read, and cost and
    /// transaction events that do not decode; none of them is observed.
    pub rejected: Vec<u64>,
    pub coverage: Vec<(&'static str, Coverage)>,
}

impl Snapshot {
    pub(crate) fn new(basis: Basis, config: Config) -> Self {
        Self {
            basis,
            analyzer_version: env!("CARGO_PKG_VERSION"),
            config,
            observations: Vec::new(),
            dropped: 0,
            rejected: Vec::new(),
            coverage: Vec::new(),
        }
    }

    /// Keep `o` unless the bound is reached, in which case it is counted as dropped.
    pub(crate) fn push(&mut self, o: Observation) {
        if self.observations.len() < self.config.max_observations {
            self.observations.push(o);
        } else {
            self.dropped += 1;
        }
    }

    /// Indexes and values of `metric`'s observations, in snapshot order.
    pub fn of(&self, metric: Metric) -> impl Iterator<Item = (usize, &Observation)> {
        self.observations
            .iter()
            .enumerate()
            .filter(move |(_, o)| o.metric == metric)
    }
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_digest_is_stable_and_field_sensitive() {
        let base = Config::default();
        assert_eq!(base.digest(), Config::default().digest());
        let changed = Config {
            tail_ratio: base.tail_ratio + 1,
            ..base
        };
        assert_ne!(base.digest(), changed.digest());
    }

    #[test]
    fn push_is_bounded() {
        let mut s = Snapshot::new(
            Basis::Journal {
                seq: 0,
                digest: String::new(),
            },
            Config {
                max_observations: 1,
                ..Config::default()
            },
        );
        for n in 0..3 {
            s.push(Observation {
                metric: Metric::Live(LiveMetric::Attempts),
                subject: Subject::Pr(n),
                value: Value::Measured(1),
                revision: None,
                source: Source::History {
                    file: "prs.jsonl",
                    record: n,
                },
                clock: None,
            });
        }
        assert_eq!((s.observations.len(), s.dropped), (1, 2));
    }

    #[test]
    fn every_metric_has_one_name() {
        let names: std::collections::BTreeSet<String> = LiveMetric::ALL
            .iter()
            .map(|m| Metric::Live(*m).name())
            .chain(
                MainlineMetric::ALL
                    .iter()
                    .map(|m| Metric::Mainline(*m).name()),
            )
            .collect();
        assert_eq!(
            names.len(),
            LiveMetric::ALL.len() + MainlineMetric::ALL.len()
        );
    }
}
