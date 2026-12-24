//! One coordinator, the scheduler, a small local pool of workers, and the only
//! journal writer.

use continuum_coordinator::{
    Coordinator, CoordinatorError, JobId, JobSpec, Lease, MAX_ATTEMPTS, MAX_TTL, Name, Outcome,
    Phase,
};
use continuum_journal::{ArtifactId, Journal};
use continuum_scheduler::{
    Class, Decision, Deferral, Finished, Policy, Request, RequestId, Scheduler, Status,
};
use continuum_validation::{Evidence, EvidenceStore, FsArtifacts, StoreError};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::PoolError;
use crate::record::{Ending, Record, Scheduled};
use crate::report::WorkerReport;
use crate::task::{Admission, Task};
use crate::worker::{Assignment, Worker, WorkerError};

/// Most workers one pool runs. The pool is deliberately small and local.
pub const MAX_WORKERS: usize = 16;
/// The coordinator work name of every job a pool submits.
pub const WORK: &str = "validate";
const WORKSPACE_PREFIX: &str = "attempt-";

/// Who cancels a job whose prerequisite ended without verifying.
const BLOCKED_BY: &str = "scheduler";

/// Pool settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// Attempts each job allows (1 to [`MAX_ATTEMPTS`]).
    pub max_attempts: u8,
    /// Lease time on top of a task's process bound, for preparing the
    /// candidate, the runner's tree checks and recording.
    pub allowance: Duration,
    /// Admission rules. The pool's requests are all validation work, so only
    /// `policy.validation` is ever reserved; `policy.development` is the
    /// agent-development budget, which this pool never draws on.
    pub policy: Policy,
}

/// How a finished attempt was settled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Settled {
    /// Passing evidence was recorded and the coordinator verified the job,
    /// pointing at this [`WorkerReport`] artifact. Not an authorization.
    Verified { lease: Lease, report: ArtifactId },
    /// The attempt failed; the coordinator requeues or fails the job.
    Failed { lease: Lease, reason: Name },
    /// The attempt was no longer live (expired, superseded or cancelled), so
    /// its result was neither recorded nor reported.
    Discarded { lease: Lease },
}

/// What one [`Pool::step`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    /// Jobs whose lease ran out.
    pub expired: Vec<JobId>,
    pub settled: Vec<Settled>,
    /// Attempts handed to workers.
    pub dispatched: Vec<Lease>,
    /// Scheduler decisions and releases journaled by this step, in order.
    pub recorded: Vec<Record>,
}

struct Pending {
    task: Arc<Task>,
    ttl: u64,
}

struct Running {
    lease: Lease,
    task: Arc<Task>,
    cancel: Arc<AtomicBool>,
    handle: JoinHandle<Result<Evidence, WorkerError>>,
    workspace: PathBuf,
    logs: PathBuf,
}

struct Slot {
    worker: Arc<dyn Worker>,
    running: Option<Running>,
}

/// An admitted job holding its scheduler reservation: waiting for an idle
/// worker that admits it, or running under `lease`. The reservation follows
/// the live lease, not the worker thread.
struct Hold {
    job: JobId,
    lease: Option<Lease>,
}

/// A single coordinator driving a small pool of local workers.
///
/// The pool is the only component that writes: it claims jobs, records
/// evidence and reports results through the coordinator, borrowing the journal
/// for each call. Workers run on their own threads and receive only an
/// [`Assignment`]; they return evidence and nothing else. Every attempt gets
/// its own new directory under `scratch`, deleted once the attempt is settled.
///
/// Call [`Pool::step`] repeatedly: it expires overdue leases (cancelling their
/// runs), settles finished attempts, releases the reservations of attempts
/// that ended, asks the scheduler which jobs to admit and dispatches admitted
/// jobs to idle workers in admission order.
pub struct Pool {
    coordinator: Coordinator,
    scheduler: Scheduler,
    store: EvidenceStore,
    slots: Vec<Slot>,
    tasks: BTreeMap<JobId, Pending>,
    /// In admission order.
    holds: Vec<Hold>,
    /// The last deferral journaled per job, so a repeat is not journaled again.
    deferred: BTreeMap<JobId, Deferral>,
    scratch: PathBuf,
    /// Workspaces of ended attempts whose deletion is deferred.
    leftovers: Vec<PathBuf>,
    config: Config,
}

