//! The pure integration-group record: exact transaction-version pins, their
//! combination, the group identity and the check of a group against its closure.

use continuum_closure::{Closure, ClosureId};
use continuum_kernel::{ChangeId, GitObjectId, GitPath};
use continuum_ports::{GroupDefinition, MAX_GROUP_MEMBERS, RepositoryId, TransactionId, Version};
use continuum_transaction::{
    Branch, CheckName, Manifest, ManifestDigest, PolicyRef, TransactionVersion,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// Schema of the group identity encoding.
pub const GROUP_SCHEMA: u16 = 1;
const GROUP_DOMAIN: &[u8] = b"converge.continuum/integration-group\0";

/// How the member transactions combine.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Combination {
    /// Members integrate in the given order. The order is part of the identity,
    /// and transactions may touch the same paths in that order.
    Ordered = 1,
    /// Members are order-independent. The identity sorts them, and no path may
    /// be touched by changes of two different transactions.
    Compatible = 2,
}

/// One exact transaction version a group references.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Pin {
    pub transaction: TransactionId,
    pub version: Version,
    pub manifest: ManifestDigest,
}

/// Content identity of a group: SHA-256 of its canonical encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GroupId(pub [u8; 32]);

impl fmt::Display for GroupId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cc-group:v{GROUP_SCHEMA}:sha256:")?;
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

/// Why transaction versions do not form a group, or a group does not fit its closure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GroupError {
    /// A group holds 1 to [`MAX_GROUP_MEMBERS`] transactions.
    MemberCount(usize),
    /// The same transaction is pinned twice.
    DuplicateTransaction(TransactionId),
    /// A record's manifest does not hash to its recorded digest.
    DigestMismatch(TransactionId),
    /// A member targets another repository, branch or base than the first.
    MixedTarget(TransactionId),
    /// A change is carried by two members.
    DuplicateChange(ChangeId),
    /// A change the group needs (a member's `requires`, or a closure member) is
    /// carried by no member transaction.
    Uncarried(ChangeId),
    /// The closure is for another repository or base, or other roots.
    ClosureMismatch,
    /// The declared order puts `later` before `earlier`, which the dependency
    /// order or a shared path requires to come first.
    OrderViolation { earlier: ChangeId, later: ChangeId },
    /// A `Compatible` group's members both touch `path`.
    NotCompatible {
        path: GitPath,
        first: TransactionId,
        second: TransactionId,
    },
}

impl fmt::Display for GroupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MemberCount(n) => {
                write!(f, "group needs 1 to {MAX_GROUP_MEMBERS} members, got {n}")
            }
            Self::DuplicateTransaction(t) => write!(f, "transaction {t} pinned twice"),
            Self::DigestMismatch(t) => {
                write!(f, "transaction {t}: manifest does not match its digest")
            }
            Self::MixedTarget(t) => write!(
                f,
                "transaction {t} targets another repository, branch or base"
            ),
            Self::DuplicateChange(c) => write!(f, "change {c} carried by two members"),
            Self::Uncarried(c) => write!(f, "change {c} is needed but carried by no member"),
            Self::ClosureMismatch => {
                write!(f, "closure does not match the group's target and changes")
            }
            Self::OrderViolation { earlier, later } => {
                write!(f, "declared order puts {later} before {earlier}")
            }
            Self::NotCompatible {
                path,
                first,
                second,
            } => write!(
                f,
                "compatible members {first} and {second} both touch {}",
                String::from_utf8_lossy(path.as_bytes())
            ),
        }
    }
}

impl std::error::Error for GroupError {}

/// An immutable integration group over exact transaction versions.
///
/// Built only by [`Group::assemble`] from recorded versions, so every pin names a
/// real manifest. Any change of membership, version or (for `Ordered`) order is
/// another group with another [`GroupId`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
    id: GroupId,
    combination: Combination,
    repository: RepositoryId,
    branch: Branch,
    base: GitObjectId,
    pins: Vec<Pin>,
    /// Carried changes in declared order, each with the index of its pin.
    sequence: Vec<(ChangeId, usize)>,
    checks: BTreeSet<CheckName>,
    policies: BTreeSet<PolicyRef>,
    /// The pinned manifests, in pin order: what the group is rebuilt from.
    manifests: Vec<Manifest>,
}

