//! Observations of the live system, projected read-only from the journal.
//!
//! Only events their owning crate accepts are observed: [`Coordinator::load`]
//! re-checks every `coordinator.*` transition, [`Timelines::read`] every
//! `promotion.*` one, [`Applications::load`] every `application.*` one,
//! [`Groups::load`] every `group.*` one, and [`EvidenceStore`] every `validation.evidence` record,
//! which holds the resource use its runner measured. The ones they refuse are
//! listed in [`Snapshot::rejected`] and skipped here. Times are the owner's own
//! clock readings stored in the events. Failure reasons, actors, cancellers,
//! integration records and artifacts are never copied or read.
//!
//! Agent cost is what agents reported about themselves; see [`crate::cost`].

use continuum_application::{Applications, Outcome, Recorded as RecordedApplication};
use continuum_coordinator::{
    Clock as CoordinatorClock, Coordinator, Event, JobId, JobSpec, KIND_PREFIX, Millis, Name,
    Phase, SCHEMA,
};
use continuum_group::{Groups, Recorded as RecordedGroup};
use continuum_journal::{Journal, RecordedEvent, ReplayError};
use continuum_promotion::{Phase as PromotionPhase, RecordedAt, Step, Timeline, Timelines};
use continuum_validation::{EVIDENCE_KIND, EvidenceStore, PeakKind, Reading, Recorded};
use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;

use crate::TelemetryError;
use crate::cost::Costs;
use crate::model::{
    Basis, Clock, Config, Coverage, EventRef, LiveMetric, Metric, Missing, Observation, Snapshot,
    Source, Subject, Value, hex,
};

const JOB_STREAM: &str = "coordinator/job/";
const ATTEMPT: &str = "promotion.attempt";
const MERGE_LANDED: &str = "merge.landed";

/// What the live projection covers, and what it cannot.
pub const COVERAGE: [(&str, Coverage); 8] = [
    ("coordinator jobs and attempts", Coverage::Observed),
    ("promotion operations", Coverage::Observed),
    (
        "merge landings",
        Coverage::CountedOnly("merge.landed counted per stream"),
    ),
    ("application attempts", Coverage::Observed),
    ("integration groups", Coverage::Observed),
    (
        "CPU and memory of recorded validation checks",
        Coverage::Observed,
    ),
    (
        "model and agent cost",
        Coverage::ReportedOnly("by the agents themselves, for changes in journaled transactions"),
    ),
    (
        "correctness after integration",
        Coverage::NotRecorded("no post-integration regression signal is journaled"),
    ),
];

/// The coordinator is loaded only to re-check events; it is never asked to transition.
struct NoClock;

impl CoordinatorClock for NoClock {
    fn now(&self) -> Millis {
        Millis(0)
    }
}

/// Observe the journal as it stands. Reads only.
pub fn observe(journal: &Journal, config: Config) -> Result<Snapshot, TelemetryError> {
    let coordinator = Coordinator::load(journal, Box::new(NoClock))?;
    let promotions = Timelines::read(journal)?;
    let refused = coordinator.rejected().iter().chain(&promotions.rejected);
    let rejected: BTreeSet<u64> = refused.copied().collect();
    let mut flow = Flow::default();
    let mut costs = Costs::default();
    let mut landings: BTreeMap<String, Vec<EventRef>> = BTreeMap::new();
    let cursor = journal
        .replay(continuum_journal::Cursor::START, |e| {
            if !rejected.contains(&e.seq) {
                flow.apply(e);
                count_landing(&mut landings, e);
                costs.apply(e);
            }
            Ok::<(), Infallible>(())
        })
        .map_err(|e| match e {
            ReplayError::Journal(e) => TelemetryError::Journal(e),
            ReplayError::Apply(never) => match never {},
        })?;
    let evidence = EvidenceStore::load(journal)?;
    let applications = Applications::load(journal)?;
    let groups = Groups::load(journal)?;
    let mut snapshot = Snapshot::new(
        Basis::Journal {
            seq: cursor.seq,
            digest: hex(&cursor.digest),
        },
        config,
    );
    snapshot.rejected = rejected
        .into_iter()
        .chain(evidence.rejected().iter().copied())
        .chain(costs.rejected())
        .chain(applications.rejected().iter().copied())
        .chain(groups.rejected().iter().copied())
        .collect();
    snapshot.rejected.sort_unstable();
    snapshot.coverage = COVERAGE.to_vec();
    for (id, job) in &flow.jobs {
        let phase = coordinator.job(id).map(|j| &j.phase);
        job_observations(&mut snapshot, *id, job, phase);
    }
    for promotion in &promotions.operations {
        promotion_observations(&mut snapshot, promotion);
    }
    for (stream, events) in landings {
        snapshot.push(Observation {
            metric: Metric::Live(LiveMetric::MergeLandings),
            subject: Subject::Stream(stream.clone()),
            value: Value::Measured(events.len() as i64),
            revision: None,
            source: Source::Journal { stream, events },
            clock: None,
        });
    }
    costs.observe(&mut snapshot);
    for run in evidence.runs() {
        usage_observations(&mut snapshot, &run);
    }
    for recorded in applications.iter() {
        application_observations(&mut snapshot, &applications, recorded);
    }
    for recorded in groups.iter() {
        group_observations(&mut snapshot, recorded);
    }
    Ok(snapshot)
}

