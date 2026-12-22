//! Event payloads, schema 1: big endian, length-prefixed, strict, so one value
//! has one encoding and an intent's SHA-256 is a stable operation id.

use continuum_authority::{Branch, DecisionId, GrantId, Millis, Target};
use continuum_kernel::GitObjectId;
use continuum_ports::{
    EvidenceRef, GroupDefinition, Principal, RepositoryId, TransactionId, Version,
};
use sha2::{Digest as _, Sha256};

use crate::model::{Intent, OperationId};

pub type Bad = &'static str;

/// Longest reason text kept in an outcome, in bytes.
pub const MAX_REASON: usize = 1024;

/// Kind of the companion event that times the `promotion.*` event before it in
/// the same commit. It is its own kind, and the events it times keep schema 1,
/// so that a build without it still reads every transition: such a build skips
/// a kind it does not know, but would act on a stale phase if it had to refuse
/// a transition it could not decode.
pub const TIME_KIND: &str = "promotion.time";

pub fn encode_time(at: Millis) -> Vec<u8> {
    at.0.to_be_bytes().to_vec()
}

pub fn decode_time(bytes: &[u8]) -> Option<Millis> {
    bytes.try_into().ok().map(|b| Millis(u64::from_be_bytes(b)))
}

const INTENT_DOMAIN: &[u8] = b"converge.continuum/promotion-intent\0";

pub fn operation_id(intent: &Intent) -> OperationId {
    let mut w = Writer::default();
    w.intent(intent);
    let mut hash = Sha256::new();
    hash.update(INTENT_DOMAIN);
    hash.update(&w.0);
    OperationId(hash.finalize().into())
}

/// The observation or decision that ends a phase.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Confirmed,
    BaseUnchanged,
    Diverged(Option<GitObjectId>),
    Unknown(String),
    Failed(String),
    Canceled(Principal),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Intent(Box<Intent>),
    Attempt { attempt: u32, decision: DecisionId },
    Outcome(Outcome),
}

