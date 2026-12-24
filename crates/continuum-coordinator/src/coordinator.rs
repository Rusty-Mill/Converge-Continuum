//! The journal-backed coordinator: commands check, append and re-project.

use continuum_journal::{
    ArtifactId, Command, CommandKey, Cursor, EventKind, ExpectedVersion, Journal, NewEvent,
    RecordedEvent, ReplayError, StreamId,
};
use sha2::{Digest as _, Sha256};
use std::{collections::BTreeMap, fmt};

use crate::{
    CoordinatorError,
    event::{Event, Fence, KIND_PREFIX, SCHEMA},
    machine::{Refusal, step},
    model::{Job, JobId, JobSpec, Lease, Millis, Name, Phase},
};

const STREAM_PREFIX: &str = "coordinator/job/";
const KEY_DOMAIN: &[u8] = b"converge.continuum/coordinator-key\0";

/// Where transition times come from. The coordinator reads it itself, so a
/// worker cannot choose the time its lease is checked at.
pub trait Clock {
    fn now(&self) -> Millis;
}

/// The system wall clock. A time before the Unix epoch reads as 0.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Millis {
        let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        Millis(since.map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)))
    }
}

/// Whether a command wrote its transition or found it already in the journal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Committed,
    /// The same transition is already recorded; nothing was written.
    Duplicate,
}

/// Runtime job coordination over one journal.
///
/// State is a projection of the journal's `coordinator.*` events, one stream per
/// job. Each command first catches up from the last applied cursor, so other
/// writers of the same journal are seen, then checks its transition, appends it
/// with an exact stream version and catches up again. Replay re-checks every
/// event with the same rules; one that fails changes nothing and is listed by
/// [`Coordinator::rejected`]. Events of other kinds are skipped.
///
/// The coordinator records runtime state only. It neither authorizes nor
/// performs integration, and it has no priorities: [`Coordinator::queued`] is in
/// submission order, and which job to claim is the caller's choice.
pub struct Coordinator {
    cursor: Cursor,
    jobs: BTreeMap<JobId, Job>,
    rejected: Vec<u64>,
    clock: Box<dyn Clock + Send>,
}

impl fmt::Debug for Coordinator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Coordinator")
            .field("cursor", &self.cursor)
            .field("jobs", &self.jobs)
            .field("rejected", &self.rejected)
            .finish_non_exhaustive()
    }
}

impl Coordinator {
    /// Rebuild state from the whole journal. Transitions take their time from `clock`.
    pub fn load(journal: &Journal, clock: Box<dyn Clock + Send>) -> Result<Self, CoordinatorError> {
        let mut coordinator = Self {
            cursor: Cursor::START,
            jobs: BTreeMap::new(),
            rejected: Vec::new(),
            clock,
        };
        coordinator.sync(journal)?;
        Ok(coordinator)
    }

    /// The time on this coordinator's clock, which stamps its transitions.
    pub fn now(&self) -> Millis {
        self.clock.now()
    }

    /// The journal position applied so far.
    pub fn cursor(&self) -> Cursor {
        self.cursor
    }

    pub fn job(&self, id: &JobId) -> Option<&Job> {
        self.jobs.get(id)
    }

    /// Every job, by id.
    pub fn jobs(&self) -> impl Iterator<Item = &Job> {
        self.jobs.values()
    }

    /// Queued jobs in submission order. No priority is applied.
    pub fn queued(&self) -> Vec<&Job> {
        let mut queued: Vec<&Job> = self
            .jobs
            .values()
            .filter(|j| j.phase == Phase::Queued)
            .collect();
        queued.sort_by_key(|j| j.submitted_seq);
        queued
    }

    /// Journal sequence numbers of `coordinator.*` events refused on replay.
    pub fn rejected(&self) -> &[u64] {
        &self.rejected
    }