/// One attempt's outcome and whether it retried another. The failure reason,
/// the actor and the conflicting paths stay in the journal.
fn application_observations(
    s: &mut Snapshot,
    applications: &Applications,
    recorded: &RecordedApplication,
) {
    let application = &recorded.application;
    let class = match application.outcome() {
        Outcome::Applied { .. } => "applied",
        Outcome::Conflicted(_) => "conflicted",
        Outcome::Failed(_) => "failed",
        Outcome::StaleBase { .. } => "stale_base",
    };
    let retried = application.retry_of().and_then(|id| applications.get(id));
    let own = application_event(recorded.seq);
    let cited = retried.map(|r| application_event(r.seq)).into_iter();
    for (metric, value, events) in [
        (
            LiveMetric::ApplicationOutcome,
            Value::Class(class),
            vec![own.clone()],
        ),
        (
            LiveMetric::ApplicationRetry,
            Value::Measured(i64::from(retried.is_some())),
            cited.chain([own]).collect(),
        ),
    ] {
        s.push(untimed(
            metric,
            format!("application/{}", hex(application.id().digest())),
            value,
            application.closure().to_string(),
            events,
        ));
    }
}

fn application_event(seq: u64) -> EventRef {
    EventRef {
        seq,
        kind: continuum_application::EVENT_KIND,
        schema: continuum_application::EVENT_SCHEMA,
    }
}

fn group_observations(s: &mut Snapshot, recorded: &RecordedGroup) {
    let group = &recorded.group;
    let event = EventRef {
        seq: recorded.seq,
        kind: continuum_group::EVENT_KIND,
        schema: continuum_group::EVENT_SCHEMA,
    };
    for (metric, n) in [
        (LiveMetric::GroupTransactions, group.pins().len()),
        (LiveMetric::GroupChanges, group.changes().count()),
    ] {
        s.push(untimed(
            metric,
            format!("group/{}", hex(&group.id().0)),
            Value::Measured(n as i64),
            group.id().to_string(),
            vec![event.clone()],
        ));
    }
}

/// An observation of one stream that no clock timed.
fn untimed(
    metric: LiveMetric,
    stream: String,
    value: Value,
    revision: String,
    events: Vec<EventRef>,
) -> Observation {
    Observation {
        metric: Metric::Live(metric),
        subject: Subject::Stream(stream.clone()),
        value,
        revision: Some(revision),
        source: Source::Journal { stream, events },
        clock: None,
    }
}

/// CPU and peak memory of each check of one recorded run. The two kinds of
/// peak count different things, so each is its own metric: the one the
/// runner's platform does not measure is not applicable, and both are missing
/// when the record does not say which platform it was.
fn usage_observations(s: &mut Snapshot, run: &Recorded<'_>) {
    for result in run.results() {
        let usage = &result.usage;
        let peak = |kind: PeakKind| match usage.peak_kind {
            Some(measured) if measured != kind => Value::NotApplicable,
            _ => measured(usage.peak_bytes, 1),
        };
        let resident = peak(PeakKind::ProcessResident);
        let committed = peak(PeakKind::JobCommitted);
        for (metric, value, clock) in [
            (
                LiveMetric::CheckCpu,
                measured(usage.cpu_us, 1000),
                Some(Clock::ProcessCpu),
            ),
            (LiveMetric::CheckPeakResident, resident, None),
            (LiveMetric::CheckPeakCommitted, committed, None),
        ] {
            s.push(Observation {
                metric: Metric::Live(metric),
                subject: Subject::Check {
                    run: run.seq,
                    check: result.name.clone(),
                },
                value,
                revision: Some(hex(run.key.digest())),
                source: Source::Journal {
                    stream: run.stream(),
                    events: vec![EventRef {
                        seq: run.seq,
                        kind: EVIDENCE_KIND,
                        schema: run.schema,
                    }],
                },
                clock,
            });
        }
    }
}

