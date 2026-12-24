//! Policy, grants, requests and decisions: the vocabulary of the promotion boundary.

use continuum_kernel::GitObjectId;
use continuum_ports::{EvidenceRef, GroupDefinition, Principal, RepositoryId};
use std::{collections::BTreeSet, fmt, num::NonZeroU8};

use crate::AuthorityError;

/// Milliseconds since the Unix epoch, supplied by the caller: the domain reads no clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Millis(pub u64);

/// Longest accepted branch name, in bytes.
pub const MAX_BRANCH: usize = 255;

/// A target branch name (`main`, `release/1.0`), without `refs/heads/`. 1 to 255
/// bytes, following `git check-ref-format --branch` for plain names: visible ASCII
/// without `~^:?*[\`, no `..`, `@{`, `//`, empty or dot-leading components, no
/// component ending in `.lock`, no leading `-` and no trailing `/` or `.`, and
/// not `@` or `refs/...`. Compared exactly.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Branch(String);

impl Branch {
    pub fn new(name: impl Into<String>) -> Result<Self, AuthorityError> {
        let name = name.into();
        if !plain_branch(&name) {
            return Err(AuthorityError::Invalid("Branch: not a plain branch name"));
        }
        Ok(Self(name))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn plain_branch(name: &str) -> bool {
    let chars = name
        .bytes()
        .all(|b| b.is_ascii_graphic() && !b"~^:?*[\\".contains(&b));
    let components = name
        .split('/')
        .all(|c| !c.is_empty() && !c.starts_with('.') && !c.ends_with(".lock"));
    (1..=MAX_BRANCH).contains(&name.len())
        && chars
        && components
        && !name.contains("..")
        && !name.contains("@{")
        && !name.starts_with('-')
        && !name.ends_with('.')
        && name != "@"
        && !name.starts_with("refs/")
}

impl fmt::Display for Branch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The approved autonomy levels. Only levels 1 and 2 may be in force in this
/// version; a policy naming [`Level::Integration`] is refused (no autonomous
/// Level 3 activation).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    /// Level 1: read and analyze only. No promotion, even with a manual grant.
    Analysis = 1,
    /// Level 2: prepare candidates. Promotion only under an explicit manual grant.
    Preparation = 2,
    /// Level 3: delegated autonomous promotion. Not available.
    Integration = 3,
}

/// One repository's promotion policy. Versions are assigned by [`crate::Authority`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Policy {
    pub level: Level,
    /// Branches a promotion may target.
    pub branches: BTreeSet<Branch>,
    /// Principals whose approvals count. An actor never approves its own promotion.
    pub approvers: BTreeSet<Principal>,
    /// Distinct approvals a grant needs.
    pub min_approvals: NonZeroU8,
    /// Principals who may change this policy. A change that broadens authority needs
    /// two of them, or the one there has ever been, and never adds those who make it
    /// to `admins` or `approvers`.
    pub admins: BTreeSet<Principal>,
}

impl Policy {
    /// The initial default: Level 2, one approval, no approvers, so nothing can be
    /// promoted until an admin names approvers and branches.
    pub fn initial(admins: BTreeSet<Principal>) -> Self {
        Self {
            level: Level::Preparation,
            branches: BTreeSet::new(),
            approvers: BTreeSet::new(),
            min_approvals: NonZeroU8::MIN,
            admins,
        }
    }

    /// Whether `next` gives anyone more authority than `self` does.
    pub fn broadened_by(&self, next: &Policy) -> bool {
        next.level > self.level
            || next.min_approvals < self.min_approvals
            || !next.branches.is_subset(&self.branches)
            || !next.approvers.is_subset(&self.approvers)
            || !next.admins.is_subset(&self.admins)
    }
}

/// SHA-256 identity of a grant's encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GrantId(pub [u8; 32]);

/// SHA-256 identity of a decision record's encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DecisionId(pub [u8; 32]);

fn hex(f: &mut fmt::Formatter<'_>, prefix: &str, bytes: &[u8]) -> fmt::Result {
    f.write_str(prefix)?;
    bytes.iter().try_for_each(|b| write!(f, "{b:02x}"))
}

impl fmt::Display for GrantId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        hex(f, "grant:", &self.0)
    }
}

impl fmt::Display for DecisionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        hex(f, "decision:", &self.0)
    }
}

/// What one promotion would do: the exact target, base, candidate and group.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub repository: RepositoryId,
    pub branch: Branch,
    /// Revision the branch must still point at.
    pub expected_base: GitObjectId,
    /// Revision the branch would point at after promotion.
    pub candidate: GitObjectId,
    pub group: GroupDefinition,
}

/// An explicit, manual authorization for one exact promotion by one actor, issued
/// under one policy version and valid in `[not_before, expires)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grant {
    pub target: Target,
    /// The only principal this grant lets promote.
    pub actor: Principal,
    pub policy_version: u64,
    pub not_before: Millis,
    pub expires: Millis,
}

/// A promotion attempt to decide.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub target: Target,
    /// Validation evidence, recorded for audit. It never grants authority.
    pub evidence: Vec<EvidenceRef>,
    pub grant: Option<GrantId>,
}

/// Where the decision was taken: when preparing, or again at the promotion boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Prepare,
    Promote,
}

/// Which part of a request falls outside its grant or the policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScopeField {
    Repository,
    Branch,
    ExpectedBase,
    Candidate,
    Group,
    Actor,
}

/// Why a promotion is not authorized. Checked in this order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Denial {
    /// The caller's `AuthContext` lacks `Promote` on the repository.
    MissingPromoteGrant,
    /// The repository has no policy.
    NoPolicy,
    /// The policy's level does not allow promotion.
    LevelForbids(Level),
    /// The request names no grant.
    NoAuthorization,
    /// The named grant was never issued.
    UnknownAuthorization,
    Revoked,
    NotYetValid,
    Expired,
    /// The grant was issued under an older policy version.
    StalePolicy {
        granted: u64,
        current: u64,
    },
    /// The request or its grant is outside the grant or the policy.
    WrongScope(ScopeField),
    /// Too few distinct, current approvers other than the actor.
    InsufficientApprovals {
        have: usize,
        need: u8,
    },
}

/// The outcome of a decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Allowed,
    Denied(Denial),
}

/// The audited record of one attempt, allowed or denied. Its encoding's SHA-256 is
/// its [`DecisionId`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecisionRecord {
    pub stage: Stage,
    pub target: Target,
    pub actor: Principal,
    pub evidence: Vec<EvidenceRef>,
    pub grant: Option<GrantId>,
    /// Current policy version, if the repository has a policy.
    pub policy_version: Option<u64>,
    /// Approvals that counted toward the verdict: who approved, and their evidence.
    pub approvals: Vec<(Principal, EvidenceRef)>,
    pub at: Millis,
    pub verdict: Verdict,
}

/// A committed decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    pub id: DecisionId,
    pub record: DecisionRecord,
}

impl Decision {
    pub fn allowed(&self) -> bool {
        self.record.verdict == Verdict::Allowed
    }
}
