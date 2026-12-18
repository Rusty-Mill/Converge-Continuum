//! Runtime job model: specs, identities, leases and phases.
//!
//! These states are the coordinator's own. They are not transaction versions,
//! integration-group operations or Mill Board task columns, and none of them
//! implies authorization to promote.

use continuum_journal::ArtifactId;
use sha2::{Digest as _, Sha256};
use std::fmt;

/// Milliseconds since the Unix epoch, from the coordinator's [`crate::Clock`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Millis(pub u64);

/// Longest [`Name`], in bytes.
pub const MAX_NAME: usize = 128;
/// Most attempts a job may allow.
pub const MAX_ATTEMPTS: u8 = 16;
/// Longest lease, in milliseconds (one day).
pub const MAX_TTL: u64 = 24 * 60 * 60 * 1000;

/// A bounded label: 1 to [`MAX_NAME`] bytes of visible ASCII, compared exactly.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Name(String);

impl Name {
    pub fn new(value: impl Into<String>) -> Option<Self> {
        let value = value.into();
        let ok =
            (1..=MAX_NAME).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_graphic());
        ok.then_some(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What a job runs. Equal specs are one job: submitting again is a duplicate.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct JobSpec {
    /// The exact input, e.g. `group/<id>@<version>`. Opaque to the coordinator.
    pub subject: Name,
    /// The work to do on it, e.g. `validate:workspace-tests`.
    pub work: Name,
    /// Claims allowed before the job fails: 1 to [`MAX_ATTEMPTS`].
    pub max_attempts: u8,
}

impl JobSpec {
    /// Whether `max_attempts` is in range.
    pub fn valid(&self) -> bool {
        (1..=MAX_ATTEMPTS).contains(&self.max_attempts)
    }

    /// Content identity of this spec.
    pub fn id(&self) -> JobId {
        let mut hash = Sha256::new();
        hash.update(b"converge.continuum/coordinator-job\0");
        for part in [self.subject.as_str(), self.work.as_str()] {
            hash.update([part.len() as u8]);
            hash.update(part.as_bytes());
        }
        hash.update([self.max_attempts]);
        JobId(hash.finalize().into())
    }
}

/// SHA-256 identity of a [`JobSpec`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JobId(pub [u8; 32]);

impl JobId {
    pub fn to_hex(&self) -> String {
        self.0.iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn from_hex(text: &str) -> Option<Self> {
        if text.len() != 64 {
            return None;
        }
        let mut out = [0u8; 32];
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = u8::from_str_radix(text.get(2 * i..2 * i + 2)?, 16).ok()?;
        }
        Some(Self(out))
    }
}

impl fmt::Display for JobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

/// A worker's right to run one attempt of a job until `expires_at`.
///
/// `(job, attempt)` is the fencing token: once the attempt is superseded,
/// expired or cancelled, every report under it is refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lease {
    pub job: JobId,
    /// 1-based attempt number this lease fences.
    pub attempt: u8,
    pub worker: Name,
    pub expires_at: Millis,
}

/// Where a job stands. `Integrated`, `Failed` and `Cancelled` are terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Waiting for a claim.
    Queued,
    /// Leased to a worker that has not started.
    Claimed(Lease),
    /// Leased and running.
    Executing(Lease),
    /// The worker reported success with this stored evidence. Not an authorization.
    Verified {
        evidence: ArtifactId,
    },
    /// An authorized integration outside the coordinator applied the result.
    Integrated {
        evidence: ArtifactId,
        record: Name,
    },
    /// Every attempt failed or expired.
    Failed,
    Cancelled,
}

impl Phase {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Integrated { .. } | Self::Failed | Self::Cancelled
        )
    }

    /// The live lease, if any.
    pub fn lease(&self) -> Option<&Lease> {
        match self {
            Self::Claimed(l) | Self::Executing(l) => Some(l),
            _ => None,
        }
    }
}

/// Why an attempt ended without success.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttemptEnd {
    /// The worker reported failure.
    Failed { reason: Name },
    /// The lease ran out before a report.
    Expired,
}

/// One job's projected state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Job {
    pub id: JobId,
    pub spec: JobSpec,
    pub phase: Phase,
    /// Claims made so far.
    pub attempts: u8,
    /// How each finished unsuccessful attempt ended, in order.
    pub ended: Vec<AttemptEnd>,
    /// Journal sequence of the submission: queue order.
    pub submitted_seq: u64,
    /// Time of the latest accepted event; later events may not go back.
    pub last_at: Millis,
}
