//! One coordinator, a small local pool of workers, and the only journal writer.

use continuum_coordinator::{
    Coordinator, CoordinatorError, JobId, JobSpec, Lease, MAX_ATTEMPTS, MAX_TTL, Name,
};
use continuum_journal::{ArtifactId, Journal};
use continuum_validation::{Evidence, EvidenceStore, FsArtifacts, StoreError};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::PoolError;
use crate::report::WorkerReport;
use crate::task::Task;
use crate::worker::{Assignment, Worker, WorkerError};

/// Most workers one pool runs. The pool is deliberately small and local.
pub const MAX_WORKERS: usize = 16;
/// The coordinator work name of every job a pool submits.
pub const WORK: &str = "validate";
const WORKSPACE_PREFIX: &str = "attempt-";

/// Pool settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// Attempts each job allows (1 to [`MAX_ATTEMPTS`]).
    pub max_attempts: u8,
    /// Lease time on top of a task's process bound, for preparing the
    /// candidate, the runner's tree checks and recording.
    pub allowance: Duration,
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

/// A single coordinator driving a small pool of local workers.
///
/// The pool is the only component that writes: it claims jobs, records
/// evidence and reports results through the coordinator, borrowing the journal
/// for each call. Workers run on their own threads and receive only an
/// [`Assignment`]; they return evidence and nothing else. Every attempt gets
/// its own new directory under `scratch`, deleted once the attempt is settled.
///
/// Call [`Pool::step`] repeatedly: it expires overdue leases (cancelling their
/// runs), settles finished attempts and dispatches queued jobs to idle workers
/// in submission order.
pub struct Pool {
    coordinator: Coordinator,
    store: EvidenceStore,
    slots: Vec<Slot>,
    tasks: BTreeMap<JobId, Pending>,
    scratch: PathBuf,
    config: Config,
}

impl Pool {
    /// A pool over `coordinator` (already loaded from `journal`).
    ///
    /// `scratch` belongs to this pool alone: workspaces a previous pool left
    /// behind in it (a crash) are deleted here.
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
        clear_leftovers(&scratch)?;
        Ok(Self {
            store: EvidenceStore::load(journal).map_err(PoolError::Store)?,
            coordinator,
            slots: workers
                .into_iter()
                .map(|worker| Slot {
                    worker,
                    running: None,
                })
                .collect(),
            tasks: BTreeMap::new(),
            scratch,
            config,
        })
    }

    pub fn coordinator(&self) -> &Coordinator {
        &self.coordinator
    }

    /// Attempts running now.
    pub fn busy(&self) -> usize {
        self.slots.iter().filter(|s| s.running.is_some()).count()
    }

    /// Queue `task`. Its job is identified by the task's validation key, so a
    /// resubmission (for example after a restart) is the same job. Refused,
    /// writing nothing, if no worker admits the task or its lease would exceed
    /// the coordinator's longest.
    pub fn submit(&mut self, journal: &mut Journal, task: Task) -> Result<JobId, PoolError> {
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
        let hex: String = task
            .inputs
            .key()
            .digest()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let spec = JobSpec {
            subject: name(&format!("validation/{hex}"))?,
            work: name(WORK)?,
            max_attempts: self.config.max_attempts,
        };
        let (id, _) = self.coordinator.submit(journal, spec)?;
        let task = Arc::new(task);
        self.tasks.insert(id, Pending { task, ttl });
        Ok(id)
    }

    /// Cancel job `id`. A run in progress is told to stop; its result will be
    /// discarded.
    pub fn cancel(&mut self, journal: &mut Journal, id: JobId, by: Name) -> Result<(), PoolError> {
        self.coordinator.cancel(journal, id, by)?;
        self.signal();
        Ok(())
    }

    /// Expire, settle, dispatch. Never blocks on a worker. Tasks of finished
    /// jobs are forgotten.
    pub fn step(&mut self, journal: &mut Journal) -> Result<Progress, PoolError> {
        let mut progress = Progress {
            expired: self.coordinator.expire(journal)?,
            ..Progress::default()
        };
        self.signal();
        for index in 0..self.slots.len() {
            let finished = self.slots[index]
                .running
                .as_ref()
                .is_some_and(|r| r.handle.is_finished());
            if let Some(running) = finished.then(|| self.slots[index].running.take()).flatten() {
                progress.settled.push(self.settle(journal, running)?);
            }
        }
        let coordinator = &self.coordinator;
        self.tasks
            .retain(|id, _| coordinator.job(id).is_some_and(|j| !j.phase.is_terminal()));
        for index in 0..self.slots.len() {
            if let Some(lease) = self.dispatch(journal, index)? {
                progress.dispatched.push(lease);
            }
        }
        Ok(progress)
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
        remove_workspace(&running.workspace)?;
        Ok(settled)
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

    /// Give the idle worker in slot `index` the first queued job it admits.
    fn dispatch(
        &mut self,
        journal: &mut Journal,
        index: usize,
    ) -> Result<Option<Lease>, PoolError> {
        let slot = &self.slots[index];
        if slot.running.is_some() {
            return Ok(None);
        }
        let capabilities = slot.worker.capabilities();
        let next = self.coordinator.queued().into_iter().find_map(|job| {
            self.tasks
                .get(&job.id)
                .filter(|p| capabilities.admits(&p.task))
                .map(|p| (job.id, Arc::clone(&p.task), p.ttl))
        });
        let Some((id, task, ttl)) = next else {
            return Ok(None);
        };
        let worker = Arc::clone(&slot.worker);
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
                remove_workspace(&workspace)?;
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
        Ok(Some(lease))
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

fn remove_workspace(path: &Path) -> Result<(), PoolError> {
    match std::fs::remove_dir_all(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(io_error("remove", path, e)),
        _ => Ok(()),
    }
}

/// Delete every attempt workspace a previous pool left in `scratch`.
fn clear_leftovers(scratch: &Path) -> Result<(), PoolError> {
    let entries = std::fs::read_dir(scratch).map_err(|e| io_error("list", scratch, e))?;
    for entry in entries {
        let entry = entry.map_err(|e| io_error("list", scratch, e))?;
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(WORKSPACE_PREFIX)
        {
            remove_workspace(&entry.path())?;
        }
    }
    Ok(())
}
