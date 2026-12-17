//! Intent, operations and their phases.

use continuum_authority::{DecisionId, GrantId, Request, Target};
use continuum_kernel::GitObjectId;
use continuum_ports::{EvidenceRef, Principal};
use std::{fmt, num::NonZeroU32};

/// Stable identity of one integration operation: SHA-256 of its intent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OperationId(pub [u8; 32]);

impl OperationId {
    pub fn hex(&self) -> String {
        self.0.iter().map(|b| format!("{b:02x}")).collect()
    }
}

impl fmt::Display for OperationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "promotion:{}", self.hex())
    }
}

/// What one operation will do, fixed before any remote update and never changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Intent {
    /// Repository, branch (the remote ref `refs/heads/<branch>`), expected base,
    /// desired candidate and the exact group (transaction versions).
    pub target: Target,
    /// The validation key the gate accepted, as the evidence reference.
    pub validation: EvidenceRef,
    /// The grant the authorization used.
    pub grant: GrantId,
    /// The allowed `Prepare` decision.
    pub authorization: DecisionId,
    /// The principal that will promote: the grant's actor.
    pub actor: Principal,
}

impl Intent {
    /// The authorization request this intent was prepared under. Re-authorize
    /// it after a restart to obtain a new permit for the same operation.
    pub fn request(&self) -> Request {
        Request {
            target: self.target.clone(),
            evidence: vec![self.validation],
            grant: Some(self.grant),
        }
    }
}

/// Where an operation stands. `Confirmed`, `Diverged`, `Failed` and `Canceled`
/// are final.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Intent recorded; no update was attempted.
    Prepared,
    /// An update was sent (or about to be); its outcome is not recorded. Seen
    /// only after a crash: reconcile before anything else.
    Attempted {
        attempt: u32,
    },
    /// The update may or may not have happened. Never retried without a read.
    OutcomeUnknown {
        attempt: u32,
        reason: String,
    },
    /// The remote still holds the expected base after `attempts` attempts.
    RetryEligible {
        attempts: u32,
    },
    /// The remote ref holds the candidate.
    Confirmed,
    /// The remote ref holds neither base nor candidate (`None`: ref absent).
    /// Halt and replan.
    Diverged {
        observed: Option<GitObjectId>,
    },
    /// Nothing was sent, for the stated reason.
    Failed {
        reason: String,
    },
    Canceled,
}

impl Phase {
    pub fn is_final(&self) -> bool {
        matches!(
            self,
            Self::Confirmed | Self::Diverged { .. } | Self::Failed { .. } | Self::Canceled
        )
    }
}

/// One operation: its intent, phase and attempt count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Operation {
    pub id: OperationId,
    pub intent: Intent,
    pub phase: Phase,
    pub attempts: u32,
}

/// How many conditional updates one operation may send.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryPolicy {
    pub max_attempts: NonZeroU32,
}

/// The remote ref as read, classified against an intent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Observed {
    Candidate,
    Base,
    Other(Option<GitObjectId>),
}

impl Observed {
    pub fn of(intent: &Intent, value: Option<GitObjectId>) -> Self {
        match value {
            Some(v) if v == intent.target.candidate => Self::Candidate,
            Some(v) if v == intent.target.expected_base => Self::Base,
            other => Self::Other(other),
        }
    }
}
