//! The journal payload of one application, schema 1. Big endian, length
//! prefixed and strict: a record has exactly one encoding.
//!
//! ```text
//! u32 len + repository | 32 closure | u32 n + n x change | object expected base
//! text strategy | text tool | text actor | u32 attempt
//! u8 0, or u8 1 + 32 retried application
//! outcome: u8 1 + object actual base          StaleBase
//!          u8 2 + object tree + u32 n + n x 32 evidence   Applied
//!          u8 3 + u32 n + n x (change, u32 len + path)    Conflicted
//!          u8 4 + text reason                 Failed
//! change = u16 schema | u8 hash | 32 digest;  object = u8 format | bytes
//! text = u16 len | UTF-8
//! ```

use continuum_closure::ClosureId;
use continuum_kernel::{ChangeId, GitObjectId, GitPath};
use continuum_ports::{EvidenceRef, Principal};

use crate::{Application, ApplicationId, Conflict, Inputs, Outcome, Strategy, checked};

pub(crate) fn encode(application: &Application) -> Vec<u8> {
    let inputs = &application.inputs;
    let mut out = Vec::new();
    put_bytes(&mut out, inputs.repository.as_bytes());
    out.extend_from_slice(inputs.closure.digest());
    put_count(&mut out, inputs.members.len());
    for member in &inputs.members {
        put_change(&mut out, member);
    }
    put_object(&mut out, &inputs.expected_base);
    put_text(&mut out, inputs.strategy.name());
    put_text(&mut out, inputs.strategy.tool());
    put_text(&mut out, inputs.actor.as_str());
    out.extend_from_slice(&inputs.attempt.to_be_bytes());
    match &inputs.retry_of {
        None => out.push(0),
        Some(previous) => {
            out.push(1);
            out.extend_from_slice(previous.digest());
        }
    }
    put_outcome(&mut out, &application.outcome);
    out
}

fn put_outcome(out: &mut Vec<u8>, outcome: &Outcome) {
    match outcome {
        Outcome::StaleBase { actual } => {
            out.push(1);
            put_object(out, actual);
        }
        Outcome::Applied { tree, evidence } => {
            out.push(2);
            put_object(out, tree);
            put_count(out, evidence.len());
            for item in evidence {
                out.extend_from_slice(&item.0);
            }
        }
        Outcome::Conflicted(conflicts) => {
            out.push(3);
            put_count(out, conflicts.len());
            for conflict in conflicts {
                put_change(out, &conflict.change);
                put_bytes(out, conflict.path.as_bytes());
            }
        }
        Outcome::Failed(reason) => {
            out.push(4);
            put_text(out, reason);
        }
    }
}

/// The application the bytes record, its identity computed from its inputs.
/// `None` for anything [`encode`] would not write for a finalized attempt.
pub(crate) fn decode(bytes: &[u8]) -> Option<Application> {
    let mut r = Reader(bytes);
    let inputs = Inputs {
        repository: String::from_utf8(r.bytes()?.to_vec()).ok()?,
        closure: ClosureId::from_digest(r.array()?),
        members: r.list(Reader::change)?,
        expected_base: r.object()?,
        strategy: Strategy::new(r.text()?, r.text()?).ok()?,
        actor: Principal::new(r.text()?).ok()?,
        attempt: u32::from_be_bytes(r.array()?),
        retry_of: match r.u8()? {
            0 => None,
            1 => Some(ApplicationId::from_digest(r.array()?)),
            _ => return None,
        },
    };
    let outcome = r.outcome()?;
    let first = inputs.attempt == 1 && inputs.retry_of.is_none();
    let retry = inputs.attempt > 1 && inputs.retry_of.is_some();
    let possible = match &outcome {
        Outcome::StaleBase { actual } => *actual != inputs.expected_base,
        Outcome::Conflicted(conflicts) => {
            !conflicts.is_empty() && conflicts.windows(2).all(|w| w[0] < w[1])
        }
        Outcome::Applied { .. } | Outcome::Failed(_) => true,
    };
    ((first || retry) && possible && r.0.is_empty()).then(|| Application {
        id: ApplicationId::of(&inputs),
        inputs,
        outcome,
    })
}

fn put_count(out: &mut Vec<u8>, n: usize) {
    // A payload is bounded by the journal's 16 MiB body limit.
    out.extend_from_slice(&u32::try_from(n).unwrap_or(u32::MAX).to_be_bytes());
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    put_count(out, bytes.len());
    out.extend_from_slice(bytes);
}

/// `text` is a checked name or reason, far below u16::MAX bytes.
fn put_text(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(&u16::try_from(text.len()).unwrap_or(u16::MAX).to_be_bytes());
    out.extend_from_slice(text.as_bytes());
}

fn put_change(out: &mut Vec<u8>, id: &ChangeId) {
    out.extend_from_slice(&id.schema_version().to_be_bytes());
    out.push(id.hash_algorithm());
    out.extend_from_slice(id.digest());
}

fn put_object(out: &mut Vec<u8>, id: &GitObjectId) {
    out.push(id.format());
    out.extend_from_slice(id.as_bytes());
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(n)?;
        self.0 = tail;
        Some(head)
    }
    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.array::<1>()?[0])
    }
    fn count(&mut self) -> Option<usize> {
        usize::try_from(u32::from_be_bytes(self.array()?)).ok()
    }
    fn bytes(&mut self) -> Option<&'a [u8]> {
        let n = self.count()?;
        self.take(n)
    }
    fn text(&mut self) -> Option<String> {
        let n = usize::from(u16::from_be_bytes(self.array()?));
        String::from_utf8(self.take(n)?.to_vec()).ok()
    }
    /// Stops at the first item the bytes do not hold, so a forged count costs nothing.
    fn list<T>(&mut self, item: impl Fn(&mut Self) -> Option<T>) -> Option<Vec<T>> {
        (0..self.count()?).map(|_| item(self)).collect()
    }
    fn change(&mut self) -> Option<ChangeId> {
        let schema = u16::from_be_bytes(self.array()?);
        ChangeId::from_parts(schema, self.u8()?, self.array()?).ok()
    }
    fn object(&mut self) -> Option<GitObjectId> {
        match self.u8()? {
            1 => Some(GitObjectId::Sha1(self.array()?)),
            2 => Some(GitObjectId::Sha256(self.array()?)),
            _ => None,
        }
    }
    fn conflict(&mut self) -> Option<Conflict> {
        Some(Conflict {
            change: self.change()?,
            path: GitPath::new(self.bytes()?).ok()?,
        })
    }
    fn outcome(&mut self) -> Option<Outcome> {
        Some(match self.u8()? {
            1 => Outcome::StaleBase {
                actual: self.object()?,
            },
            2 => Outcome::Applied {
                tree: self.object()?,
                evidence: self.list(|r| r.array().map(EvidenceRef))?,
            },
            3 => Outcome::Conflicted(self.list(Self::conflict)?),
            4 => Outcome::Failed(checked("failure reason", self.text()?).ok()?),
            _ => return None,
        })
    }
}
