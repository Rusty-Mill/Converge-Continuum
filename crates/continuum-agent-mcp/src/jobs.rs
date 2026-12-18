//! Agent access to an [`ExecutionPort`]: submit and read jobs under the same
//! quotas as the event tools. The port authorizes every call; nothing is served
//! from a copy, so an unreachable port is always `unavailable`.

use crate::{Class, GatewayError, Meter};
use continuum_ports::{
    AuthContext, ExecutionPort, IdempotencyKey, Job, JobId, JobSpec, Submission,
};
use std::fmt;
use std::sync::Arc;

/// Jobs through any execution port, for example the worker pool's.
pub struct Jobs {
    port: Box<dyn ExecutionPort + Send + Sync>,
    meter: Arc<Meter>,
}

impl fmt::Debug for Jobs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Jobs").finish_non_exhaustive()
    }
}

impl Jobs {
    /// Serve `port`, charging `meter` (pass [`crate::Gateway::meter`] to share
    /// one budget per principal with the event tools).
    pub fn new(port: Box<dyn ExecutionPort + Send + Sync>, meter: Arc<Meter>) -> Self {
        Self { port, meter }
    }

    /// Queue `spec`. Needs `SubmitJobs` on its repository. A retry under the same
    /// key replays the first job; the same key for another spec is refused.
    pub fn submit(
        &self,
        auth: &AuthContext,
        key: &IdempotencyKey,
        spec: &JobSpec,
    ) -> Result<Submission, GatewayError> {
        self.meter.charge(auth, Class::Write)?;
        Ok(self.port.submit(auth, key, spec)?)
    }

    /// The job as it stands. Needs `ReadJobs` on its repository; an unreadable
    /// job is indistinguishable from an unknown one.
    pub fn job(&self, auth: &AuthContext, id: &JobId) -> Result<Job, GatewayError> {
        self.meter.charge(auth, Class::Read)?;
        Ok(self.port.job(auth, id)?)
    }
}
