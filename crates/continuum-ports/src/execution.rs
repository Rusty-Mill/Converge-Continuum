//! Execution API: bounded validation jobs and their immutable evidence.

use crate::{AuthContext, ContractVersion, EvidenceRef, IdempotencyKey, PortError, SourceRevision};

name!(
    /// Server-assigned job identity.
    JobId,
    crate::common::MAX_NAME_BYTES
);
name!(
    /// What to run, by stable name (for example `cargo-test`); resolved by the port.
    TaskName,
    crate::common::MAX_NAME_BYTES
);

/// Resource bounds a job may not exceed. Both are at least 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    cpu_seconds: u32,
    memory_mib: u32,
}

impl Limits {
    pub fn new(cpu_seconds: u32, memory_mib: u32) -> Result<Self, PortError> {
        if cpu_seconds == 0 || memory_mib == 0 {
            return Err(PortError::Invalid(
                "Limits: bounds must be at least 1".into(),
            ));
        }
        Ok(Self {
            cpu_seconds,
            memory_mib,
        })
    }
    pub fn cpu_seconds(self) -> u32 {
        self.cpu_seconds
    }
    pub fn memory_mib(self) -> u32 {
        self.memory_mib
    }
}

/// One bounded job at one exact revision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobSpec {
    pub at: SourceRevision,
    pub task: TaskName,
    pub limits: Limits,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Passed,
    Failed,
}

/// The immutable result of a finished job, bound to its spec's revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExecutionEvidence {
    pub verdict: Verdict,
    pub evidence: EvidenceRef,
}

/// `Finished` is terminal: its evidence never changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobState {
    Queued,
    Running,
    Finished(ExecutionEvidence),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Job {
    pub id: JobId,
    pub spec: JobSpec,
    pub state: JobState,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Submission {
    pub job: JobId,
    pub replayed: bool,
}

/// Submit and inspect jobs. How and where jobs run is not part of the contract.
pub trait ExecutionPort {
    fn contract(&self) -> ContractVersion;

    /// Queue `spec`. Needs `SubmitJobs` on `spec.at.repository`. The same key and
    /// spec replays the first job; the same key with another spec is `IdempotencyConflict`.
    fn submit(
        &self,
        auth: &AuthContext,
        key: &IdempotencyKey,
        spec: &JobSpec,
    ) -> Result<Submission, PortError>;

    /// The job as it stands. Needs `ReadJobs` on its repository; without it, or
    /// when unknown, `NotFound`.
    fn job(&self, auth: &AuthContext, id: &JobId) -> Result<Job, PortError>;
}