/// One member as a group sees it: a pin and the manifest it names.
pub(crate) struct Member<'a> {
    pub transaction: &'a TransactionId,
    pub version: Version,
    pub manifest: &'a Manifest,
}

impl Group {
    /// Assemble a group from recorded transaction versions, in the given order.
    ///
    /// All members must share one repository, branch and base (initial
    /// atomicity is one repository), carry disjoint changes and carry every
    /// change any member `requires`. Each manifest must hash to its recorded
    /// digest, so the pins name exactly the manifests the group was built from.
    pub fn assemble(
        combination: Combination,
        members: &[TransactionVersion],
    ) -> Result<Self, GroupError> {
        for member in members {
            if member.manifest.digest() != member.digest {
                return Err(GroupError::DigestMismatch(member.id.clone()));
            }
            if member.repository != member.manifest.target().repository {
                return Err(GroupError::MixedTarget(member.id.clone()));
            }
        }
        let members = members.iter().map(|m| Member {
            transaction: &m.id,
            version: m.version,
            manifest: &m.manifest,
        });
        Self::of_members(combination, members.collect())
    }

    /// [`Group::assemble`] over members whose manifests are already known to be
    /// the ones they name.
    pub(crate) fn of_members(
        combination: Combination,
        mut members: Vec<Member<'_>>,
    ) -> Result<Self, GroupError> {
        if members.is_empty() || members.len() > MAX_GROUP_MEMBERS {
            return Err(GroupError::MemberCount(members.len()));
        }
        if combination == Combination::Compatible {
            members.sort_by(|a, b| a.transaction.cmp(b.transaction));
        }
        let target = members[0].manifest.target();
        let mut seen = BTreeSet::new();
        let mut carried = BTreeSet::new();
        let mut sequence = Vec::new();
        for (index, member) in members.iter().enumerate() {
            if !seen.insert(member.transaction) {
                return Err(GroupError::DuplicateTransaction(member.transaction.clone()));
            }
            if member.manifest.target() != target {
                return Err(GroupError::MixedTarget(member.transaction.clone()));
            }
            for change in member.manifest.membership().changes() {
                if !carried.insert(change.clone()) {
                    return Err(GroupError::DuplicateChange(change.clone()));
                }
                sequence.push((change.clone(), index));
            }
        }
        let required = members
            .iter()
            .flat_map(|m| m.manifest.membership().requires());
        if let Some(missing) = required.into_iter().find(|c| !carried.contains(*c)) {
            return Err(GroupError::Uncarried(missing.clone()));
        }
        let pins: Vec<Pin> = members
            .iter()
            .map(|m| Pin {
                transaction: m.transaction.clone(),
                version: m.version,
                manifest: m.manifest.digest(),
            })
            .collect();
        let mut group = Self {
            id: GroupId([0; 32]),
            combination,
            repository: target.repository.clone(),
            branch: target.branch.clone(),
            base: target.base.clone(),
            pins,
            sequence,
            checks: members
                .iter()
                .flat_map(|m| m.manifest.checks())
                .cloned()
                .collect(),
            policies: members
                .iter()
                .flat_map(|m| m.manifest.policies())
                .cloned()
                .collect(),
            manifests: members.iter().map(|m| m.manifest.clone()).collect(),
        };
        group.id = GroupId(
            Sha256::new()
                .chain_update(GROUP_DOMAIN)
                .chain_update(group.encode())
                .finalize()
                .into(),
        );
        Ok(group)
    }

    pub fn id(&self) -> GroupId {
        self.id
    }
    pub fn combination(&self) -> Combination {
        self.combination
    }
    pub fn repository(&self) -> &RepositoryId {
        &self.repository
    }
    /// The authoritative ref a promotion of this group would update.
    pub fn branch(&self) -> &Branch {
        &self.branch
    }
    /// The authoritative revision every member was defined against.
    pub fn base(&self) -> &GitObjectId {
        &self.base
    }
    /// Pinned transaction versions: given order for `Ordered`, by ID for `Compatible`.
    pub fn pins(&self) -> &[Pin] {
        &self.pins
    }
    /// Carried changes in declared order: pins in order, each manifest's changes in order.
    pub fn changes(&self) -> impl Iterator<Item = &ChangeId> {
        self.sequence.iter().map(|(c, _)| c)
    }
    /// The pin that carries `change`.
    pub fn carrier(&self, change: &ChangeId) -> Option<&Pin> {
        self.sequence
            .iter()
            .find(|(c, _)| c == change)
            .map(|(_, i)| &self.pins[*i])
    }
    /// Checks the combined candidate must pass: the union of every member's checks.
    pub fn checks(&self) -> &BTreeSet<CheckName> {
        &self.checks
    }
    /// Policies the members name, as a union.
    pub fn policies(&self) -> &BTreeSet<PolicyRef> {
        &self.policies
    }