impl Pool {
    /// A pool over `coordinator` (already loaded from `journal`).
    ///
    /// `scratch` belongs to this pool alone: workspaces a previous pool left
    /// behind in it (a crash) are deleted here, or, while a process of that
    /// pool still has one open, by a later [`Pool::step`]. An attempt never
    /// reuses a workspace, so a leftover does not hold up new work.
    pub fn new(
        journal: &Journal,
        coordinator: Coordinator,
        workers: Vec<Arc<dyn Worker>>,
        scratch: &Path,
        config: Config,
    ) -> Result<Self, PoolError> {
        if !(1..=MAX_WORKERS).contains(&workers.len()) {
            return Err(PoolError::Config("a pool runs 1 to 16 workers"));
        }
        let names: BTreeSet<&Name> = workers.iter().map(|w| w.name()).collect();
        if names.len() != workers.len() {
            return Err(PoolError::Config("worker names must be distinct"));
        }
        if !(1..=MAX_ATTEMPTS).contains(&config.max_attempts) {
            return Err(PoolError::Config("max_attempts must be 1 to 16"));
        }
        let scratch = std::path::absolute(scratch).map_err(|e| io_error("resolve", scratch, e))?;
        std::fs::create_dir_all(&scratch).map_err(|e| io_error("create", &scratch, e))?;
        let scheduler = Scheduler::new(config.policy.clone()).map_err(PoolError::Scheduler)?;
        let leftovers = clear_leftovers(&scratch)?;
        Ok(Self {
            store: EvidenceStore::load(journal).map_err(PoolError::Store)?,
            coordinator,
            scheduler,
            slots: workers
                .into_iter()
                .map(|worker| Slot {
                    worker,
                    running: None,
                })
                .collect(),
            tasks: BTreeMap::new(),
            holds: Vec::new(),
            deferred: BTreeMap::new(),
            scratch,
            leftovers,
            config,
        })
    }

    pub fn coordinator(&self) -> &Coordinator {
        &self.coordinator
    }

    /// The scheduler: request status and free budget per class.
    pub fn scheduler(&self) -> &Scheduler {
        &self.scheduler
    }

    /// Workspaces of ended attempts whose deletion is deferred: each step tries
    /// again. Usually something still has them open, but Windows reports a
    /// permission problem the same way, so one that never leaves this list may
    /// need a person.
    pub fn leftovers(&self) -> &[PathBuf] {
        &self.leftovers
    }

    /// Attempts running now.
    pub fn busy(&self) -> usize {
        self.slots.iter().filter(|s| s.running.is_some()).count()
    }

