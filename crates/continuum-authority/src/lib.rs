//! Promotion authorization for Converge Continuum, independent of technical
//! readiness. See `docs/authority-v1.md`.
//!
//! [`evaluate`] is the decision as a pure function. [`Authority`] keeps each
//! repository's policy, manual grants, approvals and revocations in the shared
//! journal, records every attempt (allowed or denied) as an immutable decision,
//! and re-checks a prepared [`Permit`] at the promotion boundary.
#![forbid(unsafe_code)]

mod authority;
mod codec;
mod evaluate;
mod model;

pub use authority::{Authority, Clock, Permit, SystemClock};
pub use evaluate::{GrantState, PolicyAt, evaluate};
pub use model::{
    Branch, Decision, DecisionId, DecisionRecord, Denial, Grant, GrantId, Level, MAX_BRANCH,
    Millis, Policy, Request, ScopeField, Stage, Target, Verdict,
};

use continuum_journal::JournalError;
use std::fmt;

/// Why a policy or grant command was refused. Nothing was recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// `install` on a repository that already has a policy.
    PolicyExists,
    NoPolicy,
    /// Only [`Policy::initial`] may be installed.
    NotInitial,
    /// A policy needs at least one admin.
    NoAdmin,
    /// Only a current admin may change the policy.
    NotAdmin,
    /// Level 3 (autonomous integration) cannot be put in force in this version.
    LevelThreeUnavailable,
    /// A broadening change needs a second, different current admin as cosigner,
    /// unless the repository has only ever had one admin.
    NeedsCosigner,
    /// A broadening change may not add its author or cosigner to approvers or admins.
    SelfElevation,
    /// The caller is not a current approver (or admin, where that suffices).
    NotApprover,
    /// The grant names an older policy version.
    StalePolicy,
    UnknownGrant,
    /// The grant was already issued; `issue` returns its id.
    AlreadyIssued,
    /// The grant has expired.
    Expired,
    /// A grant's actor may not approve it.
    SelfApproval,
    /// A decision event this state could not have produced at its time.
    InvalidDecision,
    /// The approver already approved with other evidence.
    AlreadyApproved,
    Revoked,
}

/// Authority failure. A denied promotion is not an error: it is a recorded [`Decision`].
#[derive(Debug)]
pub enum AuthorityError {
    /// A malformed argument. Nothing was recorded.
    Invalid(&'static str),
    Refused(Refusal),
    /// The policy is not at the expected version. Nothing was recorded.
    PolicyConflict {
        expected: u64,
        actual: u64,
    },
    /// The journal failed. After an append failure the outcome is unknown: reopen
    /// the journal and [`Authority::load`] before retrying.
    Journal(JournalError),
    /// The clock reads earlier than a decision already recorded for the
    /// repository. Nothing was recorded.
    ClockRegressed {
        last: Millis,
        now: Millis,
    },
}

impl fmt::Display for AuthorityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(why) => write!(f, "authority: invalid: {why}"),
            Self::Refused(why) => write!(f, "authority: refused: {why:?}"),
            Self::PolicyConflict { expected, actual } => write!(
                f,
                "authority: policy is at version {actual}, expected {expected}"
            ),
            Self::Journal(e) => write!(f, "authority: {e}"),
            Self::ClockRegressed { last, now } => write!(
                f,
                "authority: clock reads {} ms, before the last decision at {} ms",
                now.0, last.0
            ),
        }
    }
}

impl std::error::Error for AuthorityError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Journal(e) => Some(e),
            _ => None,
        }
    }
}
