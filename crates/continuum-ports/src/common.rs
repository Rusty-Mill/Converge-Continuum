//! Shared contract vocabulary: identities, authorization, idempotency, versions,
//! provenance and the one error type every port returns.

use continuum_kernel::{ChangeId, GitObjectId};
use std::{collections::BTreeSet, fmt, num::NonZeroU64};

use crate::{JobId, Stream, TransactionId};

/// Longest accepted name, in bytes.
pub(crate) const MAX_NAME_BYTES: usize = 256;

/// A validated opaque name: 1 to `max` bytes, no control characters, compared
/// exactly with no case or Unicode normalization.
macro_rules! name {
    ($(#[$doc:meta])* $name:ident, $max:expr) => {
        $(#[$doc])*
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl $name {
            /// Validate `text` as this name.
            pub fn new(text: impl Into<String>) -> Result<Self, $crate::PortError> {
                let text = text.into();
                $crate::common::check_name(stringify!($name), &text, $max)?;
                Ok(Self(text))
            }
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

pub(crate) fn check_name(kind: &str, text: &str, max: usize) -> Result<(), PortError> {
    if text.is_empty() || text.len() > max {
        return Err(PortError::Invalid(format!(
            "{kind}: length must be 1 to {max} bytes"
        )));
    }
    if text.chars().any(char::is_control) {
        return Err(PortError::Invalid(format!("{kind}: control character")));
    }
    Ok(())
}

name!(
    /// Opaque, stable repository key, as in `continuum_kernel::GitBase::repository`.
    RepositoryId,
    MAX_NAME_BYTES
);
name!(
    /// The authenticated caller. Which provider authenticated it is not part of the contract.
    Principal,
    MAX_NAME_BYTES
);

/// Contract version. Same major and an equal or newer minor is compatible.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContractVersion {
    pub major: u16,
    pub minor: u16,
}

/// The contract this crate defines.
pub const CONTRACT: ContractVersion = ContractVersion { major: 1, minor: 0 };

impl ContractVersion {
    /// Whether a port speaking `self` serves a client that needs `required`.
    pub fn satisfies(self, required: ContractVersion) -> bool {
        self.major == required.major && self.minor >= required.minor
    }
    /// [`PortError::Unsupported`] unless `self` satisfies `required`.
    pub fn require(self, required: ContractVersion) -> Result<(), PortError> {
        if self.satisfies(required) {
            return Ok(());
        }
        Err(PortError::Unsupported(self))
    }
}

impl fmt::Display for ContractVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

/// One operation family a grant allows. Assessing readiness and promoting are
/// separate permissions: technical readiness never implies integration authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Permission {
    ReadChanges,
    PublishChanges,
    DefineTransactions,
    ReadIntelligence,
    SubmitJobs,
    ReadJobs,
    AssessIntegration,
    Promote,
    ReadEvents,
    AppendEvents,
}

/// Who is calling and what they may do, per repository.
///
/// Built by the adapter that authenticated the caller; ports trust it and
/// authorize every call against it. No grant is implied: an empty context may do nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthContext {
    principal: Principal,
    grants: BTreeSet<(Permission, RepositoryId)>,
}

impl AuthContext {
    pub fn new(
        principal: Principal,
        grants: impl IntoIterator<Item = (Permission, RepositoryId)>,
    ) -> Self {
        Self {
            principal,
            grants: grants.into_iter().collect(),
        }
    }
    pub fn principal(&self) -> &Principal {
        &self.principal
    }
    pub fn allows(&self, permission: Permission, repository: &RepositoryId) -> bool {
        self.grants.contains(&(permission, repository.clone()))
    }
    /// [`PortError::Forbidden`] unless the grant is held.
    pub fn require(
        &self,
        permission: Permission,
        repository: &RepositoryId,
    ) -> Result<(), PortError> {
        if self.allows(permission, repository) {
            return Ok(());
        }
        Err(PortError::Forbidden {
            permission,
            repository: repository.clone(),
        })
    }
    /// Repositories where `permission` is granted, in order: the scope of a query.
    pub fn repositories(&self, permission: Permission) -> impl Iterator<Item = &RepositoryId> {
        self.grants
            .iter()
            .filter(move |(p, _)| *p == permission)
            .map(|(_, r)| r)
    }
}

/// Longest accepted idempotency key, in bytes.
pub const MAX_KEY_BYTES: usize = 128;

/// Caller-chosen name of one mutating command across retries.
///
/// 1 to 128 bytes of visible ASCII (`!` to `~`), compared exactly. Keys are scoped
/// per principal and per operation: two principals never share a key.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IdempotencyKey(String);

impl IdempotencyKey {
    pub fn new(key: impl Into<String>) -> Result<Self, PortError> {
        let key = key.into();
        let visible = key.bytes().all(|b| b.is_ascii_graphic());
        if key.is_empty() || key.len() > MAX_KEY_BYTES || !visible {
            return Err(PortError::Invalid(format!(
                "IdempotencyKey: 1 to {MAX_KEY_BYTES} bytes of visible ASCII"
            )));
        }
        Ok(Self(key))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for IdempotencyKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Version of a versioned object or position in an event stream; the first is 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version(NonZeroU64);

impl Version {
    pub const FIRST: Self = Self(NonZeroU64::MIN);

    /// `None` for zero, which names no version.
    pub fn new(n: u64) -> Option<Self> {
        NonZeroU64::new(n).map(Self)
    }
    pub fn get(self) -> u64 {
        self.0.get()
    }
    /// The following version; `None` only at `u64::MAX`.
    pub fn next(self) -> Option<Self> {
        self.0.checked_add(1).map(Self)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "v{}", self.0)
    }
}

/// The version a write expects to replace. There is deliberately no "any":
/// every versioned write states what it saw, so a stale write fails instead of
/// silently overwriting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExpectedVersion {
    /// The object or stream must not exist yet.
    Absent,
    /// The current version must be exactly this one.
    Exactly(Version),
}

impl ExpectedVersion {
    /// [`PortError::VersionConflict`] unless `actual` is what was expected.
    pub fn check(self, actual: Option<Version>) -> Result<(), PortError> {
        let matches = match self {
            Self::Absent => actual.is_none(),
            Self::Exactly(v) => actual == Some(v),
        };
        if matches {
            return Ok(());
        }
        Err(PortError::VersionConflict {
            expected: self,
            actual,
        })
    }
    /// The version a successful write produces.
    pub fn successor(self) -> Result<Version, PortError> {
        match self {
            Self::Absent => Ok(Version::FIRST),
            Self::Exactly(v) => v
                .next()
                .ok_or_else(|| PortError::Invalid("version space exhausted".into())),
        }
    }
}

/// A value with the version it was read at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Versioned<T> {
    pub version: Version,
    pub value: T,
}

/// An exact Git revision of one repository.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SourceRevision {
    pub repository: RepositoryId,
    pub revision: GitObjectId,
}

