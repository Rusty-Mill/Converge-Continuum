//! The transaction manifest: one immutable definition of what a transaction
//! version integrates, with a canonical encoding and content digests.

use continuum_kernel::{ChangeId, GitObjectId};
use continuum_ports::{EvidenceRef, RepositoryId};
use std::{collections::BTreeSet, fmt};

use crate::wire::{self, Malformed, Reader};

/// Manifest encoding schema; bound into every manifest digest.
pub const MANIFEST_SCHEMA: u16 = 1;
/// Most changes one transaction version carries (the Transaction port's bound).
pub const MAX_CHANGES: usize = continuum_ports::MAX_TRANSACTION_CHANGES;
/// Most entries in each of requires, checks, policies and evidence.
pub const MAX_ENTRIES: usize = 1024;
/// Longest label (branch, check or policy name), in bytes.
pub const MAX_LABEL: usize = 256;

const MEMBERSHIP_DOMAIN: &[u8] = b"converge.continuum/transaction-membership\0";
const MANIFEST_DOMAIN: &[u8] = b"converge.continuum/transaction-manifest\0";

/// Why a manifest cannot be built or decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManifestError {
    /// A label is empty, too long or has a control character.
    Label { what: &'static str, value: String },
    /// A branch is not a full ref name under `refs/`.
    Branch(String),
    /// No changes, or more than [`MAX_CHANGES`].
    ChangeCount(usize),
    /// A change is listed twice.
    DuplicateChange(ChangeId),
    /// A set has more than [`MAX_ENTRIES`] entries.
    TooMany { what: &'static str, count: usize },
    /// A required change is also a member: a transaction cannot depend on itself.
    RequiresMember(ChangeId),
    /// Evidence was produced for a different membership than this manifest's.
    StaleEvidence {
        evidence: EvidenceRef,
        bound: MembershipDigest,
        current: MembershipDigest,
    },
    /// The bytes are not a canonical schema-1 manifest.
    Malformed(&'static str),
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Label { what, value } => write!(f, "manifest: invalid {what} {value:?}"),
            Self::Branch(b) => write!(f, "manifest: branch {b:?} is not under refs/"),
            Self::ChangeCount(n) => write!(f, "manifest: {n} changes, need 1 to {MAX_CHANGES}"),
            Self::DuplicateChange(id) => write!(f, "manifest: change {id} listed twice"),
            Self::TooMany { what, count } => {
                write!(f, "manifest: {count} {what}, at most {MAX_ENTRIES}")
            }
            Self::RequiresMember(id) => write!(f, "manifest: {id} is both member and required"),
            Self::StaleEvidence {
                evidence,
                bound,
                current,
            } => write!(
                f,
                "manifest: {evidence} validates membership {bound}, not {current}"
            ),
            Self::Malformed(why) => write!(f, "manifest: malformed encoding: {why}"),
        }
    }
}

impl std::error::Error for ManifestError {}

impl From<Malformed> for ManifestError {
    fn from(m: Malformed) -> Self {
        Self::Malformed(m.0)
    }
}

fn check_label(what: &'static str, text: &str) -> Result<(), ManifestError> {
    let bad = text.is_empty() || text.len() > MAX_LABEL || text.chars().any(char::is_control);
    if bad {
        return Err(ManifestError::Label {
            what,
            value: text.into(),
        });
    }
    Ok(())
}

