//! Application attempts: one immutable record per attempt to apply a resolved
//! closure of published changes onto an expected integration base.
//!
//! A published change never changes; each attempt to apply it is its own record
//! with its own identity. An [`Attempt`] fixes every input and so its
//! [`ApplicationId`]; [`Attempt::finish`] consumes it into an immutable
//! [`Application`] with its [`Outcome`]. A stale base is rejected, not applied.
//! [`Application::retry`] starts a new attempt, a new identity, over the same
//! source changes. Promotion authorization and the promotion operation are not
//! part of an application (see `docs/application-v1.md`). The records are pure;
//! only [`Applications`] does I/O, keeping them in the shared journal.
#![forbid(unsafe_code)]

mod codec;
mod id;
mod store;

pub use id::ApplicationId;
pub use store::{Applications, EVENT_KIND, EVENT_SCHEMA, Recorded, StoreError};

use continuum_closure::{Closure, ClosureId};
use continuum_kernel::{ChangeId, GitObjectId, GitPath};
use continuum_ports::{EvidenceRef, Principal};
use std::fmt;

/// Application record schema; bound into every application identity.
pub const APPLICATION_SCHEMA: u16 = 1;
/// Longest accepted strategy name, tool version or failure reason, in bytes.
pub const MAX_TEXT_BYTES: usize = 256;

/// Why an attempt or retry was refused. None of them records anything.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// A text field is empty, too long or holds control characters.
    InvalidText(&'static str),
    /// A conflicted report lists no conflict.
    NoConflicts,
    /// The attempt applied; there is nothing to retry.
    AlreadyApplied,
    /// The retry policy allows no further attempt.
    AttemptsExhausted { max: u32 },
    /// A stale or conflicted attempt may only be retried on another base.
    SameBase,
    /// A retry must apply exactly the same source changes, in the same repository.
    MembersChanged,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidText(field) => write!(f, "application: invalid {field}"),
            Self::NoConflicts => f.write_str("application: conflicted report lists no conflict"),
            Self::AlreadyApplied => f.write_str("application: attempt already applied"),
            Self::AttemptsExhausted { max } => {
                write!(f, "application: retry policy allows {max} attempts")
            }
            Self::SameBase => f.write_str("application: retry needs another base"),
            Self::MembersChanged => f.write_str("application: retry changes the source changes"),
        }
    }
}

impl std::error::Error for Error {}

fn checked(field: &'static str, text: String) -> Result<String, Error> {
    let valid =
        !text.is_empty() && text.len() <= MAX_TEXT_BYTES && !text.chars().any(char::is_control);
    match valid {
        true => Ok(text),
        false => Err(Error::InvalidText(field)),
    }
}

/// How the closure is applied, and by which tool version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Strategy {
    name: String,
    tool: String,
}

impl Strategy {
    /// For example `exact-path` applied with `git version 2.43.0`.
    pub fn new(name: impl Into<String>, tool: impl Into<String>) -> Result<Self, Error> {
        Ok(Self {
            name: checked("strategy name", name.into())?,
            tool: checked("tool version", tool.into())?,
        })
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn tool(&self) -> &str {
        &self.tool
    }
}

/// The inputs of one attempt, all bound into its identity.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Inputs {
    repository: String,
    closure: ClosureId,
    members: Vec<ChangeId>,
    expected_base: GitObjectId,
    strategy: Strategy,
    actor: Principal,
    attempt: u32,
    retry_of: Option<ApplicationId>,
}

impl Inputs {
    fn new(closure: &Closure, strategy: Strategy, actor: Principal) -> Self {
        let target = closure.target();
        Self {
            repository: target.repository.clone(),
            closure: closure.id().clone(),
            members: closure.members().iter().map(|m| m.id().clone()).collect(),
            expected_base: target.revision.clone(),
            strategy,
            actor,
            attempt: 1,
            retry_of: None,
        }
    }
}

/// An attempt in progress: inputs fixed, outcome not yet known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attempt {
    id: ApplicationId,
    inputs: Inputs,
}

/// One path where a member did not apply.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Conflict {
    pub change: ChangeId,
    pub path: GitPath,
}

/// What applying produced, as the applier reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Report {
    /// Every member applied, yielding the candidate tree.
    Applied {
        tree: GitObjectId,
        evidence: Vec<EvidenceRef>,
    },
    /// Members did not apply; at least one conflict, sorted.
    Conflicted(Vec<Conflict>),
    /// The attempt could not run to a result, for example a tool failure.
    Failed(String),
}

/// The final outcome of an attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The base had moved from the expected one; nothing the applier reported counts.
    StaleBase {
        actual: GitObjectId,
    },
    Applied {
        tree: GitObjectId,
        evidence: Vec<EvidenceRef>,
    },
    Conflicted(Vec<Conflict>),
    Failed(String),
}

/// How many attempts one application lineage may make.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryPolicy {
    max_attempts: u32,
}

