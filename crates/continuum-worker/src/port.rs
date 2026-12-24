//! The pool behind the `continuum_ports::ExecutionPort` contract.
//!
//! Adds what the pool leaves to its caller: authorization against an
//! `AuthContext`, keys scoped per principal, task names resolved through the
//! host's [`Catalog`], and durable submissions that survive a restart.

use continuum_coordinator::{Job as CoordinatorJob, JobId as PoolJob, Phase};
use continuum_journal::{ArtifactId, Journal};
use continuum_ports::{
    Applied, AuthContext, CONTRACT, ContractVersion, ExecutionPort, IdempotencyKey, Job, JobId,
    JobSpec, JobState, Permission, PortError, Subject, Submission, Verdict,
};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::PoolError;
use crate::catalog::{Catalog, Unresolved};
use crate::pool::{Pool, Progress};
use crate::report::{FailureReport, Unfinished};
use crate::submission::{self, Entry, Submitted};
use crate::task::{Admission, Task};
use continuum_scheduler::Error as SchedulerError;

/// `ExecutionPort` over one [`Pool`] and the journal it writes.
///
/// Clones are handles on the same pool: give one to a server and keep one to
/// call [`PoolPort::step`], which nothing else does.
#[derive(Clone)]
pub struct PoolPort {
    catalog: Arc<Catalog>,
    state: Arc<Mutex<State>>,
}

struct State {
    journal: Journal,
    pool: Pool,
    entries: BTreeMap<JobId, Entry>,
    /// Unfinished jobs, in submission order.
    open: Vec<JobId>,
    /// Tasks of a previous pool not yet resubmitted to this one.
    resume: Vec<(PoolJob, Task, Admission)>,
}

impl fmt::Debug for PoolPort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PoolPort")
            .field("catalog", &self.catalog)
            .finish_non_exhaustive()
    }
}

impl PoolPort {
    /// Serve `catalog` on `pool`, a pool over `journal`.
    ///
    /// Unfinished jobs from before a restart are resolved again and resume at
    /// the next steps. One whose task no longer resolves to the same pool job
    /// (the definition is gone or changed) is finished as failed, never run as
    /// something else. Fails if the repository cannot be read.
    pub fn open(journal: Journal, pool: Pool, catalog: Catalog) -> Result<Self, PoolError> {
        let (entries, open) = submission::load(&journal)?;
        let mut state = State {
            journal,
            pool,
            entries,
            open,
            resume: Vec::new(),
        };
        state.restore(&catalog)?;
        Ok(Self {
            catalog: Arc::new(catalog),
            state: Arc::new(Mutex::new(state)),
        })
    }

    /// One [`Pool::step`], then record the result of every job that ended. Call
    /// it repeatedly; it never waits for a worker.
    pub fn step(&self) -> Result<Progress, PoolError> {
        let mut state = self.lock()?;
        state.resume()?;
        let State { journal, pool, .. } = &mut *state;
        let progress = pool.step(journal)?;
        state.settle()?;
        Ok(progress)
    }

    /// Host access to the pool and its journal, for what the port does not
    /// offer: cancelling, recording an integration, reading evidence. Port
    /// calls wait until `use_pool` returns.
    pub fn with_pool<T>(
        &self,
        use_pool: impl FnOnce(&mut Pool, &mut Journal) -> T,
    ) -> Result<T, PoolError> {
        let mut state = self.lock()?;
        let State { journal, pool, .. } = &mut *state;
        Ok(use_pool(pool, journal))
    }

    fn lock(&self) -> Result<MutexGuard<'_, State>, PoolError> {
        self.state
            .lock()
            .map_err(|_| PoolError::Invariant("pool lock poisoned"))
    }

    fn port_lock(&self) -> Result<MutexGuard<'_, State>, PortError> {
        self.lock().map_err(|e| PortError::Unavailable {
            applied: Applied::No,
            detail: e.to_string(),
        })
    }
}