macro_rules! label {
    ($(#[$doc:meta])* $name:ident, $what:literal) => {
        $(#[$doc])*
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl $name {
            /// 1 to [`MAX_LABEL`] bytes, no control characters, compared exactly.
            pub fn new(text: impl Into<String>) -> Result<Self, ManifestError> {
                let text = text.into();
                check_label($what, &text)?;
                Ok(Self(text))
            }
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

label!(
    /// A validation requirement: a check the combined candidate must pass.
    CheckName,
    "check name"
);
label!(
    /// A reference to the integration policy, by name and version, that governs this transaction.
    PolicyRef,
    "policy ref"
);

/// The target branch, as a full Git ref name such as `refs/heads/main`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Branch(String);

impl Branch {
    pub fn new(text: impl Into<String>) -> Result<Self, ManifestError> {
        let text = text.into();
        check_label("branch", &text)?;
        if !text.starts_with("refs/") || text.len() == "refs/".len() {
            return Err(ManifestError::Branch(text));
        }
        Ok(Self(text))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Where the transaction integrates: one repository, one branch, a pinned base.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub repository: RepositoryId,
    pub branch: Branch,
    /// The authoritative revision this version was defined against.
    pub base: GitObjectId,
}

/// The part of a manifest that evidence validates: the target, the ordered
/// member changes and the changes they require from outside the transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Membership {
    target: Target,
    changes: Vec<ChangeId>,
    requires: BTreeSet<ChangeId>,
}

impl Membership {
    /// `changes` in integration order, each once; `requires` disjoint from them.
    pub fn new(
        target: Target,
        changes: Vec<ChangeId>,
        requires: impl IntoIterator<Item = ChangeId>,
    ) -> Result<Self, ManifestError> {
        if changes.is_empty() || changes.len() > MAX_CHANGES {
            return Err(ManifestError::ChangeCount(changes.len()));
        }
        let mut seen = BTreeSet::new();
        for id in &changes {
            if !seen.insert(id) {
                return Err(ManifestError::DuplicateChange(id.clone()));
            }
        }
        let requires: BTreeSet<ChangeId> = requires.into_iter().collect();
        bounded("requires", requires.len())?;
        if let Some(id) = requires.iter().find(|id| seen.contains(id)) {
            return Err(ManifestError::RequiresMember(id.clone()));
        }
        Ok(Self {
            target,
            changes,
            requires,
        })
    }

    pub fn target(&self) -> &Target {
        &self.target
    }
    /// Member changes in integration order.
    pub fn changes(&self) -> &[ChangeId] {
        &self.changes
    }
    /// Published changes this transaction depends on but does not carry.
    pub fn requires(&self) -> &BTreeSet<ChangeId> {
        &self.requires
    }
    /// Every change this membership references: members, then requirements.
    pub fn references(&self) -> impl Iterator<Item = &ChangeId> {
        self.changes.iter().chain(&self.requires)
    }

    /// Content identity of this membership.
    pub fn digest(&self) -> MembershipDigest {
        let mut out = Vec::new();
        wire::put_u16(&mut out, MANIFEST_SCHEMA);
        self.encode(&mut out);
        MembershipDigest(wire::sha256(MEMBERSHIP_DOMAIN, &out))
    }

    fn encode(&self, out: &mut Vec<u8>) {
        wire::put_text(out, self.target.repository.as_str());
        wire::put_text(out, self.target.branch.as_str());
        wire::put_object(out, &self.target.base);
        wire::put_u32(out, self.changes.len());
        self.changes.iter().for_each(|id| wire::put_change(out, id));
        wire::put_u32(out, self.requires.len());
        self.requires
            .iter()
            .for_each(|id| wire::put_change(out, id));
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self, ManifestError> {
        let repository =
            RepositoryId::new(r.text()?).map_err(|_| ManifestError::Malformed("repository"))?;
        let branch = Branch::new(r.text()?)?;
        let base = r.object()?;
        let changes = (0..r.count(MAX_CHANGES)?)
            .map(|_| r.change())
            .collect::<Result<Vec<_>, _>>()?;
        let requires = sorted(r, MAX_ENTRIES, |r| Ok(r.change()?))?;
        let target = Target {
            repository,
            branch,
            base,
        };
        Self::new(target, changes, requires)
    }
}

fn bounded(what: &'static str, count: usize) -> Result<(), ManifestError> {
    if count > MAX_ENTRIES {
        return Err(ManifestError::TooMany { what, count });
    }
    Ok(())
}

/// Decode a set written in ascending order; anything else is not canonical.
fn sorted<T: Ord>(
    r: &mut Reader<'_>,
    max: usize,
    mut item: impl FnMut(&mut Reader<'_>) -> Result<T, ManifestError>,
) -> Result<BTreeSet<T>, ManifestError> {
    let mut set = BTreeSet::new();
    for _ in 0..r.count(max)? {
        let next = item(r)?;
        if set.last().is_some_and(|last| *last >= next) {
            return Err(ManifestError::Malformed("set not in ascending order"));
        }
        set.insert(next);
    }
    Ok(set)
}

/// SHA-256 identity of a [`Membership`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MembershipDigest(pub [u8; 32]);

impl fmt::Display for MembershipDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cc-membership:sha256:{}", wire::hex(&self.0))
    }
}

/// SHA-256 identity of a whole [`Manifest`]'s canonical bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ManifestDigest(pub [u8; 32]);

impl fmt::Display for ManifestDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "cc-manifest:v{MANIFEST_SCHEMA}:sha256:{}",
            wire::hex(&self.0)
        )
    }
}

/// An evidence object and the exact membership it validated.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Evidence {
    pub evidence: EvidenceRef,
    pub membership: MembershipDigest,
}

/// One immutable transaction definition.
///
/// Evidence is held only for this manifest's own membership: [`Manifest::with_evidence`]
/// refuses evidence bound to another, and [`Manifest::with_membership`] drops it
/// when membership changes. Checks and policies are decisions; changing them keeps evidence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    membership: Membership,
    checks: BTreeSet<CheckName>,
    policies: BTreeSet<PolicyRef>,
    evidence: BTreeSet<EvidenceRef>,
}