    /// Each pin with the manifest it names, in pin order.
    pub(crate) fn members(&self) -> impl Iterator<Item = (&Pin, &Manifest)> {
        self.pins.iter().zip(&self.manifests)
    }

    /// The Integration port's view: exact transaction versions, in pin order.
    pub fn definition(&self) -> Result<GroupDefinition, continuum_ports::PortError> {
        GroupDefinition::new(
            self.pins
                .iter()
                .map(|p| (p.transaction.clone(), p.version))
                .collect(),
        )
    }

    /// Check that `closure` is this group's closure and that applying it in
    /// closure order honours the declared order.
    ///
    /// The closure must be for this repository and base, with exactly the
    /// carried changes as roots, and every member carried. Under exact
    /// path-level application the candidate tree depends only on the relative
    /// order of changes that touch the same path, so the declared order is
    /// honoured when, for every path, the changes touching it come in declared
    /// order, and no change is declared before one it depends on. A
    /// `Compatible` group checks this within each member, and refuses a path
    /// touched by two members.
    pub fn check_closure(&self, closure: &Closure) -> Result<(), GroupError> {
        let target = closure.target();
        let roots: BTreeSet<&ChangeId> = self.changes().collect();
        if target.repository != self.repository.as_str()
            || target.revision != self.base
            || closure.roots().iter().collect::<BTreeSet<_>>() != roots
        {
            return Err(GroupError::ClosureMismatch);
        }
        let declared: BTreeMap<&ChangeId, (usize, usize)> = self
            .sequence
            .iter()
            .enumerate()
            .map(|(pos, (c, pin))| (c, (pos, *pin)))
            .collect();
        let mut paths: BTreeMap<&GitPath, Vec<Touch<'_>>> = BTreeMap::new();
        for (applied, member) in closure.members().iter().enumerate() {
            let &(pos, pin) = declared
                .get(member.id())
                .ok_or_else(|| GroupError::Uncarried(member.id().clone()))?;
            self.check_dependencies(
                member.id(),
                pos,
                pin,
                member.manifest().dependencies(),
                &declared,
            )?;
            for modification in member.manifest().modifications() {
                paths.entry(&modification.path).or_default().push(Touch {
                    declared: pos,
                    applied,
                    pin,
                    change: member.id(),
                });
            }
        }
        for (path, mut touches) in paths {
            touches.sort_by_key(|t| t.declared);
            self.check_path(path, &touches)?;
        }
        Ok(())
    }

    fn check_dependencies(
        &self,
        change: &ChangeId,
        pos: usize,
        pin: usize,
        dependencies: &[continuum_kernel::Dependency],
        declared: &BTreeMap<&ChangeId, (usize, usize)>,
    ) -> Result<(), GroupError> {
        for dependency in dependencies {
            let Some(&(dep_pos, dep_pin)) = declared.get(&dependency.change) else {
                continue;
            };
            let ordered = self.combination == Combination::Ordered || dep_pin == pin;
            if ordered && dep_pos > pos {
                return Err(GroupError::OrderViolation {
                    earlier: dependency.change.clone(),
                    later: change.clone(),
                });
            }
        }
        Ok(())
    }

    /// `touches` of one path, in declared order.
    fn check_path(&self, path: &GitPath, touches: &[Touch<'_>]) -> Result<(), GroupError> {
        for pair in touches.windows(2) {
            let (first, second) = (&pair[0], &pair[1]);
            if self.combination == Combination::Compatible && first.pin != second.pin {
                let (a, b) = (first.pin.min(second.pin), first.pin.max(second.pin));
                return Err(GroupError::NotCompatible {
                    path: path.clone(),
                    first: self.pins[a].transaction.clone(),
                    second: self.pins[b].transaction.clone(),
                });
            }
            if first.applied > second.applied {
                return Err(GroupError::OrderViolation {
                    earlier: first.change.clone(),
                    later: second.change.clone(),
                });
            }
        }
        Ok(())
    }

    /// Canonical bytes the identity hashes.
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&GROUP_SCHEMA.to_be_bytes());
        out.push(self.combination as u8);
        put_text(&mut out, self.repository.as_str());
        put_text(&mut out, self.branch.as_str());
        out.push(self.base.format());
        out.extend_from_slice(self.base.as_bytes());
        put_count(&mut out, self.pins.len());
        for pin in &self.pins {
            put_text(&mut out, pin.transaction.as_str());
            out.extend_from_slice(&pin.version.get().to_be_bytes());
            out.extend_from_slice(&pin.manifest.0);
        }
        out
    }
}

