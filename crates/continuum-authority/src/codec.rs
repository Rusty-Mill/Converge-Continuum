//! Event payload encoding, schema 1: big endian, length-prefixed, strict.
//!
//! One value has exactly one encoding, so the SHA-256 of a grant's or decision's
//! encoding is a stable identity.

use continuum_kernel::GitObjectId;
use continuum_ports::{
    EvidenceRef, GroupDefinition, Principal, RepositoryId, TransactionId, Version,
};
use sha2::{Digest as _, Sha256};
use std::{collections::BTreeSet, num::NonZeroU8};

use crate::model::{
    Branch, DecisionId, DecisionRecord, Denial, Grant, GrantId, Level, Millis, Policy, ScopeField,
    Stage, Target, Verdict,
};

/// Why a payload does not decode.
pub type Bad = &'static str;

const GRANT_DOMAIN: &[u8] = b"converge.continuum/authority-grant\0";
const DECISION_DOMAIN: &[u8] = b"converge.continuum/authority-decision\0";

fn sha256(domain: &[u8], bytes: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(domain);
    hash.update(bytes);
    hash.finalize().into()
}

pub fn grant_id(grant: &Grant) -> GrantId {
    let mut w = Writer::default();
    w.grant(grant);
    GrantId(sha256(GRANT_DOMAIN, &w.0))
}

pub fn decision_id(record: &DecisionRecord) -> DecisionId {
    let mut w = Writer::default();
    w.decision(record);
    DecisionId(sha256(DECISION_DOMAIN, &w.0))
}

/// One authority event, as stored in the journal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// A policy version. `author` is `None` for the installed first version;
    /// `cosigner` is the second admin of a broadening change.
    Policy {
        repository: RepositoryId,
        author: Option<Principal>,
        cosigner: Option<Principal>,
        policy: Policy,
    },
    Grant {
        issuer: Principal,
        grant: Grant,
    },
    Approval {
        grant: GrantId,
        approver: Principal,
        evidence: EvidenceRef,
    },
    Revocation {
        grant: GrantId,
        by: Principal,
    },
    Decision(DecisionRecord),
}

impl Event {
    pub const KINDS: [&'static str; 5] = [
        "authority.policy",
        "authority.grant",
        "authority.approval",
        "authority.revocation",
        "authority.decision",
    ];

    pub fn kind(&self) -> &'static str {
        let i = match self {
            Self::Policy { .. } => 0,
            Self::Grant { .. } => 1,
            Self::Approval { .. } => 2,
            Self::Revocation { .. } => 3,
            Self::Decision(_) => 4,
        };
        Self::KINDS[i]
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        match self {
            Self::Policy {
                repository,
                author,
                cosigner,
                policy,
            } => {
                w.str(repository.as_str());
                w.opt(author.as_ref(), |w, p| w.str(p.as_str()));
                w.opt(cosigner.as_ref(), |w, p| w.str(p.as_str()));
                w.policy(policy);
            }
            Self::Grant { issuer, grant } => {
                w.str(issuer.as_str());
                w.grant(grant);
            }
            Self::Approval {
                grant,
                approver,
                evidence,
            } => {
                w.raw(&grant.0);
                w.str(approver.as_str());
                w.raw(&evidence.0);
            }
            Self::Revocation { grant, by } => {
                w.raw(&grant.0);
                w.str(by.as_str());
            }
            Self::Decision(record) => w.decision(record),
        }
        w.0
    }

    /// Decode a payload of `kind`; `None` for a kind this crate does not own.
    pub fn decode(kind: &str, bytes: &[u8]) -> Option<Result<Self, Bad>> {
        let i = Self::KINDS.iter().position(|k| *k == kind)?;
        let mut r = Reader(bytes);
        let event = match i {
            0 => (|| {
                Ok(Self::Policy {
                    repository: r.repository()?,
                    author: r.opt(Reader::principal)?,
                    cosigner: r.opt(Reader::principal)?,
                    policy: r.policy()?,
                })
            })(),
            1 => (|| {
                Ok(Self::Grant {
                    issuer: r.principal()?,
                    grant: r.grant()?,
                })
            })(),
            2 => (|| {
                Ok(Self::Approval {
                    grant: GrantId(r.array()?),
                    approver: r.principal()?,
                    evidence: EvidenceRef(r.array()?),
                })
            })(),
            3 => (|| {
                Ok(Self::Revocation {
                    grant: GrantId(r.array()?),
                    by: r.principal()?,
                })
            })(),
            _ => r.decision().map(Self::Decision),
        };
        Some(event.and_then(|e| r.end().map(|()| e)))
    }
}