impl Manifest {
    /// A manifest with no evidence yet.
    pub fn new(
        membership: Membership,
        checks: impl IntoIterator<Item = CheckName>,
        policies: impl IntoIterator<Item = PolicyRef>,
    ) -> Result<Self, ManifestError> {
        let checks: BTreeSet<_> = checks.into_iter().collect();
        let policies: BTreeSet<_> = policies.into_iter().collect();
        bounded("checks", checks.len())?;
        bounded("policies", policies.len())?;
        Ok(Self {
            membership,
            checks,
            policies,
            evidence: BTreeSet::new(),
        })
    }

    pub fn membership(&self) -> &Membership {
        &self.membership
    }
    pub fn target(&self) -> &Target {
        self.membership.target()
    }
    /// Validation requirements of the combined candidate.
    pub fn checks(&self) -> &BTreeSet<CheckName> {
        &self.checks
    }
    pub fn policies(&self) -> &BTreeSet<PolicyRef> {
        &self.policies
    }
    /// Evidence, each bound to this manifest's membership.
    pub fn evidence(&self) -> impl Iterator<Item = Evidence> + '_ {
        let membership = self.membership.digest();
        self.evidence.iter().map(move |&evidence| Evidence {
            evidence,
            membership,
        })
    }

    /// Add evidence; refused unless it validated exactly this membership.
    pub fn with_evidence(mut self, item: Evidence) -> Result<Self, ManifestError> {
        let current = self.membership.digest();
        if item.membership != current {
            return Err(ManifestError::StaleEvidence {
                evidence: item.evidence,
                bound: item.membership,
                current,
            });
        }
        if !self.evidence.contains(&item.evidence) {
            bounded("evidence", self.evidence.len() + 1)?;
        }
        self.evidence.insert(item.evidence);
        Ok(self)
    }

    /// The same decisions over `membership`. Evidence survives only if the
    /// membership is unchanged; otherwise it no longer speaks for this definition.
    pub fn with_membership(mut self, membership: Membership) -> Self {
        if membership != self.membership {
            self.evidence.clear();
        }
        self.membership = membership;
        self
    }

    /// The same membership and evidence with other validation requirements.
    pub fn with_checks(
        self,
        checks: impl IntoIterator<Item = CheckName>,
    ) -> Result<Self, ManifestError> {
        let checks: BTreeSet<_> = checks.into_iter().collect();
        bounded("checks", checks.len())?;
        Ok(Self { checks, ..self })
    }

    /// The same membership and evidence under other policies.
    pub fn with_policies(
        self,
        policies: impl IntoIterator<Item = PolicyRef>,
    ) -> Result<Self, ManifestError> {
        let policies: BTreeSet<_> = policies.into_iter().collect();
        bounded("policies", policies.len())?;
        Ok(Self { policies, ..self })
    }

    /// The canonical schema-1 encoding: one manifest, one byte string.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        wire::put_u16(&mut out, MANIFEST_SCHEMA);
        self.membership.encode(&mut out);
        wire::put_u32(&mut out, self.checks.len());
        self.checks
            .iter()
            .for_each(|c| wire::put_text(&mut out, c.as_str()));
        wire::put_u32(&mut out, self.policies.len());
        self.policies
            .iter()
            .for_each(|p| wire::put_text(&mut out, p.as_str()));
        wire::put_u32(&mut out, self.evidence.len());
        self.evidence
            .iter()
            .for_each(|e| out.extend_from_slice(&e.0));
        out
    }

    /// Decode canonical bytes; anything [`Manifest::to_bytes`] would not write is refused.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ManifestError> {
        let mut r = Reader::new(bytes);
        if r.u16()? != MANIFEST_SCHEMA {
            return Err(ManifestError::Malformed("unsupported manifest schema"));
        }
        let membership = Membership::decode(&mut r)?;
        let checks = sorted(&mut r, MAX_ENTRIES, |r| CheckName::new(r.text()?))?;
        let policies = sorted(&mut r, MAX_ENTRIES, |r| PolicyRef::new(r.text()?))?;
        let evidence = sorted(&mut r, MAX_ENTRIES, |r| Ok(EvidenceRef(r.array()?)))?;
        r.finish()?;
        Ok(Self {
            membership,
            checks,
            policies,
            evidence,
        })
    }

    /// Content identity of the canonical bytes.
    pub fn digest(&self) -> ManifestDigest {
        ManifestDigest(wire::sha256(MANIFEST_DOMAIN, &self.to_bytes()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use continuum_kernel::{HASH_SHA256, SCHEMA_VERSION};

    fn change(seed: u8) -> ChangeId {
        ChangeId::from_parts(SCHEMA_VERSION, HASH_SHA256, [seed; 32]).expect("change id")
    }

    fn target() -> Target {
        Target {
            repository: RepositoryId::new("repo:tx").expect("repository"),
            branch: Branch::new("refs/heads/main").expect("branch"),
            base: GitObjectId::Sha1([0x11; 20]),
        }
    }

    fn membership(changes: &[u8], requires: &[u8]) -> Membership {
        Membership::new(
            target(),
            changes.iter().copied().map(change).collect(),
            requires.iter().copied().map(change),
        )
        .expect("membership")
    }

    fn manifest(checks: &[&str], policies: &[&str]) -> Manifest {
        Manifest::new(
            membership(&[3, 1], &[7, 5]),
            checks.iter().map(|c| CheckName::new(*c).expect("check")),
            policies.iter().map(|p| PolicyRef::new(*p).expect("policy")),
        )
        .expect("manifest")
    }

    fn evidence(m: &Manifest, seed: u8) -> Evidence {
        Evidence {
            evidence: EvidenceRef([seed; 32]),
            membership: m.membership().digest(),
        }
    }

    #[test]
    fn encoding_is_deterministic_and_round_trips() {
        let a = manifest(&["test", "clippy"], &["policy:default@3"]);
        let b = manifest(&["clippy", "test"], &["policy:default@3"]);
        assert_eq!(a.to_bytes(), b.to_bytes(), "sets encode in one order");
        assert_eq!(a.digest(), b.digest());
        let a = a.with_evidence(evidence(&b, 9)).expect("evidence");
        let decoded = Manifest::from_bytes(&a.to_bytes()).expect("decode");
        assert_eq!(decoded, a);
        assert_eq!(decoded.to_bytes(), a.to_bytes());
    }

    #[test]
    fn member_order_is_part_of_the_identity() {
        let forward = Manifest::new(membership(&[1, 3], &[]), [], []).expect("manifest");
        let reverse = Manifest::new(membership(&[3, 1], &[]), [], []).expect("manifest");
        assert_ne!(forward.digest(), reverse.digest());
        assert_ne!(forward.membership().digest(), reverse.membership().digest());
    }

    #[test]
    fn encoding_is_pinned() {
        // A change here changes every stored manifest digest: bump MANIFEST_SCHEMA.
        let m = manifest(&["test"], &["policy:default@3"]);
        assert_eq!(
            m.digest().to_string(),
            "cc-manifest:v1:sha256:85367502504e1ca226d866f383af77aad85a68950b063841ad38b95033992834"
        );
    }

    #[test]
    fn encoding_is_pinned_with_every_field() {
        let membership = Membership::new(
            Target {
                base: GitObjectId::Sha256([0x33; 32]),
                ..target()
            },
            vec![change(2), change(1)],
            [change(9), change(8)],
        )
        .expect("membership");
        let m = Manifest::new(
            membership,
            [CheckName::new("test").expect("check")],
            [PolicyRef::new("policy:default@3").expect("policy")],
        )
        .expect("manifest");
        let proof = evidence(&m, 4);
        let m = m.with_evidence(proof).expect("evidence");
        assert_eq!(
            m.digest().to_string(),
            "cc-manifest:v1:sha256:e3b5e1c2b63da01cf9a8f35ddac31071978059989b118f2ef59db70559fe53aa"
        );
    }

    #[test]
    fn decoding_refuses_non_canonical_bytes() {
        let m = manifest(&["a", "b"], &[]);
        let bytes = m.to_bytes();
        for cut in 0..bytes.len() {
            assert!(Manifest::from_bytes(&bytes[..cut]).is_err(), "cut at {cut}");
        }
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert_eq!(
            Manifest::from_bytes(&trailing),
            Err(ManifestError::Malformed("trailing bytes"))
        );
        let mut schema = bytes.clone();
        schema[1] = 2;
        assert!(Manifest::from_bytes(&schema).is_err());
        // Swap the two check names: same content, not ascending.
        let (a, b) = (b"\x00\x01a", b"\x00\x01b");
        let at = bytes
            .windows(6)
            .position(|w| w[..3] == *a && w[3..] == *b)
            .expect("checks");
        let mut unsorted = bytes.clone();
        unsorted[at..at + 3].copy_from_slice(b);
        unsorted[at + 3..at + 6].copy_from_slice(a);
        assert_eq!(
            Manifest::from_bytes(&unsorted),
            Err(ManifestError::Malformed("set not in ascending order"))
        );
    }

    #[test]
    fn membership_rejects_empty_duplicate_and_self_requirement() {
        let t = target;
        assert_eq!(
            Membership::new(t(), vec![], []),
            Err(ManifestError::ChangeCount(0))
        );
        assert_eq!(
            Membership::new(t(), vec![change(1), change(1)], []),
            Err(ManifestError::DuplicateChange(change(1)))
        );
        assert_eq!(
            Membership::new(t(), vec![change(1)], [change(1)]),
            Err(ManifestError::RequiresMember(change(1)))
        );
        assert!(Branch::new("main").is_err());
        assert!(Branch::new("refs/").is_err());
        assert!(CheckName::new("").is_err());
        assert!(PolicyRef::new("a\nb").is_err());
    }

    #[test]
    fn membership_change_invalidates_evidence() {
        let m = manifest(&["test"], &[]);
        let proof = evidence(&m, 1);
        let m = m.with_evidence(proof).expect("evidence");
        assert_eq!(m.evidence().collect::<Vec<_>>(), vec![proof]);

        let same = m.clone().with_membership(m.membership().clone());
        assert_eq!(
            same.evidence().count(),
            1,
            "unchanged membership keeps evidence"
        );
        let decided = m
            .clone()
            .with_checks([CheckName::new("bench").expect("check")])
            .expect("checks");
        assert_eq!(decided.evidence().count(), 1, "a decision keeps evidence");
        assert_ne!(decided.digest(), m.digest(), "but is a new definition");

        let grown = m.clone().with_membership(membership(&[3, 1, 4], &[7, 5]));
        assert_eq!(
            grown.evidence().count(),
            0,
            "membership change drops evidence"
        );
        let rebased = m.clone().with_membership(
            Membership::new(
                Target {
                    base: GitObjectId::Sha1([0x12; 20]),
                    ..target()
                },
                vec![change(3), change(1)],
                [change(7), change(5)],
            )
            .expect("membership"),
        );
        assert_eq!(rebased.evidence().count(), 0, "a new base drops evidence");

        assert_eq!(
            grown.clone().with_evidence(proof),
            Err(ManifestError::StaleEvidence {
                evidence: proof.evidence,
                bound: proof.membership,
                current: grown.membership().digest(),
            })
        );
    }
}