    /// Queue `task` for admission under `admission`. Its job is identified by
    /// the task's validation key, so a resubmission (for example after a
    /// restart) is the same job; resubmitting a job this pool already
    /// scheduled changes nothing, and resubmitting one that already ended
    /// (verified, integrated, failed, cancelled) restores its outcome for its
    /// dependents without running it. Refused, writing nothing, if no worker admits
    /// the task, its lease would exceed the coordinator's longest, or the
    /// scheduler refuses it (backpressure, a demand beyond the validation
    /// budget, an unknown prerequisite).
    pub fn submit(
        &mut self,
        journal: &mut Journal,
        task: Task,
        admission: Admission,
    ) -> Result<JobId, PoolError> {
        if !self
            .slots
            .iter()
            .any(|s| s.worker.capabilities().admits(&task))
        {
            return Err(PoolError::Unserved);
        }
        let bound = task.bound().saturating_add(self.config.allowance);
        let ttl = u64::try_from(bound.as_millis()).unwrap_or(u64::MAX);
        if ttl > MAX_TTL {
            return Err(PoolError::TooLong { ms: ttl });
        }
        let spec = self.spec(&task)?;
        let id = spec.id();
        if self.scheduler.status(&request_id(&id)).is_some() {
            return Ok(id);
        }
        let request = Request {
            id: request_id(&id),
            workstream: admission.workstream,
            class: Class::Validation,
            priority: admission.priority,
            demand: admission.demand,
            needs: admission.needs.iter().map(request_id).collect(),
            locks: admission.locks,
            // One job per validation key, so there is never an identical
            // request to reuse or follow; reuse stays with the evidence store.
            evidence: None,
        };
        let now = self.coordinator.now().0;
        // A job that already ended (before a restart) keeps its outcome, so
        // its dependents are satisfied or blocked by it, and never runs again.
        if let Some(settled) = self.coordinator.job(&id).and_then(|j| outcome(&j.phase)) {
            self.scheduler
                .restore(request, settled, now)
                .map_err(PoolError::Scheduler)?;
            return Ok(id);
        }
        // Admit on a copy first, so a refusal on either side writes nothing.
        let mut scheduler = self.scheduler.clone();
        scheduler
            .submit(request, now)
            .map_err(PoolError::Scheduler)?;
        let (id, _) = self.coordinator.submit(journal, spec)?;
        self.scheduler = scheduler;
        let task = Arc::new(task);
        self.tasks.insert(id, Pending { task, ttl });
        Ok(id)
    }

    /// The coordinator job `task` is, whether or not it was submitted.
    pub(crate) fn spec(&self, task: &Task) -> Result<JobSpec, PoolError> {
        let key = task.inputs.key();
        let hex: String = key.digest().iter().map(|b| format!("{b:02x}")).collect();
        Ok(JobSpec {
            subject: name(&format!("validation/{hex}"))?,
            work: name(WORK)?,
            max_attempts: self.config.max_attempts,
        })
    }

    /// Cancel job `id`. A run in progress is told to stop; its result will be
    /// discarded. Its scheduler request is released at the next step.
    pub fn cancel(&mut self, journal: &mut Journal, id: JobId, by: Name) -> Result<(), PoolError> {
        self.coordinator.cancel(journal, id, by)?;
        self.signal();
        Ok(())
    }

    /// Record that a promotion performed outside the pool applied verified job
    /// `id`'s result; `record` names that promotion. The pool neither promotes
    /// nor checks the promotion. Refused, writing nothing, unless the job is
    /// verified. A repeat is [`Outcome::Duplicate`] and writes nothing; a
    /// repeat naming another promotion is [`PoolError::AlreadyIntegrated`].
    pub fn integrated(
        &mut self,
        journal: &mut Journal,
        id: JobId,
        record: Name,
    ) -> Result<Outcome, PoolError> {
        let outcome = self.coordinator.integrated(journal, id, record.clone())?;
        // The coordinator's duplicate check ignores the reference.
        match self.phase(&id)? {
            Phase::Integrated { record: by, .. } if *by != record => {
                Err(PoolError::AlreadyIntegrated { by: by.clone() })
            }
            _ => Ok(outcome),
        }
    }

    /// Expire, settle, release, admit, dispatch. Never blocks on a worker.
    /// Tasks of finished jobs are forgotten.
    pub fn step(&mut self, journal: &mut Journal) -> Result<Progress, PoolError> {
        let mut progress = Progress {
            expired: self.coordinator.expire(journal)?,
            ..Progress::default()
        };
        self.signal();
        self.sweep()?;
        for index in 0..self.slots.len() {
            let finished = self.slots[index]
                .running
                .as_ref()
                .is_some_and(|r| r.handle.is_finished());
            if let Some(running) = finished.then(|| self.slots[index].running.take()).flatten() {
                progress.settled.push(self.settle(journal, running)?);
            }
        }
        self.release(journal, &mut progress.recorded)?;
        let coordinator = &self.coordinator;
        self.tasks
            .retain(|id, _| coordinator.job(id).is_some_and(|j| !j.phase.is_terminal()));
        self.admit(journal, &mut progress.recorded)?;
        progress.dispatched = self.dispatch(journal)?;
        Ok(progress)
    }