/// A reading in units of `per`, rounded up so that a measured value is never zero.
fn measured(reading: Reading, per: u64) -> Value {
    match reading {
        Ok(v) => Value::Measured(i64::try_from(v.get().div_ceil(per)).unwrap_or(i64::MAX)),
        Err(why) => Value::Missing(Missing::Usage(why)),
    }
}

fn count_landing(landings: &mut BTreeMap<String, Vec<EventRef>>, e: &RecordedEvent) {
    if e.kind.as_str() != MERGE_LANDED {
        return;
    }
    landings
        .entry(e.stream.as_str().to_owned())
        .or_default()
        .push(EventRef {
            seq: e.seq,
            kind: MERGE_LANDED,
            schema: e.schema,
        });
}

/// Outcome, attempts and duration of one promotion operation. Reasons, the
/// canceller and the observed foreign revision stay in the journal.
fn promotion_observations(s: &mut Snapshot, promotion: &Timeline) {
    let op = &promotion.operation;
    let stream = format!("promotion/{}", op.id.hex());
    let mut push =
        |metric: LiveMetric, value: Value, events: Vec<EventRef>, clock: Option<Clock>| {
            s.push(Observation {
                metric: Metric::Live(metric),
                subject: Subject::Stream(stream.clone()),
                value,
                revision: Some(hex(op.intent.target.candidate.as_bytes())),
                source: Source::Journal {
                    stream: stream.clone(),
                    events,
                },
                clock,
            });
        };
    let (intent, latest) = (promotion.intent, promotion.latest());
    let class = Value::Class(promotion_class(&op.phase));
    push(
        LiveMetric::PromotionOutcome,
        class,
        vec![cite(latest)],
        None,
    );

    // The intent is cited too: it is what shows that zero attempts means none.
    let sent = promotion.later.iter().filter(|step| step.kind == ATTEMPT);
    let events = std::iter::once(&intent).chain(sent).copied().map(cite);
    let attempts = Value::Measured(i64::from(op.attempts));
    push(
        LiveMetric::PromotionAttempts,
        attempts,
        events.collect(),
        None,
    );

    let (time, bounds) = if op.phase.is_final() {
        (promotion_span(intent, latest), vec![intent, latest])
    } else {
        (Value::Missing(Missing::Open), vec![intent])
    };
    let events = bounds.into_iter().flat_map(cite_timed).collect();
    let clock = Some(Clock::Promotion);
    push(LiveMetric::IntentToOutcome, time, events, clock);
}

/// `to - from`. Promotion records an outcome whatever its clock says, so the
/// readings can go back; a build that stored no times left none.
fn promotion_span(from: Step, to: Step) -> Value {
    let (Some(from), Some(to)) = (from.time, to.time) else {
        return Value::Missing(Missing::Untimed);
    };
    elapsed(from.at.0, to.at.0)
}

fn cite(step: Step) -> EventRef {
    EventRef {
        seq: step.seq,
        kind: step.kind,
        schema: step.schema,
    }
}

/// The step and, if it has one, the event that times it.
fn cite_timed(step: Step) -> impl Iterator<Item = EventRef> {
    let time = step.time.map(|time| EventRef {
        seq: time.seq,
        kind: RecordedAt::KIND,
        schema: time.schema,
    });
    std::iter::once(cite(step)).chain(time)
}

fn promotion_class(p: &PromotionPhase) -> &'static str {
    match p {
        PromotionPhase::Prepared => "prepared",
        PromotionPhase::Attempted { .. } => "attempted",
        PromotionPhase::OutcomeUnknown { .. } => "outcome_unknown",
        PromotionPhase::RetryEligible { .. } => "retry_eligible",
        PromotionPhase::Confirmed => "confirmed",
        PromotionPhase::Diverged { .. } => "diverged",
        PromotionPhase::Failed { .. } => "failed",
        PromotionPhase::Canceled => "cancelled",
    }
}

/// A timed point: the event that marks it and its coordinator time.
#[derive(Clone, Copy, Debug)]
struct Mark {
    seq: u64,
    kind: &'static str,
    at: Millis,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    Succeeded,
    Failed,
    Expired,
    Cancelled,
}

impl End {
    fn class(self) -> &'static str {
        match self {
            End::Succeeded => "succeeded",
            End::Failed => "failed",
            End::Expired => "expired",
            End::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug)]
struct Attempt {
    n: u8,
    worker: Name,
    ready: Mark,
    claimed: Mark,
    started: Option<Mark>,
    end: Option<(Mark, End)>,
    bypassed: usize,
}