/// `text` cut to at most [`MAX_REASON`] bytes on a character boundary.
pub fn reason(text: &str) -> String {
    let mut end = text.len().min(MAX_REASON);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

impl Event {
    pub const KINDS: [&'static str; 3] =
        ["promotion.intent", "promotion.attempt", "promotion.outcome"];

    pub fn kind(&self) -> &'static str {
        Self::KINDS[match self {
            Self::Intent(_) => 0,
            Self::Attempt { .. } => 1,
            Self::Outcome(_) => 2,
        }]
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        match self {
            Self::Intent(intent) => w.intent(intent),
            Self::Attempt { attempt, decision } => {
                w.u32(*attempt as usize);
                w.raw(&decision.0);
            }
            Self::Outcome(outcome) => w.outcome(outcome),
        }
        w.0
    }

    /// Decode a payload of `kind`; `None` for a kind this crate does not own.
    pub fn decode(kind: &str, bytes: &[u8]) -> Option<Result<Self, Bad>> {
        let i = Self::KINDS.iter().position(|k| *k == kind)?;
        let mut r = Reader(bytes);
        let event = match i {
            0 => r.intent().map(|i| Self::Intent(Box::new(i))),
            1 => (|| {
                Ok(Self::Attempt {
                    attempt: u32::try_from(r.u32()?).map_err(|_| "attempt")?,
                    decision: DecisionId(r.array()?),
                })
            })(),
            _ => r.outcome().map(Self::Outcome),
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
    fn object(&mut self, id: &GitObjectId) {
        self.u8(id.format());
        self.raw(id.as_bytes());
    }
    fn target(&mut self, t: &Target) {
        self.str(t.repository.as_str());
        self.str(t.branch.as_str());
        self.object(&t.expected_base);
        self.object(&t.candidate);
        let members = t.group.members();
        self.u32(members.len());
        for (id, v) in members {
            self.str(id.as_str());
            self.u64(v.get());
        }
    }
    fn intent(&mut self, i: &Intent) {
        self.target(&i.target);
        self.raw(&i.validation.0);
        self.raw(&i.grant.0);
        self.raw(&i.authorization.0);
        self.str(i.actor.as_str());
    }
    fn outcome(&mut self, o: &Outcome) {
        match o {
            Outcome::Confirmed => self.u8(0),
            Outcome::BaseUnchanged => self.u8(1),
            Outcome::Diverged(observed) => {
                self.u8(2);
                match observed {
                    None => self.u8(0),
                    Some(id) => {
                        self.u8(1);
                        self.object(id);
                    }
                }
            }
            Outcome::Unknown(why) => {
                self.u8(3);
                self.str(why);
            }
            Outcome::Failed(why) => {
                self.u8(4);
                self.str(why);
            }
            Outcome::Canceled(by) => {
                self.u8(5);
                self.str(by.as_str());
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
    fn reason(&mut self) -> Result<String, Bad> {
        let s = self.str()?;
        if s.len() > MAX_REASON {
            return Err("reason too long");
        }
        Ok(s.to_owned())
    }
    fn end(&self) -> Result<(), Bad> {
        if self.0.is_empty() {
            return Ok(());
        }
        Err("trailing bytes")
    }
    fn object(&mut self) -> Result<GitObjectId, Bad> {
        match self.u8()? {
            1 => Ok(GitObjectId::Sha1(self.array()?)),
            2 => Ok(GitObjectId::Sha256(self.array()?)),
            _ => Err("bad object format"),
        }
    }
    fn principal(&mut self) -> Result<Principal, Bad> {
        Principal::new(self.str()?).map_err(|_| "invalid principal")
    }
    fn target(&mut self) -> Result<Target, Bad> {
        let repository = RepositoryId::new(self.str()?).map_err(|_| "invalid repository")?;
        let branch = Branch::new(self.str()?).map_err(|_| "invalid branch")?;
        let expected_base = self.object()?;
        let candidate = self.object()?;
        let n = self.u32()?;
        if n > self.0.len() {
            return Err("list longer than payload");
        }
        let members = (0..n)
            .map(|_| {
                let id = TransactionId::new(self.str()?).map_err(|_| "invalid transaction")?;
                let v = Version::new(self.u64()?).ok_or("zero version")?;
                Ok((id, v))
            })
            .collect::<Result<Vec<_>, Bad>>()?;
        let group = GroupDefinition::new(members).map_err(|_| "invalid group")?;
        Ok(Target {
            repository,
            branch,
            expected_base,
            candidate,
            group,
        })
    }
    fn intent(&mut self) -> Result<Intent, Bad> {
        Ok(Intent {
            target: self.target()?,
            validation: EvidenceRef(self.array()?),
            grant: GrantId(self.array()?),
            authorization: DecisionId(self.array()?),
            actor: self.principal()?,
        })
    }
    fn outcome(&mut self) -> Result<Outcome, Bad> {
        Ok(match self.u8()? {
            0 => Outcome::Confirmed,
            1 => Outcome::BaseUnchanged,
            2 => Outcome::Diverged(match self.u8()? {
                0 => None,
                1 => Some(self.object()?),
                _ => return Err("bad option tag"),
            }),
            3 => Outcome::Unknown(self.reason()?),
            4 => Outcome::Failed(self.reason()?),
            5 => Outcome::Canceled(self.principal()?),
            _ => return Err("bad outcome tag"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasons_are_cut_on_a_character_boundary() {
        let long = "é".repeat(MAX_REASON);
        let cut = reason(&long);
        assert!(cut.len() <= MAX_REASON);
        assert!(cut.chars().all(|c| c == 'é'));
    }

    /// These bytes are what every earlier build reads and writes. Changing them
    /// needs a way to stop those builds from appending to the same operation.
    #[test]
    fn transitions_keep_the_encoding_earlier_builds_read() {
        let attempt = Event::Attempt {
            attempt: 2,
            decision: DecisionId([7; 32]),
        };
        assert_eq!(attempt.encode(), [&[0, 0, 0, 2][..], &[7; 32]].concat());
        let outcomes = [
            (Outcome::Confirmed, vec![0]),
            (Outcome::BaseUnchanged, vec![1]),
            (Outcome::Diverged(None), vec![2, 0]),
            (Outcome::Unknown("x".into()), vec![3, 0, 0, 0, 1, b'x']),
            (Outcome::Failed("x".into()), vec![4, 0, 0, 0, 1, b'x']),
        ];
        for (outcome, bytes) in outcomes {
            assert_eq!(Event::Outcome(outcome).encode(), bytes);
        }
        assert_eq!(Event::decode(TIME_KIND, &encode_time(Millis(7))), None);
    }

    #[test]
    fn times_round_trip_and_other_lengths_are_refused() {
        assert_eq!(decode_time(&encode_time(Millis(7))), Some(Millis(7)));
        assert_eq!(decode_time(&[0; 7]), None);
        assert_eq!(decode_time(&[0; 9]), None);
    }

    #[test]
    fn outcomes_round_trip_and_trailing_bytes_are_refused() {
        let all = [
            Outcome::Confirmed,
            Outcome::BaseUnchanged,
            Outcome::Diverged(None),
            Outcome::Diverged(Some(GitObjectId::Sha1([3; 20]))),
            Outcome::Unknown("timeout".into()),
            Outcome::Failed("unsupported".into()),
        ];
        for outcome in all {
            let event = Event::Outcome(outcome);
            let mut bytes = event.encode();
            let decoded = Event::decode(event.kind(), &bytes);
            assert_eq!(decoded, Some(Ok(event.clone())));
            bytes.push(0);
            assert_eq!(
                Event::decode(event.kind(), &bytes),
                Some(Err("trailing bytes"))
            );
        }
        assert_eq!(Event::decode("authority.decision", &[]), None);
    }
}