impl State {
    /// The first job under this key, if any: a replay, or a conflict.
    fn replay(
        &self,
        id: &JobId,
        key: &IdempotencyKey,
        spec: &JobSpec,
    ) -> Result<Option<Submission>, PortError> {
        match self.entries.get(id) {
            None => Ok(None),
            Some(entry) if entry.submitted.spec != *spec => {
                Err(PortError::IdempotencyConflict(key.clone()))
            }
            Some(_) => Ok(Some(Submission {
                job: id.clone(),
                replayed: true,
            })),
        }
    }

    fn restore(&mut self, catalog: &Catalog) -> Result<(), PoolError> {
        for id in self.open.clone() {
            let Some(entry) = self.entries.get(&id) else {
                continue;
            };
            let (pool, spec) = (entry.submitted.pool, entry.submitted.spec.clone());
            let ended = self
                .pool
                .coordinator()
                .job(&pool)
                .is_some_and(|job| ended(&job.phase));
            // Settled from the coordinator's record at the next step.
            if ended {
                continue;
            }
            // Names can share a pool job, so each submission is checked against
            // its own name; only the work to resume is shared.
            match catalog.resolve(&spec.at, &spec.task, spec.limits) {
                Ok((task, admission)) if self.pool.spec(&task)?.id() == pool => {
                    if !self.resume.iter().any(|(job, ..)| *job == pool) {
                        self.resume.push((pool, task, admission));
                    }
                }
                Ok(_) | Err(Unresolved::Refused(_)) => self.withdraw(&id, pool)?,
                Err(Unresolved::Unavailable(why)) => return Err(PoolError::Catalog(why)),
            }
        }
        Ok(())
    }

    /// Resubmit what a previous pool left, oldest first, as backpressure allows:
    /// jobs that ran before the restart all wait again.
    fn resume(&mut self) -> Result<(), PoolError> {
        while let Some((job, task, admission)) = self.resume.first().cloned() {
            match self.pool.submit(&mut self.journal, task, admission) {
                Ok(_) => {}
                Err(PoolError::Scheduler(SchedulerError::Saturated { .. })) => return Ok(()),
                Err(PoolError::Unserved | PoolError::TooLong { .. } | PoolError::Scheduler(_)) => {
                    // No worker serves the work, whatever name asked for it.
                    for id in self.open.clone() {
                        if self.entries.get(&id).map(|e| e.submitted.pool) == Some(job) {
                            self.withdraw(&id, job)?;
                        }
                    }
                }
                Err(e) => return Err(e),
            }
            self.resume.remove(0);
        }
        Ok(())
    }

    /// Finish `id` as withdrawn. Its pool job is left as it is, so other names
    /// can still run it and the same task can be submitted later.
    fn withdraw(&mut self, id: &JobId, pool: PoolJob) -> Result<(), PoolError> {
        let job = self
            .pool
            .coordinator()
            .job(&pool)
            .ok_or(PoolError::Invariant("a submitted job is unknown"))?;
        let evidence = failure(&self.journal, job, Unfinished::Withdrawn)?;
        self.finish(id, Verdict::Failed, evidence)
    }

    /// Record the result of every open job whose pool job ended.
    fn settle(&mut self) -> Result<(), PoolError> {
        for id in self.open.clone() {
            let ended = self
                .entries
                .get(&id)
                .and_then(|e| self.pool.coordinator().job(&e.submitted.pool));
            let Some(job) = ended else { continue };
            let (verdict, evidence) = match &job.phase {
                Phase::Verified { evidence } | Phase::Integrated { evidence, .. } => {
                    (Verdict::Passed, *evidence)
                }
                Phase::Failed => (
                    Verdict::Failed,
                    failure(&self.journal, job, Unfinished::Failed)?,
                ),
                Phase::Cancelled => (
                    Verdict::Failed,
                    failure(&self.journal, job, Unfinished::Cancelled)?,
                ),
                Phase::Queued | Phase::Claimed(_) | Phase::Executing(_) => continue,
            };
            self.finish(&id, verdict, evidence)?;
        }
        Ok(())
    }