/// SHA-256 identity of one immutable evidence object (a log, report or artifact).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EvidenceRef(pub [u8; 32]);

impl fmt::Display for EvidenceRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("sha256:")?;
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

/// A derived answer with what it speaks for: the revision it was computed at,
/// the evidence behind it and the contract it was produced under.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer<T> {
    pub value: T,
    pub revision: SourceRevision,
    pub evidence: Vec<EvidenceRef>,
    pub contract: ContractVersion,
}

/// Whether a failed command took effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Applied {
    /// Nothing changed; retrying, under any key, is safe.
    No,
    /// The outcome is unknown. Reconcile (read, or retry with the same key) before
    /// issuing a new command under a new key.
    Unknown,
}

/// What a lookup did not find.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Subject {
    Change(ChangeId),
    Transaction(RepositoryId, TransactionId),
    Job(JobId),
    Stream(Stream),
}

/// The one error every port returns. Each variant is a distinct, stable case a
/// caller can act on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PortError {
    /// The request is malformed; nothing was recorded and no key was bound.
    Invalid(String),
    /// The caller lacks `permission` on `repository`. Nothing was recorded.
    Forbidden {
        permission: Permission,
        repository: RepositoryId,
    },
    /// Not present, or not readable by this caller: the two are indistinguishable.
    NotFound(Subject),
    /// The key already names a different command of this principal.
    IdempotencyConflict(IdempotencyKey),
    /// The current version is not the expected one.
    VersionConflict {
        expected: ExpectedVersion,
        actual: Option<Version>,
    },
    /// The target revision moved since the caller looked at it.
    StaleRevision {
        expected: GitObjectId,
        actual: GitObjectId,
    },
    /// The candidate is not technically ready; the reasons say why.
    NotReady(Vec<String>),
    /// A replay cursor points before the oldest retained position: recover from a snapshot.
    CursorExpired { oldest: Version },
    /// The port speaks this contract version, which the caller cannot use.
    Unsupported(ContractVersion),
    /// The port could not complete the call.
    Unavailable { applied: Applied, detail: String },
}

impl fmt::Display for PortError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(why) => write!(f, "port: invalid request: {why}"),
            Self::Forbidden {
                permission,
                repository,
            } => write!(f, "port: {permission:?} not granted on {repository}"),
            Self::NotFound(subject) => write!(f, "port: not found: {subject:?}"),
            Self::IdempotencyConflict(key) => {
                write!(f, "port: key {key} already names another command")
            }
            Self::VersionConflict { expected, actual } => {
                write!(f, "port: expected {expected:?}, found {actual:?}")
            }
            Self::StaleRevision { expected, actual } => {
                write!(f, "port: target moved from {expected:?} to {actual:?}")
            }
            Self::NotReady(reasons) => write!(f, "port: not ready: {}", reasons.join("; ")),
            Self::CursorExpired { oldest } => {
                write!(f, "port: cursor expired, oldest retained is {oldest}")
            }
            Self::Unsupported(v) => write!(f, "port: unsupported contract {v}"),
            Self::Unavailable { applied, detail } => {
                write!(f, "port: unavailable ({applied:?} applied): {detail}")
            }
        }
    }
}

impl std::error::Error for PortError {}
