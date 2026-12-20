//! What a worker runs, what a worker can run, and how long a run may take.

use continuum_closure::Closure;
use continuum_coordinator::JobId;
use continuum_scheduler::{Lock, Priority, Resources, Workstream};
use continuum_validation::Inputs;
use std::collections::BTreeSet;
use std::time::Duration;

/// One validation job: materialize `closure` as a candidate and validate it
/// against `inputs`, which were bound to that exact candidate.
///
/// The job's identity is the inputs' [`continuum_validation::ValidationKey`],
/// which binds the applied attempt, repository, base, closure, members, tree,
/// lock, toolchain, tools, environment, policy, scope, checks and log limit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Task {
    pub closure: Closure,
    pub inputs: Inputs,
}

impl Task {
    /// The longest any single process of this task may run: the toolchain
    /// probe, every tool probe and every check.
    pub fn longest_process(&self) -> Duration {
        self.processes().max().unwrap_or(Duration::ZERO)
    }

    /// Wall-clock bound of the whole run: every probe and check at its timeout.
    pub fn bound(&self) -> Duration {
        self.processes()
            .fold(Duration::ZERO, Duration::saturating_add)
    }

    fn processes(&self) -> impl Iterator<Item = Duration> + '_ {
        let inputs = &self.inputs;
        std::iter::once(inputs.toolchain().probe().timeout())
            .chain(inputs.tools().iter().map(|t| t.probe().timeout()))
            .chain(inputs.checks().iter().map(|c| c.timeout()))
    }
}

/// The limits a worker accepts. A task outside them is never assigned to it.
///
/// These are admission limits. The runner itself enforces each process's
/// timeout and the log limit (`continuum-validation`); CPU and memory are not
/// enforced (see `docs/worker-v1.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capabilities {
    /// Most checks in one task.
    pub max_checks: usize,
    /// Longest timeout of any one probe or check.
    pub max_process: Duration,
    /// Largest log limit a task may set.
    pub max_log_bytes: u64,
}

impl Capabilities {
    /// Whether a worker with these limits may run `task`.
    pub fn admits(&self, task: &Task) -> bool {
        task.inputs.checks().len() <= self.max_checks
            && task.longest_process() <= self.max_process
            && task.inputs.max_log_bytes() <= self.max_log_bytes
    }
}

/// How a task is admitted through the scheduler (`continuum-scheduler`).
///
/// The pool submits every task as a [`Class::Validation`] request, so it draws
/// only on the policy's validation budget, never on agent-development capacity.
///
/// [`Class::Validation`]: continuum_scheduler::Class::Validation
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Admission {
    /// The independent line of work (a Mill Board card or project) it belongs to.
    pub workstream: Workstream,
    pub priority: Priority,
    /// Reserved in full from admission until its attempt ends. At least one slot.
    pub demand: Resources,
    /// Jobs of this pool that must verify first.
    pub needs: BTreeSet<JobId>,
    /// Exclusive resources held while it runs.
    pub locks: BTreeSet<Lock>,
}

impl Admission {
    /// One worker slot and nothing else: default priority, no prerequisites, no locks.
    pub fn slot(workstream: Workstream) -> Self {
        Self {
            workstream,
            priority: Priority::default(),
            demand: Resources {
                slots: 1,
                ..Resources::ZERO
            },
            needs: BTreeSet::new(),
            locks: BTreeSet::new(),
        }
    }
}