    /// Give back the reservation of every hold whose attempt ended, and settle
    /// waiting requests whose job ended outside the scheduler (cancelled).
    fn release(&mut self, journal: &mut Journal, out: &mut Vec<Record>) -> Result<(), PoolError> {
        let mut index = 0;
        while index < self.holds.len() {
            let hold = &self.holds[index];
            let phase = self.phase(&hold.job)?;
            let holding = match &hold.lease {
                Some(lease) => phase.lease() == Some(lease),
                // Waiting for a claim: queued, or still leased by a previous pool.
                None => matches!(
                    phase,
                    Phase::Queued | Phase::Claimed(_) | Phase::Executing(_)
                ),
            };
            if holding {
                index += 1;
                continue;
            }
            let ending = ending(phase);
            let job = self.holds.remove(index).job;
            self.end(journal, job, ending, out)?;
        }
        // Never admitted, so there is no run to report: they leave the queue.
        let ended: Vec<JobId> = self
            .tasks
            .keys()
            .filter(|id| self.scheduler.status(&request_id(id)) == Some(Status::Queued))
            .filter(|id| {
                self.coordinator
                    .job(id)
                    .is_some_and(|j| j.phase.is_terminal())
            })
            .copied()
            .collect();
        for job in ended {
            self.end(journal, job, Ending::Cancelled, out)?;
        }
        Ok(())
    }

    /// Report `ending` to the scheduler and journal it.
    fn end(
        &mut self,
        journal: &mut Journal,
        job: JobId,
        ending: Ending,
        out: &mut Vec<Record>,
    ) -> Result<(), PoolError> {
        let id = request_id(&job);
        let decisions = match ending {
            Ending::Passed => self.scheduler.finish(&id, Finished::Passed),
            Ending::Failed => self.scheduler.finish(&id, Finished::Failed),
            Ending::Aborted => self.scheduler.finish(&id, Finished::Aborted),
            Ending::Cancelled => self.scheduler.cancel(&id),
        }
        .map_err(PoolError::Scheduler)?;
        // No request follows another (no evidence keys): only its own requeue.
        if decisions
            .iter()
            .any(|d| !matches!(d, Decision::Requeued { id: r } if *r == id))
        {
            return Err(PoolError::Invariant("a pool request had followers"));
        }
        self.deferred.remove(&job);
        self.record(journal, job, Scheduled::Released(ending), out)
    }

    /// One scheduling pass: hold what is admitted, cancel what is blocked, and
    /// journal each decision acted on (a deferral only when its reason changes).
    fn admit(&mut self, journal: &mut Journal, out: &mut Vec<Record>) -> Result<(), PoolError> {
        let now = self.coordinator.now();
        for decision in self.scheduler.decide(now.0) {
            let scheduled = match decision {
                Decision::Admitted {
                    id, reserved, rank, ..
                } => {
                    let job = JobId(id.0);
                    self.deferred.remove(&job);
                    self.holds.push(Hold { job, lease: None });
                    (job, Scheduled::Admitted { reserved, rank })
                }
                Decision::Deferred { id, reason, rank } => {
                    let job = JobId(id.0);
                    if self.deferred.get(&job) == Some(&reason) {
                        continue;
                    }
                    self.deferred.insert(job, reason.clone());
                    (job, Scheduled::Deferred { reason, rank })
                }
                Decision::Blocked { id, prerequisite } => {
                    let job = JobId(id.0);
                    self.deferred.remove(&job);
                    match self.coordinator.cancel(journal, job, name(BLOCKED_BY)?) {
                        Ok(_) | Err(CoordinatorError::Refused(_)) => {}
                        Err(other) => return Err(PoolError::Coordinator(other)),
                    }
                    let prerequisite = JobId(prerequisite.0);
                    (job, Scheduled::Blocked { prerequisite })
                }
                Decision::Reused { .. }
                | Decision::Coalesced { .. }
                | Decision::Shared { .. }
                | Decision::Requeued { .. } => {
                    return Err(PoolError::Invariant("pool requests carry no evidence key"));
                }
            };
            let (job, scheduled) = scheduled;
            self.record(journal, job, scheduled, out)?;
        }
        Ok(())
    }

