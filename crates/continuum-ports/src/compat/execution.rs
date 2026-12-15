use super::{
    Checked, caller, conflict, contract, ensure, fails, forbidden, key, not_found, ok, outsider,
    violation,
};
use crate::{ExecutionPort, JobId, JobSpec, JobState, Limits, Permission};

/// The Execution port contract, with `spec` a job the port accepts.
pub fn execution_port(port: &dyn ExecutionPort, spec: &JobSpec) -> Checked {
    contract("execution.contract", port.contract())?;
    let repository = &spec.at.repository;
    let submitter = caller(
        "compat:submitter",
        repository,
        &[Permission::SubmitJobs, Permission::ReadJobs],
    )?;
    let rival = caller(
        "compat:rival",
        repository,
        &[Permission::SubmitJobs, Permission::ReadJobs],
    )?;
    let watcher = caller("compat:watcher", repository, &[Permission::ReadJobs])?;
    let other = JobSpec {
        limits: Limits::new(
            spec.limits
                .cpu_seconds()
                .checked_add(1)
                .unwrap_or(u32::MAX - 1),
            spec.limits.memory_mib(),
        )
        .map_err(|e| violation("suite.spec", e.to_string()))?,
        ..spec.clone()
    };

    fails(
        "execution.submit.forbidden",
        port.submit(&watcher, &key("j-0")?, spec),
        forbidden,
    )?;
    let k1 = key("j-1")?;
    let first = ok("execution.submit", port.submit(&submitter, &k1, spec))?;
    ensure("execution.submit.first", !first.replayed, || {
        "first submit reported a replay".into()
    })?;
    let replay = ok(
        "execution.submit.replay",
        port.submit(&submitter, &k1, spec),
    )?;
    ensure(
        "execution.submit.replay",
        replay.replayed && replay.job == first.job,
        || format!("replay returned {replay:?}, first was {first:?}"),
    )?;
    fails(
        "execution.submit.key-conflict",
        port.submit(&submitter, &k1, &other),
        conflict,
    )?;
    let theirs = ok(
        "execution.submit.key-per-principal",
        port.submit(&rival, &k1, &other),
    )?;
    ensure(
        "execution.submit.key-per-principal",
        !theirs.replayed && theirs.job != first.job,
        || format!("another principal's key must be independent, got {theirs:?}"),
    )?;

    let job = ok("execution.job", port.job(&watcher, &first.job))?;
    ensure(
        "execution.job.spec",
        job.id == first.job && job.spec == *spec,
        || format!("job is {job:?}"),
    )?;
    if let JobState::Finished(_) = job.state {
        let again = ok("execution.job.terminal", port.job(&watcher, &first.job))?;
        ensure("execution.job.terminal", again.state == job.state, || {
            "finished evidence changed".into()
        })?;
    }
    fails(
        "execution.job.hidden",
        port.job(&outsider(repository)?, &first.job),
        not_found,
    )?;
    let unknown =
        JobId::new("compat:no-such-job").map_err(|e| violation("suite.job", e.to_string()))?;
    fails(
        "execution.job.unknown",
        port.job(&watcher, &unknown),
        not_found,
    )
}