#[derive(Default)]
struct Writer(Vec<u8>);

impl Writer {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn u32(&mut self, v: usize) {
        // Every encoded length is bounded far below u32::MAX by its type.
        self.0.extend_from_slice(&(v as u32).to_be_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    fn raw(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
    }
    fn str(&mut self, s: &str) {
        self.u32(s.len());
        self.raw(s.as_bytes());
    }
    fn opt<T>(&mut self, v: Option<&T>, put: impl FnOnce(&mut Self, &T)) {
        match v {
            None => self.u8(0),
            Some(v) => {
                self.u8(1);
                put(self, v);
            }
        }
    }
    fn list<T>(
        &mut self,
        items: impl ExactSizeIterator<Item = T>,
        mut put: impl FnMut(&mut Self, T),
    ) {
        self.u32(items.len());
        items.for_each(|item| put(self, item));
    }
    fn object(&mut self, id: &GitObjectId) {
        self.u8(id.format());
        self.raw(id.as_bytes());
    }
    fn principals(&mut self, set: &BTreeSet<Principal>) {
        self.list(set.iter(), |w, p| w.str(p.as_str()));
    }
    fn policy(&mut self, p: &Policy) {
        self.u8(p.level as u8);
        self.list(p.branches.iter(), |w, b| w.str(b.as_str()));
        self.principals(&p.approvers);
        self.u8(p.min_approvals.get());
        self.principals(&p.admins);
    }
    fn target(&mut self, t: &Target) {
        self.str(t.repository.as_str());
        self.str(t.branch.as_str());
        self.object(&t.expected_base);
        self.object(&t.candidate);
        self.list(t.group.members().iter(), |w, (id, v)| {
            w.str(id.as_str());
            w.u64(v.get());
        });
    }
    fn grant(&mut self, g: &Grant) {
        self.target(&g.target);
        self.str(g.actor.as_str());
        self.u64(g.policy_version);
        self.u64(g.not_before.0);
        self.u64(g.expires.0);
    }
    fn evidence(&mut self, refs: &[EvidenceRef]) {
        self.list(refs.iter(), |w, e| w.raw(&e.0));
    }
    fn decision(&mut self, d: &DecisionRecord) {
        self.u8(match d.stage {
            Stage::Prepare => 0,
            Stage::Promote => 1,
        });
        self.target(&d.target);
        self.str(d.actor.as_str());
        self.evidence(&d.evidence);
        self.opt(d.grant.as_ref(), |w, g| w.raw(&g.0));
        self.opt(d.policy_version.as_ref(), |w, v| w.u64(*v));
        self.list(d.approvals.iter(), |w, (who, e)| {
            w.str(who.as_str());
            w.raw(&e.0);
        });
        self.u64(d.at.0);
        self.verdict(&d.verdict);
    }
    fn verdict(&mut self, v: &Verdict) {
        let Verdict::Denied(denial) = v else {
            return self.u8(0);
        };
        match denial {
            Denial::MissingPromoteGrant => self.u8(1),
            Denial::NoPolicy => self.u8(2),
            Denial::LevelForbids(level) => {
                self.u8(3);
                self.u8(*level as u8);
            }
            Denial::NoAuthorization => self.u8(4),
            Denial::UnknownAuthorization => self.u8(5),
            Denial::Revoked => self.u8(6),
            Denial::NotYetValid => self.u8(7),
            Denial::Expired => self.u8(8),
            Denial::StalePolicy { granted, current } => {
                self.u8(9);
                self.u64(*granted);
                self.u64(*current);
            }
            Denial::WrongScope(field) => {
                self.u8(10);
                self.u8(*field as u8);
            }
            Denial::InsufficientApprovals { have, need } => {
                self.u8(11);
                self.u32(*have);
                self.u8(*need);
            }
        }
    }
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8], Bad> {
        if self.0.len() < n {
            return Err("truncated");
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }
    fn array<const N: usize>(&mut self) -> Result<[u8; N], Bad> {
        self.take(N)?.try_into().map_err(|_| "truncated")
    }
    fn u8(&mut self) -> Result<u8, Bad> {
        Ok(self.array::<1>()?[0])
    }
    fn u32(&mut self) -> Result<usize, Bad> {
        Ok(u32::from_be_bytes(self.array()?) as usize)
    }
    fn u64(&mut self) -> Result<u64, Bad> {
        Ok(u64::from_be_bytes(self.array()?))
    }
    fn str(&mut self) -> Result<&str, Bad> {
        let n = self.u32()?;
        std::str::from_utf8(self.take(n)?).map_err(|_| "not UTF-8")
    }
    fn end(&self) -> Result<(), Bad> {
        if self.0.is_empty() {
            return Ok(());
        }
        Err("trailing bytes")
    }
    fn opt<T>(&mut self, get: impl FnOnce(&mut Self) -> Result<T, Bad>) -> Result<Option<T>, Bad> {
        match self.u8()? {
            0 => Ok(None),
            1 => get(self).map(Some),
            _ => Err("bad option tag"),
        }
    }
    fn list<T>(&mut self, mut get: impl FnMut(&mut Self) -> Result<T, Bad>) -> Result<Vec<T>, Bad> {
        let n = self.u32()?;
        if n > self.0.len() {
            return Err("list longer than payload");
        }
        (0..n).map(|_| get(self)).collect()
    }
    fn set<T: Ord>(
        &mut self,
        get: impl FnMut(&mut Self) -> Result<T, Bad>,
    ) -> Result<BTreeSet<T>, Bad> {
        let items = self.list(get)?;
        if items.windows(2).any(|w| w[0] >= w[1]) {
            return Err("set not in strictly increasing order");
        }
        Ok(items.into_iter().collect())
    }
    fn principal(&mut self) -> Result<Principal, Bad> {
        Principal::new(self.str()?).map_err(|_| "invalid principal")
    }
    fn repository(&mut self) -> Result<RepositoryId, Bad> {
        RepositoryId::new(self.str()?).map_err(|_| "invalid repository")
    }
    fn branch(&mut self) -> Result<Branch, Bad> {
        Branch::new(self.str()?).map_err(|_| "invalid branch")
    }
    fn object(&mut self) -> Result<GitObjectId, Bad> {
        match self.u8()? {
            1 => Ok(GitObjectId::Sha1(self.array()?)),
            2 => Ok(GitObjectId::Sha256(self.array()?)),
            _ => Err("bad object format"),
        }
    }
    fn level(&mut self) -> Result<Level, Bad> {
        match self.u8()? {
            1 => Ok(Level::Analysis),
            2 => Ok(Level::Preparation),
            3 => Ok(Level::Integration),
            _ => Err("bad level"),
        }
    }
    fn policy(&mut self) -> Result<Policy, Bad> {
        Ok(Policy {
            level: self.level()?,
            branches: self.set(Self::branch)?,
            approvers: self.set(Self::principal)?,
            min_approvals: NonZeroU8::new(self.u8()?).ok_or("zero approvals")?,
            admins: self.set(Self::principal)?,
        })
    }
    fn target(&mut self) -> Result<Target, Bad> {
        let repository = self.repository()?;
        let branch = self.branch()?;
        let expected_base = self.object()?;
        let candidate = self.object()?;
        let members = self.list(|r| {
            let id = TransactionId::new(r.str()?).map_err(|_| "invalid transaction")?;
            let v = Version::new(r.u64()?).ok_or("zero version")?;
            Ok((id, v))
        })?;
        let group = GroupDefinition::new(members).map_err(|_| "invalid group")?;
        Ok(Target {
            repository,
            branch,
            expected_base,
            candidate,
            group,
        })
    }
    fn grant(&mut self) -> Result<Grant, Bad> {
        Ok(Grant {
            target: self.target()?,
            actor: self.principal()?,
            policy_version: self.u64()?,
            not_before: Millis(self.u64()?),
            expires: Millis(self.u64()?),
        })
    }
    fn evidence(&mut self) -> Result<Vec<EvidenceRef>, Bad> {
        self.list(|r| r.array().map(EvidenceRef))
    }
    fn decision(&mut self) -> Result<DecisionRecord, Bad> {
        let stage = match self.u8()? {
            0 => Stage::Prepare,
            1 => Stage::Promote,
            _ => return Err("bad stage"),
        };
        Ok(DecisionRecord {
            stage,
            target: self.target()?,
            actor: self.principal()?,
            evidence: self.evidence()?,
            grant: self.opt(|r| r.array().map(GrantId))?,
            policy_version: self.opt(Self::u64)?,
            approvals: self.list(|r| Ok((r.principal()?, EvidenceRef(r.array()?))))?,
            at: Millis(self.u64()?),
            verdict: self.verdict()?,
        })
    }
    fn verdict(&mut self) -> Result<Verdict, Bad> {
        let denial = match self.u8()? {
            0 => return Ok(Verdict::Allowed),
            1 => Denial::MissingPromoteGrant,
            2 => Denial::NoPolicy,
            3 => Denial::LevelForbids(self.level()?),
            4 => Denial::NoAuthorization,
            5 => Denial::UnknownAuthorization,
            6 => Denial::Revoked,
            7 => Denial::NotYetValid,
            8 => Denial::Expired,
            9 => Denial::StalePolicy {
                granted: self.u64()?,
                current: self.u64()?,
            },
            10 => Denial::WrongScope(self.scope()?),
            11 => Denial::InsufficientApprovals {
                have: self.u32()?,
                need: self.u8()?,
            },
            _ => return Err("bad verdict"),
        };
        Ok(Verdict::Denied(denial))
    }
    fn scope(&mut self) -> Result<ScopeField, Bad> {
        const FIELDS: [ScopeField; 6] = [
            ScopeField::Repository,
            ScopeField::Branch,
            ScopeField::ExpectedBase,
            ScopeField::Candidate,
            ScopeField::Group,
            ScopeField::Actor,
        ];
        FIELDS
            .get(usize::from(self.u8()?))
            .copied()
            .ok_or("bad scope field")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_trailing_bytes_and_unknown_kinds() {
        let event = Event::Revocation {
            grant: GrantId([7; 32]),
            by: Principal::new("alice").expect("principal"),
        };
        let mut bytes = event.encode();
        assert_eq!(Event::decode(event.kind(), &bytes), Some(Ok(event.clone())));
        bytes.push(0);
        assert_eq!(
            Event::decode(event.kind(), &bytes),
            Some(Err("trailing bytes"))
        );
        assert_eq!(Event::decode("journal.other", &bytes), None);
    }

    #[test]
    fn scope_field_tags_round_trip() {
        for (i, f) in [
            ScopeField::Repository,
            ScopeField::Branch,
            ScopeField::ExpectedBase,
            ScopeField::Candidate,
            ScopeField::Group,
            ScopeField::Actor,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(f as usize, i);
            let mut w = Writer::default();
            w.verdict(&Verdict::Denied(Denial::WrongScope(f)));
            let mut r = Reader(&w.0);
            assert_eq!(r.verdict(), Ok(Verdict::Denied(Denial::WrongScope(f))));
        }
    }
}