    /// Apply journal events written since the last call.
    pub fn sync(&mut self, journal: &Journal) -> Result<(), CoordinatorError> {
        let jobs = &mut self.jobs;
        let rejected = &mut self.rejected;
        let cursor = journal
            .replay(self.cursor, |recorded| {
                apply(jobs, rejected, recorded);
                Ok::<(), std::convert::Infallible>(())
            })
            .map_err(|e| match e {
                ReplayError::Journal(e) => CoordinatorError::Journal(e),
                ReplayError::Apply(never) => match never {},
            })?;
        self.cursor = cursor;
        Ok(())
    }

    /// Queue `spec`. Equal specs are one job: a repeat is a [`Outcome::Duplicate`].
    pub fn submit(
        &mut self,
        journal: &mut Journal,
        spec: JobSpec,
    ) -> Result<(JobId, Outcome), CoordinatorError> {
        let id = spec.id();
        let at = self.clock.now();
        let outcome = self.transition(journal, id, Event::Submitted { spec, at })?;
        Ok((id, outcome))
    }

    /// Lease the queued job `id` to `worker` for `ttl` milliseconds as its next attempt.
    pub fn claim(
        &mut self,
        journal: &mut Journal,
        id: JobId,
        worker: Name,
        ttl: u64,
    ) -> Result<Lease, CoordinatorError> {
        self.sync(journal)?;
        let job = self.jobs.get(&id).ok_or(Refusal::UnknownJob)?;
        let at = self.clock.now();
        let expires_at = Millis(at.0.checked_add(ttl).ok_or(Refusal::InvalidTtl)?);
        let fence = Fence {
            attempt: job.attempts.saturating_add(1),
            worker,
        };
        self.transition(
            journal,
            id,
            Event::Claimed {
                fence,
                at,
                expires_at,
            },
        )?;
        self.lease(&id)
    }

    /// The worker began running its leased attempt.
    pub fn start(
        &mut self,
        journal: &mut Journal,
        lease: &Lease,
    ) -> Result<Outcome, CoordinatorError> {
        let at = self.clock.now();
        self.transition(
            journal,
            lease.job,
            Event::Started {
                fence: fence(lease),
                at,
            },
        )
    }

    /// Extend a live lease to `ttl` milliseconds from now.
    pub fn renew(
        &mut self,
        journal: &mut Journal,
        lease: &Lease,
        ttl: u64,
    ) -> Result<Lease, CoordinatorError> {
        let at = self.clock.now();
        let expires_at = Millis(at.0.checked_add(ttl).ok_or(Refusal::InvalidTtl)?);
        self.transition(
            journal,
            lease.job,
            Event::Renewed {
                fence: fence(lease),
                at,
                expires_at,
            },
        )?;
        self.lease(&lease.job)
    }

    /// The attempt succeeded with `evidence`, already stored in the journal's
    /// artifact store. The job becomes verified, which authorizes nothing.
    pub fn succeed(
        &mut self,
        journal: &mut Journal,
        lease: &Lease,
        evidence: ArtifactId,
    ) -> Result<Outcome, CoordinatorError> {
        let at = self.clock.now();
        self.transition(
            journal,
            lease.job,
            Event::Succeeded {
                fence: fence(lease),
                at,
                evidence,
            },
        )
    }

    /// The attempt failed; the job is requeued while attempts remain.
    pub fn fail(
        &mut self,
        journal: &mut Journal,
        lease: &Lease,
        reason: Name,
    ) -> Result<Outcome, CoordinatorError> {
        let at = self.clock.now();
        self.transition(
            journal,
            lease.job,
            Event::Failed {
                fence: fence(lease),
                at,
                reason,
            },
        )
    }

    /// End every lease that has run out, requeueing or failing its job. Returns
    /// the jobs whose attempt was ended.
    pub fn expire(&mut self, journal: &mut Journal) -> Result<Vec<JobId>, CoordinatorError> {
        self.sync(journal)?;
        let at = self.clock.now();
        let overdue: Vec<(JobId, u8)> = self
            .jobs
            .values()
            .filter_map(|j| {
                j.phase
                    .lease()
                    .filter(|l| l.expires_at <= at)
                    .map(|l| (j.id, l.attempt))
            })
            .collect();
        for &(id, attempt) in &overdue {
            self.transition(journal, id, Event::Expired { attempt, at })?;
        }
        Ok(overdue.into_iter().map(|(id, _)| id).collect())
    }