#[derive(Debug)]
struct JobFlow {
    spec: JobSpec,
    stream: String,
    /// The latest accepted event that changed the job's phase: outcome provenance.
    phase_mark: Mark,
    /// When the job last became claimable: submission or a requeueing end.
    ready: Option<Mark>,
    attempts: Vec<Attempt>,
    succeeded: Option<Mark>,
    integrated: Option<Mark>,
}

/// Every job's timeline, plus the queue as it stood at each event, in journal order.
#[derive(Debug, Default)]
struct Flow {
    jobs: BTreeMap<JobId, JobFlow>,
    /// Queued jobs and the sequence at which each became ready.
    queued: BTreeMap<JobId, u64>,
}

impl Flow {
    fn apply(&mut self, e: &RecordedEvent) {
        if e.schema != SCHEMA || !e.kind.as_str().starts_with(KIND_PREFIX) {
            return;
        }
        let Some(id) = e
            .stream
            .as_str()
            .strip_prefix(JOB_STREAM)
            .and_then(JobId::from_hex)
        else {
            return;
        };
        // Accepted events always decode; anything else was refused upstream.
        let Some(Ok(event)) = Event::decode(e.kind.as_str(), e.schema, &e.payload) else {
            return;
        };
        let mark = Mark {
            seq: e.seq,
            kind: event.kind(),
            at: event.at(),
        };
        if let Event::Submitted { spec, .. } = &event {
            self.jobs.insert(
                id,
                JobFlow {
                    spec: spec.clone(),
                    stream: e.stream.as_str().to_owned(),
                    phase_mark: mark,
                    ready: Some(mark),
                    attempts: Vec::new(),
                    succeeded: None,
                    integrated: None,
                },
            );
            self.queued.insert(id, mark.seq);
            return;
        }
        let bypassed = match &event {
            Event::Claimed { .. } => self.claim(id),
            _ => 0,
        };
        let Some(job) = self.jobs.get_mut(&id) else {
            return;
        };
        if job.step(&event, mark, bypassed) {
            self.queued.insert(id, mark.seq);
        }
        if matches!(event, Event::Cancelled { .. }) {
            self.queued.remove(&id);
        }
    }

    /// Take `id` off the queue and count the jobs ready before it that it passed.
    fn claim(&mut self, id: JobId) -> usize {
        let Some(own) = self.queued.remove(&id) else {
            return 0;
        };
        self.queued.values().filter(|&&seq| seq < own).count()
    }
}

impl JobFlow {
    /// Apply one accepted event; `true` when it puts the job back on the queue.
    fn step(&mut self, event: &Event, mark: Mark, bypassed: usize) -> bool {
        if !matches!(event, Event::Renewed { .. }) {
            self.phase_mark = mark;
        }
        match event {
            Event::Submitted { .. } | Event::Renewed { .. } => false,
            Event::Claimed { fence, .. } => {
                if let Some(ready) = self.ready.take() {
                    self.attempts.push(Attempt {
                        n: fence.attempt,
                        worker: fence.worker.clone(),
                        ready,
                        claimed: mark,
                        started: None,
                        end: None,
                        bypassed,
                    });
                }
                false
            }
            Event::Started { .. } => {
                if let Some(a) = self.attempts.last_mut() {
                    a.started = Some(mark);
                }
                false
            }
            Event::Succeeded { .. } => {
                let _ = self.end(mark, End::Succeeded);
                self.succeeded = Some(mark);
                false
            }
            Event::Failed { .. } => self.end(mark, End::Failed),
            Event::Expired { .. } => self.end(mark, End::Expired),
            Event::Cancelled { .. } => {
                let _ = self.end(mark, End::Cancelled);
                self.ready = None;
                false
            }
            Event::Integrated { .. } => {
                self.integrated = Some(mark);
                false
            }
        }
    }

    /// End the live attempt; a failed or expired one requeues while attempts remain.
    fn end(&mut self, mark: Mark, end: End) -> bool {
        let Some(a) = self.attempts.last_mut().filter(|a| a.end.is_none()) else {
            return false;
        };
        a.end = Some((mark, end));
        let requeue = matches!(end, End::Failed | End::Expired)
            && self.attempts.len() < usize::from(self.spec.max_attempts);
        if requeue {
            self.ready = Some(mark);
        }
        requeue
    }
}

