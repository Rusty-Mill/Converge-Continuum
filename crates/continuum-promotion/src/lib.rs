//! Durable integration intent and conditional Git ref promotion for Converge
//! Continuum. See `docs/promotion-v1.md`.
//!
//! [`Promotions::prepare`] gates readiness, authorizes, and commits an
//! immutable [`Intent`] to the journal before anything touches the remote.
//! [`Promotions::promote`] re-checks authority, records the attempt, and asks a
//! [`Remote`] for a compare-and-swap ref update; the result is read back and
//! recorded as confirmed, base unchanged (retry eligible), diverged, failed or
//! outcome unknown. [`Promotions::reconcile`] resolves an unknown outcome
//! against the authoritative remote, and [`Promotions::recover`] settles every
//! unfinished operation after a restart without sending anything. [`Timelines`]
//! is the read-only view for reporting. Git and the journal are never committed
//! together: the protocol records intent, attempts and observations instead.
#![forbid(unsafe_code)]

mod codec;
mod git;
mod model;
mod promotions;
mod recovery;
mod remote;
mod timeline;

pub use git::GitRemote;
pub use model::{Intent, Observed, Operation, OperationId, Phase, RetryPolicy};
pub use promotions::{Preparation, Promotions};
pub use recovery::{Blocker, Disposition, Recovered};
pub use remote::{Cas, Remote, RemoteError};
pub use timeline::{RecordedAt, Step, Timeline, Timelines};

use continuum_authority::{AuthorityError, Decision};
use continuum_journal::JournalError;
use std::fmt;

/// Why a promotion command did nothing. Unless stated, nothing was recorded.
#[derive(Debug)]
pub enum PromotionError {
    /// A malformed argument.
    Invalid(&'static str),
    /// The validation gate refused the evidence.
    NotReady(continuum_validation::Refusal),
    /// The candidate commit, validation inputs or group disagree with the target.
    Mismatch(&'static str),
    /// The validation inputs bind no integration group, so the evidence cannot
    /// show which transaction versions it validated.
    Ungrouped,
    /// The candidate commit could not be read from the local repository.
    Git(continuum_git::Error),
    /// Authorization was denied; the denial is audited by the authority.
    Denied(Box<Decision>),
    Authority(AuthorityError),
    /// The journal failed. After an append failure the outcome is unknown:
    /// reopen the journal and [`Promotions::load`] before retrying.
    Journal(JournalError),
    UnknownOperation,
    /// The operation's phase does not allow this command.
    WrongPhase {
        phase: Phase,
        command: &'static str,
    },
    /// The permit does not authorize exactly this intent's request.
    PermitMismatch,
    /// The remote adapter serves another repository.
    WrongRemote,
    /// The retry policy allows no further attempt.
    RetryLimit {
        attempts: u32,
    },
    /// The remote ref could not be read; nothing was recorded.
    Remote(RemoteError),
}

impl fmt::Display for PromotionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(why) => write!(f, "promotion: invalid {why}"),
            Self::NotReady(why) => write!(f, "promotion: not ready: {why:?}"),
            Self::Mismatch(what) => write!(f, "promotion: mismatch: {what}"),
            Self::Ungrouped => f.write_str("promotion: validation inputs bind no group"),
            Self::Git(e) => write!(f, "promotion: {e}"),
            Self::Denied(d) => write!(f, "promotion: denied by {}", d.id),
            Self::Authority(e) => write!(f, "promotion: {e}"),
            Self::Journal(e) => write!(f, "promotion: {e}"),
            Self::UnknownOperation => f.write_str("promotion: unknown operation"),
            Self::WrongPhase { phase, command } => {
                write!(f, "promotion: {command} not allowed in phase {phase:?}")
            }
            Self::PermitMismatch => f.write_str("promotion: permit is for another request"),
            Self::WrongRemote => f.write_str("promotion: remote serves another repository"),
            Self::RetryLimit { attempts } => {
                write!(
                    f,
                    "promotion: retry limit reached after {attempts} attempts"
                )
            }
            Self::Remote(e) => write!(f, "promotion: {e}"),
        }
    }
}

impl std::error::Error for PromotionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Git(e) => Some(e),
            Self::Authority(e) => Some(e),
            Self::Journal(e) => Some(e),
            Self::Remote(e) => Some(e),
            _ => None,
        }
    }
}

impl From<AuthorityError> for PromotionError {
    fn from(e: AuthorityError) -> Self {
        Self::Authority(e)
    }
}

impl From<JournalError> for PromotionError {
    fn from(e: JournalError) -> Self {
        Self::Journal(e)
    }
}