    fn finish(
        &mut self,
        id: &JobId,
        verdict: Verdict,
        evidence: ArtifactId,
    ) -> Result<(), PoolError> {
        let finished = submission::finish(&mut self.journal, id, verdict, evidence)?;
        if let Some(entry) = self.entries.get_mut(id) {
            entry.finished = Some(finished);
        }
        self.open.retain(|open| open != id);
        Ok(())
    }

    fn state(&self, entry: &Entry) -> JobState {
        if let Some(finished) = entry.finished {
            return JobState::Finished(finished);
        }
        let phase = self
            .pool
            .coordinator()
            .job(&entry.submitted.pool)
            .map(|job| &job.phase);
        match phase {
            None | Some(Phase::Queued) => JobState::Queued,
            // An ended job is running until the next step records its result.
            Some(_) => JobState::Running,
        }
    }
}

fn ended(phase: &Phase) -> bool {
    phase.is_terminal() || matches!(phase, Phase::Verified { .. })
}

/// Store why `job` gave no passing evidence.
fn failure(
    journal: &Journal,
    job: &CoordinatorJob,
    ending: Unfinished,
) -> Result<ArtifactId, PoolError> {
    let report = FailureReport {
        job: job.id,
        subject: job.spec.subject.clone(),
        ending,
        attempts: job.ended.clone(),
    };
    let (artifact, _) = journal
        .artifacts()
        .put(&report.encode())
        .map_err(PoolError::Artifact)?;
    Ok(artifact)
}

fn port_error(e: PoolError) -> PortError {
    let detail = e.to_string();
    match e {
        PoolError::Scheduler(SchedulerError::Saturated { .. }) => PortError::Unavailable {
            applied: Applied::No,
            detail,
        },
        // Refused before anything was written.
        PoolError::Unserved | PoolError::TooLong { .. } | PoolError::Scheduler(_) => {
            PortError::Invalid(detail)
        }
        // A write may have failed part-way: retry under the same key.
        _ => PortError::Unavailable {
            applied: Applied::Unknown,
            detail,
        },
    }
}

impl ExecutionPort for PoolPort {
    fn contract(&self) -> ContractVersion {
        CONTRACT
    }

    fn submit(
        &self,
        auth: &AuthContext,
        key: &IdempotencyKey,
        spec: &JobSpec,
    ) -> Result<Submission, PortError> {
        auth.require(Permission::SubmitJobs, &spec.at.repository)?;
        let id = submission::id_of(auth, key)?;
        if let Some(first) = self.port_lock()?.replay(&id, key, spec)? {
            return Ok(first);
        }
        // Reads Git, so not under the lock.
        let (task, admission) = self
            .catalog
            .resolve(&spec.at, &spec.task, spec.limits)
            .map_err(|e| match e {
                Unresolved::Refused(why) => PortError::Invalid(why),
                Unresolved::Unavailable(detail) => PortError::Unavailable {
                    applied: Applied::No,
                    detail,
                },
            })?;
        let mut state = self.port_lock()?;
        // The same command may have been submitted meanwhile.
        if let Some(first) = state.replay(&id, key, spec)? {
            return Ok(first);
        }
        let State { journal, pool, .. } = &mut *state;
        let job = pool.submit(journal, task, admission).map_err(port_error)?;
        let submitted = Submitted {
            at: pool.coordinator().now(),
            principal: auth.principal().as_str().to_owned(),
            key: key.as_str().to_owned(),
            spec: spec.clone(),
            pool: job,
        };
        submission::submit(journal, &id, &submitted).map_err(port_error)?;
        state.open.push(id.clone());
        state.entries.insert(
            id.clone(),
            Entry {
                submitted,
                finished: None,
            },
        );
        Ok(Submission {
            job: id,
            replayed: false,
        })
    }

    fn job(&self, auth: &AuthContext, id: &JobId) -> Result<Job, PortError> {
        let state = self.port_lock()?;
        state
            .entries
            .get(id)
            .filter(|e| auth.allows(Permission::ReadJobs, &e.submitted.spec.at.repository))
            .map(|entry| Job {
                id: id.clone(),
                spec: entry.submitted.spec.clone(),
                state: state.state(entry),
            })
            .ok_or_else(|| PortError::NotFound(Subject::Job(id.clone())))
    }
}