    fn record(
        &mut self,
        journal: &mut Journal,
        job: JobId,
        scheduled: Scheduled,
        out: &mut Vec<Record>,
    ) -> Result<(), PoolError> {
        let record = Record {
            job,
            at: self.coordinator.now(),
            scheduled,
        };
        record.append(journal)?;
        out.push(record);
        Ok(())
    }

    fn phase(&self, job: &JobId) -> Result<&Phase, PoolError> {
        self.coordinator
            .job(job)
            .map(|j| &j.phase)
            .ok_or(PoolError::Invariant("a held job is unknown"))
    }

    /// Hand each admitted, queued job, in admission order, to the first idle
    /// worker that admits its task. A job no idle worker admits keeps waiting,
    /// and keeps its reservation.
    fn dispatch(&mut self, journal: &mut Journal) -> Result<Vec<Lease>, PoolError> {
        let mut dispatched = Vec::new();
        for index in 0..self.holds.len() {
            let job = self.holds[index].job;
            if self.holds[index].lease.is_some() || *self.phase(&job)? != Phase::Queued {
                continue;
            }
            let pending = self
                .tasks
                .get(&job)
                .ok_or(PoolError::Invariant("an admitted job has no task"))?;
            let (task, ttl) = (Arc::clone(&pending.task), pending.ttl);
            let idle = self
                .slots
                .iter()
                .position(|s| s.running.is_none() && s.worker.capabilities().admits(&task));
            let Some(slot) = idle else { continue };
            let lease = self.launch(journal, slot, job, task, ttl)?;
            self.holds[index].lease = Some(lease.clone());
            dispatched.push(lease);
        }
        Ok(dispatched)
    }

    /// Tell every run whose attempt is no longer the live lease to stop.
    fn signal(&self) {
        for running in self.slots.iter().filter_map(|s| s.running.as_ref()) {
            if !self.live(&running.lease) {
                running.cancel.store(true, Ordering::SeqCst);
            }
        }
    }

    fn live(&self, lease: &Lease) -> bool {
        self.coordinator
            .job(&lease.job)
            .and_then(|job| job.phase.lease())
            == Some(lease)
    }

    fn settle(&mut self, journal: &mut Journal, running: Running) -> Result<Settled, PoolError> {
        let lease = running.lease.clone();
        let joined = running.handle.join();
        let settled = if !self.live(&lease) {
            Settled::Discarded { lease }
        } else {
            let verdict = match joined {
                Ok(Ok(evidence)) => self.judge(journal, &running.task, &running.logs, &evidence)?,
                Ok(Err(error)) => Verdict::Fail(error.reason()),
                Err(_panic) => Verdict::Fail("worker-crashed"),
            };
            self.report(journal, lease, verdict)?
        };
        self.discard(running.workspace)?;
        Ok(settled)
    }

    /// Delete an ended attempt's workspace, or keep it for a later step.
    fn discard(&mut self, workspace: PathBuf) -> Result<(), PoolError> {
        if !remove_workspace(&workspace)? {
            self.leftovers.push(workspace);
        }
        Ok(())
    }

    /// Try the leftovers again.
    fn sweep(&mut self) -> Result<(), PoolError> {
        let mut index = 0;
        while index < self.leftovers.len() {
            if remove_workspace(&self.leftovers[index])? {
                self.leftovers.remove(index);
            } else {
                index += 1;
            }
        }
        Ok(())
    }