impl RetryPolicy {
    /// At least one attempt.
    pub fn new(max_attempts: u32) -> Option<Self> {
        (max_attempts >= 1).then_some(Self { max_attempts })
    }
    pub fn max_attempts(self) -> u32 {
        self.max_attempts
    }
}

impl Attempt {
    /// The first attempt to apply `closure` onto its target revision.
    pub fn begin(closure: &Closure, strategy: Strategy, actor: Principal) -> Self {
        Self::with(Inputs::new(closure, strategy, actor))
    }

    fn with(inputs: Inputs) -> Self {
        Self {
            id: ApplicationId::of(&inputs),
            inputs,
        }
    }

    pub fn id(&self) -> &ApplicationId {
        &self.id
    }
    /// The base the attempt expects: the closure's pinned target revision.
    pub fn expected_base(&self) -> &GitObjectId {
        &self.inputs.expected_base
    }

    /// Finalize with the authoritative base observed when applying and the
    /// applier's report. A base other than the expected one makes the outcome
    /// `StaleBase` whatever the report says.
    pub fn finish(self, observed_base: &GitObjectId, report: Report) -> Result<Application, Error> {
        if *observed_base != self.inputs.expected_base {
            let actual = observed_base.clone();
            return Ok(self.into_application(Outcome::StaleBase { actual }));
        }
        let outcome = match report {
            Report::Applied { tree, evidence } => Outcome::Applied { tree, evidence },
            Report::Conflicted(conflicts) if conflicts.is_empty() => {
                return Err(Error::NoConflicts);
            }
            Report::Conflicted(mut conflicts) => {
                conflicts.sort();
                conflicts.dedup();
                Outcome::Conflicted(conflicts)
            }
            Report::Failed(reason) => Outcome::Failed(checked("failure reason", reason)?),
        };
        Ok(self.into_application(outcome))
    }

    fn into_application(self, outcome: Outcome) -> Application {
        Application {
            id: self.id,
            inputs: self.inputs,
            outcome,
        }
    }
}

/// A finalized, immutable application record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Application {
    id: ApplicationId,
    inputs: Inputs,
    outcome: Outcome,
}

impl Application {
    pub fn id(&self) -> &ApplicationId {
        &self.id
    }
    pub fn outcome(&self) -> &Outcome {
        &self.outcome
    }
    pub fn repository(&self) -> &str {
        &self.inputs.repository
    }
    /// The exact resolved closure applied.
    pub fn closure(&self) -> &ClosureId {
        &self.inputs.closure
    }
    /// The source changes, in application order. Retries never change them.
    pub fn members(&self) -> &[ChangeId] {
        &self.inputs.members
    }
    pub fn expected_base(&self) -> &GitObjectId {
        &self.inputs.expected_base
    }
    pub fn strategy(&self) -> &Strategy {
        &self.inputs.strategy
    }
    pub fn actor(&self) -> &Principal {
        &self.inputs.actor
    }
    /// 1 for a first attempt.
    pub fn attempt(&self) -> u32 {
        self.inputs.attempt
    }
    /// The attempt this one retries: the causal link.
    pub fn retry_of(&self) -> Option<&ApplicationId> {
        self.inputs.retry_of.as_ref()
    }

    /// A new attempt over `closure`, the same source changes resolved again,
    /// usually onto a newer base. Refused after success, past the policy, with
    /// other members, or, after a stale base or conflict, onto the same base.
    pub fn retry(
        &self,
        policy: RetryPolicy,
        closure: &Closure,
        actor: Principal,
    ) -> Result<Attempt, Error> {
        let mut inputs = Inputs::new(closure, self.inputs.strategy.clone(), actor);
        self.allows_retry(&inputs)?;
        if self.inputs.attempt >= policy.max_attempts {
            return Err(Error::AttemptsExhausted {
                max: policy.max_attempts,
            });
        }
        inputs.attempt = self.inputs.attempt + 1;
        inputs.retry_of = Some(self.id.clone());
        Ok(Attempt::with(inputs))
    }

    /// Whether `inputs` may retry this attempt, whatever the policy.
    fn allows_retry(&self, inputs: &Inputs) -> Result<(), Error> {
        if matches!(self.outcome, Outcome::Applied { .. }) {
            return Err(Error::AlreadyApplied);
        }
        if inputs.repository != self.inputs.repository || inputs.members != self.inputs.members {
            return Err(Error::MembersChanged);
        }
        let needs_new_base = matches!(
            self.outcome,
            Outcome::StaleBase { .. } | Outcome::Conflicted(_)
        );
        if needs_new_base && inputs.expected_base == self.inputs.expected_base {
            return Err(Error::SameBase);
        }
        Ok(())
    }

    /// Whether this record is one [`Application::retry`] of `previous` could have led to.
    fn retries(&self, previous: &Application) -> bool {
        self.inputs.retry_of.as_ref() == Some(&previous.id)
            && previous.inputs.attempt.checked_add(1) == Some(self.inputs.attempt)
            && self.inputs.strategy == previous.inputs.strategy
            && previous.allows_retry(&self.inputs).is_ok()
    }
}
