//! Observations of the live system, projected read-only from the journal.
//!
//! Only `coordinator.*`, `application.*` and `group.*` events their owning crate
//! accepts on replay are observed: [`Coordinator::load`], [`Applications::load`]
//! and [`Groups::load`] re-check every event, and the ones they refuse are listed
//! in [`Snapshot::rejected`] and skipped here. Times are the coordinator's own
//! clock readings stored in the events. Failure reasons, actors, cancellers,
//! integration records and artifacts are never copied or read.

use continuum_application::{Applications, Outcome, Recorded as RecordedApplication};
use continuum_coordinator::{
    Clock as CoordinatorClock, Coordinator, Event, JobId, JobSpec, KIND_PREFIX, Millis, Name,
    Phase, SCHEMA,
};
use continuum_group::{Groups, Recorded as RecordedGroup};
use continuum_journal::{Journal, RecordedEvent, ReplayError};
use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;

use crate::TelemetryError;
use crate::model::{
    Basis, Clock, Config, Coverage, EventRef, LiveMetric, Metric, Missing, Observation, Snapshot,
    Source, Subject, Value, hex,
};

const JOB_STREAM: &str = "coordinator/job/";
const PROMOTION_ATTEMPT: &str = "promotion.attempt";
const MERGE_LANDED: &str = "merge.landed";

/// What the live projection covers, and what it cannot.
pub const COVERAGE: [(&str, Coverage); 8] = [
    ("coordinator jobs and attempts", Coverage::Observed),
    (
        "promotions",
        Coverage::CountedOnly("promotion.attempt counted per stream; its codec is private"),
    ),
    (
        "merge landings",
        Coverage::CountedOnly("merge.landed counted per stream"),
    ),
    ("application attempts", Coverage::Observed),
    ("integration groups", Coverage::Observed),
    (
        "resource use",
        Coverage::NotRecorded("no CPU, memory or runner data in any event"),
    ),
    (
        "model and agent cost",
        Coverage::NotRecorded("no event carries token or cost data"),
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
    let applications = Applications::load(journal)?;
    let groups = Groups::load(journal)?;
    let refused = [
        coordinator.rejected(),
        applications.rejected(),
        groups.rejected(),
    ];
    let rejected: BTreeSet<u64> = refused.into_iter().flatten().copied().collect();
    let mut flow = Flow::default();
    let mut counted: BTreeMap<(String, &'static str), Vec<EventRef>> = BTreeMap::new();
    let cursor = journal
        .replay(continuum_journal::Cursor::START, |e| {
            if !rejected.contains(&e.seq) {
                flow.apply(e);
                count(&mut counted, e);
            }
            Ok::<(), Infallible>(())
        })
        .map_err(|e| match e {
            ReplayError::Journal(e) => TelemetryError::Journal(e),
            ReplayError::Apply(never) => match never {},
        })?;
    let mut snapshot = Snapshot::new(
        Basis::Journal {
            seq: cursor.seq,
            digest: hex(&cursor.digest),
        },
        config,
    );
    snapshot.rejected = rejected.into_iter().collect();
    snapshot.coverage = COVERAGE.to_vec();
    for (id, job) in &flow.jobs {
        let phase = coordinator.job(id).map(|j| &j.phase);
        job_observations(&mut snapshot, *id, job, phase);
    }
    for ((stream, kind), events) in counted {
        let metric = match kind {
            PROMOTION_ATTEMPT => LiveMetric::PromotionAttempts,
            _ => LiveMetric::MergeLandings,
        };
        snapshot.push(Observation {
            metric: Metric::Live(metric),
            subject: Subject::Stream(stream.clone()),
            value: Value::Measured(events.len() as i64),
            revision: None,
            source: Source::Journal { stream, events },
            clock: None,
        });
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

fn count(counted: &mut BTreeMap<(String, &'static str), Vec<EventRef>>, e: &RecordedEvent) {
    let kind = match e.kind.as_str() {
        PROMOTION_ATTEMPT => PROMOTION_ATTEMPT,
        MERGE_LANDED => MERGE_LANDED,
        _ => return,
    };
    counted
        .entry((e.stream.as_str().to_owned(), kind))
        .or_default()
        .push(EventRef {
            seq: e.seq,
            kind,
            schema: e.schema,
        });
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
    match to.at.0.checked_sub(from.at.0) {
        Some(d) => Value::Measured(i64::try_from(d).unwrap_or(i64::MAX)),
        None => Value::Missing(Missing::ClockOrder),
    }
}