    /// Record the evidence if it is complete, exact and intact, and decide.
    fn judge(
        &mut self,
        journal: &mut Journal,
        task: &Task,
        logs: &Path,
        evidence: &Evidence,
    ) -> Result<Verdict, PoolError> {
        if evidence.inputs() != &task.inputs {
            return Ok(Verdict::Fail("evidence-mismatch"));
        }
        let logs = match FsArtifacts::open(logs) {
            Ok(logs) => logs,
            Err(_) => return Ok(Verdict::Fail("evidence-corrupt")),
        };
        match self.store.record(journal, &logs, evidence) {
            Ok(_) => {}
            Err(StoreError::Incomplete) => return Ok(Verdict::Fail("evidence-incomplete")),
            Err(
                StoreError::LogMissing { .. }
                | StoreError::LogCorrupt { .. }
                | StoreError::LogUnreadable { .. }
                | StoreError::TooManyLogs(_),
            ) => return Ok(Verdict::Fail("evidence-corrupt")),
            Err(other) => return Err(PoolError::Store(other)),
        }
        Ok(match evidence.passed() {
            true => Verdict::Pass(*evidence.inputs().key().digest()),
            false => Verdict::Fail("checks-failed"),
        })
    }

    /// Report the verdict. A refusal means the attempt stopped being live
    /// while it was judged: the result is discarded.
    fn report(
        &mut self,
        journal: &mut Journal,
        lease: Lease,
        verdict: Verdict,
    ) -> Result<Settled, PoolError> {
        let reported = match verdict {
            Verdict::Pass(key) => {
                let report = WorkerReport {
                    job: lease.job,
                    attempt: lease.attempt,
                    worker: lease.worker.clone(),
                    key,
                };
                let (artifact, _) = journal
                    .artifacts()
                    .put(&report.encode())
                    .map_err(PoolError::Artifact)?;
                self.coordinator
                    .succeed(journal, &lease, artifact)
                    .map(|_| Settled::Verified {
                        lease: lease.clone(),
                        report: artifact,
                    })
            }
            Verdict::Fail(text) => {
                let reason = name(text)?;
                self.coordinator
                    .fail(journal, &lease, reason.clone())
                    .map(|_| Settled::Failed {
                        lease: lease.clone(),
                        reason,
                    })
            }
        };
        match reported {
            Ok(settled) => Ok(settled),
            Err(CoordinatorError::Refused(_)) => Ok(Settled::Discarded { lease }),
            Err(other) => Err(PoolError::Coordinator(other)),
        }
    }