    /// Cancel a job that is not finished. Later reports under its lease are refused.
    pub fn cancel(
        &mut self,
        journal: &mut Journal,
        id: JobId,
        by: Name,
    ) -> Result<Outcome, CoordinatorError> {
        let at = self.clock.now();
        self.transition(journal, id, Event::Cancelled { by, at })
    }

    /// Record that an integration authorized and performed outside the
    /// coordinator applied this verified job's result; `record` names that
    /// integration (for example a promotion receipt). The coordinator checks only
    /// that the job is verified: it never decides that integration is allowed.
    pub fn integrated(
        &mut self,
        journal: &mut Journal,
        id: JobId,
        record: Name,
    ) -> Result<Outcome, CoordinatorError> {
        let at = self.clock.now();
        self.transition(journal, id, Event::Integrated { record, at })
    }

    fn lease(&self, id: &JobId) -> Result<Lease, CoordinatorError> {
        let job = self.jobs.get(id).ok_or(Refusal::UnknownJob)?;
        job.phase
            .lease()
            .cloned()
            .ok_or(CoordinatorError::Refused(Refusal::StaleFence {
                live: None,
            }))
    }

    fn transition(
        &mut self,
        journal: &mut Journal,
        id: JobId,
        event: Event,
    ) -> Result<Outcome, CoordinatorError> {
        self.sync(journal)?;
        let stream = stream_of(&id)?;
        let key = key_of(&stream, &event)?;
        if journal.lookup(&key).is_some() {
            return Ok(Outcome::Duplicate);
        }
        step(self.jobs.get(&id), id, 0, &event)?;
        let expected = match journal.stream_version(&stream) {
            0 => ExpectedVersion::NoStream,
            v => ExpectedVersion::Exact(v),
        };
        let kind = EventKind::new(event.kind()).map_err(CoordinatorError::Name)?;
        journal.append(Command {
            key,
            stream,
            expected,
            events: vec![NewEvent {
                kind,
                schema: SCHEMA,
                artifacts: event.artifacts(),
                payload: event.encode(),
            }],
        })?;
        self.sync(journal)?;
        Ok(Outcome::Committed)
    }
}

fn fence(lease: &Lease) -> Fence {
    Fence {
        attempt: lease.attempt,
        worker: lease.worker.clone(),
    }
}

fn stream_of(id: &JobId) -> Result<StreamId, CoordinatorError> {
    StreamId::new(format!("{STREAM_PREFIX}{id}")).map_err(CoordinatorError::Name)
}

/// Deterministic command key: equal transitions on one job share a key.
fn key_of(stream: &StreamId, event: &Event) -> Result<CommandKey, CoordinatorError> {
    let mut hash = Sha256::new();
    hash.update(KEY_DOMAIN);
    hash.update(stream.as_str().as_bytes());
    hash.update([0]);
    hash.update(event.identity());
    let digest: [u8; 32] = hash.finalize().into();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    CommandKey::new(format!("co1:{hex}")).map_err(CoordinatorError::Name)
}

/// Project one recorded event, or list it as rejected.
fn apply(jobs: &mut BTreeMap<JobId, Job>, rejected: &mut Vec<u64>, recorded: &RecordedEvent) {
    if !recorded.kind.as_str().starts_with(KIND_PREFIX) {
        return;
    }
    let next = recorded
        .stream
        .as_str()
        .strip_prefix(STREAM_PREFIX)
        .and_then(JobId::from_hex)
        .zip(
            Event::decode(recorded.kind.as_str(), recorded.schema, &recorded.payload)
                .and_then(Result::ok),
        )
        .filter(|(_, event)| event.artifacts() == recorded.artifacts)
        .and_then(|(id, event)| step(jobs.get(&id), id, recorded.seq, &event).ok());
    match next {
        Some(job) => {
            jobs.insert(job.id, job);
        }
        None => rejected.push(recorded.seq),
    }
}