/// One change touching one path: its declared and applied positions and its pin.
struct Touch<'a> {
    declared: usize,
    applied: usize,
    pin: usize,
    change: &'a ChangeId,
}

/// The closure a candidate was built from, and the group it belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Provenance {
    pub group: GroupId,
    pub closure: ClosureId,
    /// Each applied change, in application order, with the pin that carries it.
    pub applied: Vec<(ChangeId, Pin)>,
}

fn put_count(out: &mut Vec<u8>, n: usize) {
    // Pins are bounded by MAX_GROUP_MEMBERS, far below u32::MAX.
    out.extend_from_slice(&u32::try_from(n).unwrap_or(u32::MAX).to_be_bytes());
}

/// Names here are validated port and transaction names, well under u16::MAX bytes.
fn put_text(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(&u16::try_from(text.len()).unwrap_or(u16::MAX).to_be_bytes());
    out.extend_from_slice(text.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use continuum_kernel::{HASH_SHA256, SCHEMA_VERSION};
    use continuum_ports::Principal;
    use continuum_transaction::{Manifest, Membership, Target};

    fn record(name: &str, seed: u8) -> TransactionVersion {
        let change = ChangeId::from_parts(SCHEMA_VERSION, HASH_SHA256, [seed; 32]).expect("id");
        let target = Target {
            repository: RepositoryId::new("repo:g").expect("repository"),
            branch: Branch::new("refs/heads/main").expect("branch"),
            base: GitObjectId::Sha1([0x11; 20]),
        };
        let membership = Membership::new(target, vec![change], []).expect("membership");
        let manifest = Manifest::new(membership, [], []).expect("manifest");
        TransactionVersion {
            repository: RepositoryId::new("repo:g").expect("repository"),
            id: TransactionId::new(name).expect("transaction"),
            version: Version::FIRST,
            digest: manifest.digest(),
            manifest,
            actor: Principal::new("agent:g").expect("principal"),
            seq: 1,
        }
    }

    /// The documented layout, assembled by hand from its parts.
    fn expected(combination: u8, pins: &[&TransactionVersion]) -> Vec<u8> {
        let mut out = vec![0, 1, combination];
        for text in ["repo:g", "refs/heads/main"] {
            out.extend_from_slice(&(text.len() as u16).to_be_bytes());
            out.extend_from_slice(text.as_bytes());
        }
        out.push(1);
        out.extend_from_slice(&[0x11; 20]);
        out.extend_from_slice(&(pins.len() as u32).to_be_bytes());
        for pin in pins {
            out.extend_from_slice(&(pin.id.as_str().len() as u16).to_be_bytes());
            out.extend_from_slice(pin.id.as_str().as_bytes());
            out.extend_from_slice(&1u64.to_be_bytes());
            out.extend_from_slice(&pin.digest.0);
        }
        out
    }

    #[test]
    fn identity_hashes_the_documented_encoding() {
        let (a, b) = (record("T-a", 1), record("T-b", 2));
        let ordered =
            Group::assemble(Combination::Ordered, &[b.clone(), a.clone()]).expect("group");
        assert_eq!(ordered.encode(), expected(1, &[&b, &a]));
        let digest: [u8; 32] = Sha256::new()
            .chain_update(GROUP_DOMAIN)
            .chain_update(expected(1, &[&b, &a]))
            .finalize()
            .into();
        assert_eq!(ordered.id(), GroupId(digest));

        let compatible =
            Group::assemble(Combination::Compatible, &[b.clone(), a.clone()]).expect("group");
        assert_eq!(
            compatible.encode(),
            expected(2, &[&a, &b]),
            "compatible pins sort by ID"
        );
    }
}