    /// Claim job `id` for the idle worker in slot `index` and start its run.
    fn launch(
        &mut self,
        journal: &mut Journal,
        index: usize,
        id: JobId,
        task: Arc<Task>,
        ttl: u64,
    ) -> Result<Lease, PoolError> {
        let worker = Arc::clone(&self.slots[index].worker);
        let lease = self
            .coordinator
            .claim(journal, id, worker.name().clone(), ttl)?;
        self.coordinator.start(journal, &lease)?;
        let workspace = self.scratch.join(format!(
            "{WORKSPACE_PREFIX}{}-{}",
            id.to_hex(),
            lease.attempt
        ));
        if let Err(source) = std::fs::create_dir(&workspace) {
            self.coordinator
                .fail(journal, &lease, name("workspace-io")?)?;
            return Err(io_error("create", &workspace, source));
        }
        let assignment = Assignment {
            lease: lease.clone(),
            task: Arc::clone(&task),
            logs: workspace.join("logs"),
            workspace: workspace.clone(),
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let spawned = std::thread::Builder::new()
            .name(format!("continuum-worker/{}", worker.name()))
            .spawn(move || worker.execute(&assignment, &flag));
        let handle = match spawned {
            Ok(handle) => handle,
            Err(source) => {
                self.coordinator
                    .fail(journal, &lease, name("spawn-failed")?)?;
                self.discard(workspace.clone())?;
                return Err(io_error("spawn worker thread", &workspace, source));
            }
        };
        self.slots[index].running = Some(Running {
            lease: lease.clone(),
            task,
            cancel,
            handle,
            logs: workspace.join("logs"),
            workspace,
        });
        Ok(lease)
    }
}

impl Drop for Pool {
    /// Running attempts are told to stop. Their threads are not joined, and
    /// their leases stay in the journal until they expire.
    fn drop(&mut self) {
        for running in self.slots.iter().filter_map(|s| s.running.as_ref()) {
            running.cancel.store(true, Ordering::SeqCst);
        }
    }
}

enum Verdict {
    /// Passing evidence under this validation key is recorded.
    Pass([u8; 32]),
    Fail(&'static str),
}

fn request_id(job: &JobId) -> RequestId {
    RequestId(job.0)
}

/// How the scheduler request of an attempt that ended in `phase` ends.
fn ending(phase: &Phase) -> Ending {
    match phase {
        Phase::Verified { .. } | Phase::Integrated { .. } => Ending::Passed,
        Phase::Failed => Ending::Failed,
        Phase::Cancelled => Ending::Cancelled,
        Phase::Queued | Phase::Claimed(_) | Phase::Executing(_) => Ending::Aborted,
    }
}

/// The scheduler outcome of a job that already ended, if it has.
fn outcome(phase: &Phase) -> Option<continuum_scheduler::Settled> {
    use continuum_scheduler::Settled as S;
    match phase {
        Phase::Verified { .. } | Phase::Integrated { .. } => Some(S::Passed),
        Phase::Failed => Some(S::Failed),
        Phase::Cancelled => Some(S::Cancelled),
        Phase::Queued | Phase::Claimed(_) | Phase::Executing(_) => None,
    }
}

fn name(text: &str) -> Result<Name, PoolError> {
    Name::new(text).ok_or(PoolError::Invariant("derived name out of bounds"))
}

fn io_error(op: &'static str, path: &Path, source: io::Error) -> PoolError {
    PoolError::Io {
        op,
        path: path.to_path_buf(),
        source,
    }
}

/// Delete `path`. False if that must be deferred ([`in_use`]); gone already is
/// fine.
fn remove_workspace(path: &Path) -> Result<bool, PoolError> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) if in_use(&e) => Ok(false),
        Err(e) => Err(io_error("remove", path, e)),
    }
}

/// Whether a failed deletion looks like a process still using the directory, so
/// is worth deferring: a run being killed, or one a crashed pool left behind. Unix only fails
/// when files appear during the deletion; Windows refuses to delete an open
/// file or a process's current directory (sharing violation) and reports one
/// already being deleted, or a running program, as access denied, which can also
/// be a permanent permission problem.
fn in_use(error: &io::Error) -> bool {
    const ACCESS_DENIED: i32 = 5;
    const SHARING_VIOLATION: i32 = 32;
    error.kind() == io::ErrorKind::DirectoryNotEmpty
        || cfg!(windows)
            && matches!(
                error.raw_os_error(),
                Some(ACCESS_DENIED | SHARING_VIOLATION)
            )
}

/// Delete every attempt workspace a previous pool left in `scratch`; returns
/// those still in use.
fn clear_leftovers(scratch: &Path) -> Result<Vec<PathBuf>, PoolError> {
    let mut in_use = Vec::new();
    let entries = std::fs::read_dir(scratch).map_err(|e| io_error("list", scratch, e))?;
    for entry in entries {
        let entry = entry.map_err(|e| io_error("list", scratch, e))?;
        let ours = entry
            .file_name()
            .to_string_lossy()
            .starts_with(WORKSPACE_PREFIX);
        if ours && !remove_workspace(&entry.path())? {
            in_use.push(entry.path());
        }
    }
    Ok(in_use)
}
