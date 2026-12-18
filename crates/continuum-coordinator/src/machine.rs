//! The transition rules: pure, deterministic, no I/O and no clock.
//!
//! Commands check an event with [`step`] before writing it; replay checks every
//! stored event again with the same function, so a state the rules forbid is
//! never projected, however it reached the journal.

use std::fmt;

use crate::{
    event::{Event, Fence},
    model::{AttemptEnd, Job, JobId, Lease, Millis, Phase},
};

/// Why a transition is not allowed. Nothing is written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// No job was submitted under this id.
    UnknownJob,
    /// A job with this spec exists; equal specs are one job.
    AlreadySubmitted,
    /// `max_attempts` is outside 1 to [`crate::MAX_ATTEMPTS`].
    InvalidSpec,
    /// A submission whose spec does not hash to its job id.
    SpecMismatch,
    /// The lease length is 0 or above [`crate::MAX_TTL`].
    InvalidTtl,
    /// The job is finished.
    Terminal,
    /// Only a queued job can be claimed.
    NotQueued,
    /// The report's attempt is not the job's live lease (superseded, expired or none).
    StaleFence { live: Option<u8> },
    /// The live lease belongs to another worker.
    WrongWorker,
    /// The lease ran out at `expires_at`; the report is too late.
    LeaseExpired { expires_at: Millis },
    /// The lease is still live until `expires_at`; it cannot be expired yet.
    LeaseLive { expires_at: Millis },
    /// The transition needs the other leased phase (start once, report after start).
    WrongPhase,
    /// Only a verified job can be marked integrated.
    NotVerified,
    /// The event's time is before the job's latest event.
    ClockRegressed { last: Millis },
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

/// The state after `event` is applied to `job` (absent before submission).
/// `id` is the job named by the event's stream; `seq` its journal sequence.
pub fn step(job: Option<&Job>, id: JobId, seq: u64, event: &Event) -> Result<Job, Refusal> {
    let Some(job) = job else {
        return submit(id, seq, event);
    };
    if matches!(event, Event::Submitted { .. }) {
        return Err(Refusal::AlreadySubmitted);
    }
    if event.at() < job.last_at {
        return Err(Refusal::ClockRegressed { last: job.last_at });
    }
    if job.phase.is_terminal() {
        return Err(Refusal::Terminal);
    }
    let mut next = job.clone();
    next.last_at = event.at();
    next.phase = match event {
        Event::Submitted { .. } => return Err(Refusal::AlreadySubmitted),
        Event::Claimed {
            fence,
            at,
            expires_at,
        } => claim(job, fence, *at, *expires_at, &mut next)?,
        Event::Started { fence, at } => match &job.phase {
            Phase::Claimed(_) => Phase::Executing(live(job, fence, *at)?.clone()),
            Phase::Executing(_) => {
                live(job, fence, *at)?;
                return Err(Refusal::WrongPhase);
            }
            _ => return Err(stale(job)),
        },
        Event::Renewed {
            fence,
            at,
            expires_at,
        } => {
            let lease = Lease {
                expires_at: ttl_end(*at, *expires_at)?,
                ..live(job, fence, *at)?.clone()
            };
            match job.phase {
                Phase::Claimed(_) => Phase::Claimed(lease),
                _ => Phase::Executing(lease),
            }
        }
        Event::Succeeded {
            fence,
            at,
            evidence,
        } => {
            executing(job, fence, *at)?;
            Phase::Verified {
                evidence: *evidence,
            }
        }
        Event::Failed { fence, at, reason } => {
            executing(job, fence, *at)?;
            end_attempt(
                &mut next,
                AttemptEnd::Failed {
                    reason: reason.clone(),
                },
            )
        }
        Event::Expired { attempt, at } => {
            let lease = job
                .phase
                .lease()
                .filter(|l| l.attempt == *attempt)
                .ok_or_else(|| stale(job))?;
            if *at < lease.expires_at {
                return Err(Refusal::LeaseLive {
                    expires_at: lease.expires_at,
                });
            }
            end_attempt(&mut next, AttemptEnd::Expired)
        }
        Event::Cancelled { .. } => Phase::Cancelled,
        Event::Integrated { record, .. } => match &job.phase {
            Phase::Verified { evidence } => Phase::Integrated {
                evidence: *evidence,
                record: record.clone(),
            },
            _ => return Err(Refusal::NotVerified),
        },
    };
    Ok(next)
}

fn submit(id: JobId, seq: u64, event: &Event) -> Result<Job, Refusal> {
    let Event::Submitted { spec, at } = event else {
        return Err(Refusal::UnknownJob);
    };
    if !spec.valid() {
        return Err(Refusal::InvalidSpec);
    }
    if spec.id() != id {
        return Err(Refusal::SpecMismatch);
    }
    Ok(Job {
        id,
        spec: spec.clone(),
        phase: Phase::Queued,
        attempts: 0,
        ended: Vec::new(),
        submitted_seq: seq,
        last_at: *at,
    })
}

fn claim(
    job: &Job,
    fence: &Fence,
    at: Millis,
    expires_at: Millis,
    next: &mut Job,
) -> Result<Phase, Refusal> {
    if job.phase != Phase::Queued {
        return Err(Refusal::NotQueued);
    }
    // A queued job always has an attempt left: end_attempt fails it otherwise.
    let attempt = job
        .attempts
        .checked_add(1)
        .filter(|a| *a <= job.spec.max_attempts);
    if attempt != Some(fence.attempt) {
        return Err(Refusal::StaleFence { live: None });
    }
    next.attempts = fence.attempt;
    Ok(Phase::Claimed(Lease {
        job: job.id,
        attempt: fence.attempt,
        worker: fence.worker.clone(),
        expires_at: ttl_end(at, expires_at)?,
    }))
}

/// `expires_at` must lie after `at` and at most [`crate::MAX_TTL`] later.
fn ttl_end(at: Millis, expires_at: Millis) -> Result<Millis, Refusal> {
    let ttl = expires_at
        .0
        .checked_sub(at.0)
        .filter(|t| (1..=crate::MAX_TTL).contains(t));
    ttl.map(|_| expires_at).ok_or(Refusal::InvalidTtl)
}

fn stale(job: &Job) -> Refusal {
    Refusal::StaleFence {
        live: job.phase.lease().map(|l| l.attempt),
    }
}

/// The live lease `fence` names, still unexpired at `at`.
fn live<'a>(job: &'a Job, fence: &Fence, at: Millis) -> Result<&'a Lease, Refusal> {
    let lease = job
        .phase
        .lease()
        .filter(|l| l.attempt == fence.attempt)
        .ok_or_else(|| stale(job))?;
    if lease.worker != fence.worker {
        return Err(Refusal::WrongWorker);
    }
    if at >= lease.expires_at {
        return Err(Refusal::LeaseExpired {
            expires_at: lease.expires_at,
        });
    }
    Ok(lease)
}

fn executing(job: &Job, fence: &Fence, at: Millis) -> Result<(), Refusal> {
    live(job, fence, at)?;
    match job.phase {
        Phase::Executing(_) => Ok(()),
        _ => Err(Refusal::WrongPhase),
    }
}

/// Record how the attempt ended; requeue while attempts remain (bounded retry).
fn end_attempt(next: &mut Job, end: AttemptEnd) -> Phase {
    next.ended.push(end);
    if next.attempts < next.spec.max_attempts {
        Phase::Queued
    } else {
        Phase::Failed
    }
}