fn job_observations(s: &mut Snapshot, id: JobId, job: &JobFlow, phase: Option<&Phase>) {
    let revision = Some(job.spec.subject.as_str().to_owned());
    let obs = |metric: LiveMetric, subject: Subject, value: Value, marks: &[Mark]| Observation {
        metric: Metric::Live(metric),
        subject,
        value,
        revision: revision.clone(),
        source: Source::Journal {
            stream: job.stream.clone(),
            events: marks
                .iter()
                .map(|m| EventRef {
                    seq: m.seq,
                    kind: m.kind,
                    schema: SCHEMA,
                })
                .collect(),
        },
        clock: Some(Clock::Coordinator),
    };
    for a in &job.attempts {
        let subject = || Subject::Attempt {
            job: id,
            attempt: a.n,
            worker: Some(a.worker.clone()),
        };
        let end = a.end.map(|(m, _)| m);
        s.push(obs(
            LiveMetric::QueueWait,
            subject(),
            span(a.ready, a.claimed),
            &[a.ready, a.claimed],
        ));
        let start_delay = match (a.started, end) {
            (Some(st), _) => span(a.claimed, st),
            (None, Some(_)) => Value::NotApplicable,
            (None, None) => Value::Missing(Missing::Open),
        };
        let marks: Vec<Mark> = [Some(a.claimed), a.started.or(end)]
            .into_iter()
            .flatten()
            .collect();
        s.push(obs(LiveMetric::StartDelay, subject(), start_delay, &marks));
        let (execution, marks) = match (a.started, end) {
            (Some(st), Some(en)) => (span(st, en), vec![st, en]),
            (Some(st), None) => (Value::Missing(Missing::Open), vec![st]),
            (None, _) => (Value::NotApplicable, Vec::new()),
        };
        s.push(obs(LiveMetric::Execution, subject(), execution, &marks));
        let (class, marks) = match a.end {
            Some((m, e)) => (e.class(), vec![m]),
            None => ("open", vec![a.claimed]),
        };
        s.push(obs(
            LiveMetric::AttemptEnd,
            subject(),
            Value::Class(class),
            &marks,
        ));
        s.push(obs(
            LiveMetric::Bypassed,
            subject(),
            Value::Measured(a.bypassed as i64),
            &[a.claimed],
        ));
    }
    if let Some(ready) = job.ready {
        // Waiting now: the wait is open, not zero and not dropped.
        let next = job.attempts.last().map_or(1, |a| a.n.saturating_add(1));
        s.push(obs(
            LiveMetric::QueueWait,
            Subject::Attempt {
                job: id,
                attempt: next,
                worker: None,
            },
            Value::Missing(Missing::Open),
            &[ready],
        ));
    }
    let claims: Vec<Mark> = job.attempts.iter().map(|a| a.claimed).collect();
    let ended = |want: End| -> Vec<Mark> {
        job.attempts
            .iter()
            .filter_map(|a| a.end.filter(|(_, e)| *e == want).map(|(m, _)| m))
            .collect()
    };
    let (failed, expired) = (ended(End::Failed), ended(End::Expired));
    for (metric, marks) in [
        (LiveMetric::Attempts, &claims),
        (LiveMetric::FailedAttempts, &failed),
        (LiveMetric::ExpiredAttempts, &expired),
    ] {
        let value = Value::Measured(marks.len() as i64);
        s.push(obs(metric, Subject::Job(id), value, marks));
    }
    let (lag, marks) = match (job.succeeded, job.integrated) {
        (Some(done), Some(landed)) => (span(done, landed), vec![done, landed]),
        (Some(done), None) => (Value::Missing(Missing::Open), vec![done]),
        (None, _) => (Value::NotApplicable, Vec::new()),
    };
    s.push(obs(
        LiveMetric::IntegrationLag,
        Subject::Job(id),
        lag,
        &marks,
    ));
    s.push(obs(
        LiveMetric::JobOutcome,
        Subject::Job(id),
        Value::Class(phase.map_or("unknown", phase_class)),
        &[job.phase_mark],
    ));
}

fn phase_class(p: &Phase) -> &'static str {
    match p {
        Phase::Queued => "queued",
        Phase::Claimed(_) => "claimed",
        Phase::Executing(_) => "executing",
        Phase::Verified { .. } => "verified",
        Phase::Integrated { .. } => "integrated",
        Phase::Failed => "failed",
        Phase::Cancelled => "cancelled",
    }
}

/// `to - from`. The coordinator keeps a job's times from going back, so
/// `ClockOrder` marks a broken invariant rather than a guess.
fn span(from: Mark, to: Mark) -> Value {
    elapsed(from.at.0, to.at.0)
}

fn elapsed(from: u64, to: u64) -> Value {
    match to.checked_sub(from) {
        Some(d) => Value::Measured(i64::try_from(d).unwrap_or(i64::MAX)),
        None => Value::Missing(Missing::ClockOrder),
    }
}
