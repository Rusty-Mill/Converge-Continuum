//! Integration groups in the shared journal, once per identity.
//!
//! One `group.recorded` event per group, on the stream its [`GroupId`] names.
//! The payload carries the pinned manifests themselves, so replay assembles the
//! group again under every rule of [`Group::assemble`]. The store borrows the
//! journal for each call, so the one journal writer records groups beside every
//! other projection.

use continuum_journal::{
    Command, CommandKey, Cursor, EventKind, ExpectedVersion, Journal, JournalError, NewEvent,
    RecordedEvent, ReplayError, StreamId,
};
use continuum_ports::{MAX_GROUP_MEMBERS, TransactionId, Version};
use continuum_transaction::Manifest;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fmt;

use crate::group::Member;
use crate::{Combination, Group, GroupId};

/// Journal event kind of an assembled group.
pub const EVENT_KIND: &str = "group.recorded";
/// Payload schema of [`EVENT_KIND`].
pub const EVENT_SCHEMA: u16 = 1;

const KEY_DOMAIN: &[u8] = b"converge.continuum/integration-group-record\0";

/// Why a group was not recorded or the records could not be read.
#[derive(Debug)]
pub enum StoreError {
    Journal(JournalError),
    /// A journal name could not be formed (never for a valid group).
    Invalid(&'static str),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Journal(e) => write!(f, "group store: {e}"),
            Self::Invalid(what) => write!(f, "group store: invalid {what}"),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Journal(e) => Some(e),
            Self::Invalid(_) => None,
        }
    }
}

impl From<JournalError> for StoreError {
    fn from(e: JournalError) -> Self {
        Self::Journal(e)
    }
}

/// A group and the journal event that records it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recorded {
    pub group: Group,
    pub seq: u64,
}

/// Every recorded group, rebuilt from the journal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Groups {
    cursor: Cursor,
    records: BTreeMap<GroupId, Recorded>,
    rejected: Vec<u64>,
}

impl Groups {
    pub fn load(journal: &Journal) -> Result<Self, StoreError> {
        let mut store = Self {
            cursor: Cursor::START,
            records: BTreeMap::new(),
            rejected: Vec::new(),
        };
        store.sync(journal)?;
        Ok(store)
    }

    /// Durably record `group` and return the sequence number of its event.
    /// Recording it again writes nothing. A group whose manifests exceed the
    /// journal's body limit is refused as `Journal(Invalid)`.
    pub fn record(&mut self, journal: &mut Journal, group: &Group) -> Result<u64, StoreError> {
        self.sync(journal)?;
        if let Some(known) = self.records.get(&group.id()) {
            return Ok(known.seq);
        }
        let stream = stream_of(&group.id())?;
        let payload = encode(group);
        let command = Command {
            key: command_key(&payload)?,
            // Refused events may already sit on the stream; they do not count.
            expected: match journal.stream_version(&stream) {
                0 => ExpectedVersion::NoStream,
                version => ExpectedVersion::Exact(version),
            },
            stream,
            events: vec![NewEvent {
                kind: EventKind::new(EVENT_KIND).map_err(|_| StoreError::Invalid("event kind"))?,
                schema: EVENT_SCHEMA,
                artifacts: Vec::new(),
                payload,
            }],
        };
        let receipt = journal.append(command)?;
        self.sync(journal)?;
        Ok(receipt.first_seq)
    }

    pub fn get(&self, id: &GroupId) -> Option<&Recorded> {
        self.records.get(id)
    }

    /// Every recorded group, by identity.
    pub fn iter(&self) -> impl Iterator<Item = &Recorded> {
        self.records.values()
    }

    /// Journal sequence numbers of `group.recorded` events refused on replay.
    pub fn rejected(&self) -> &[u64] {
        &self.rejected
    }

    fn sync(&mut self, journal: &Journal) -> Result<(), StoreError> {
        // Applied only once replay completes, so a failure changes nothing.
        let mut fresh = Vec::new();
        self.cursor = journal
            .replay(self.cursor, |event: &RecordedEvent| {
                if event.kind.as_str() == EVENT_KIND {
                    fresh.push((event.seq, read(event)));
                }
                Ok::<(), Infallible>(())
            })
            .map_err(|e| match e {
                ReplayError::Journal(e) => StoreError::Journal(e),
                ReplayError::Apply(never) => match never {},
            })?;
        for (seq, group) in fresh {
            match group.filter(|g| !self.records.contains_key(&g.id())) {
                Some(group) => {
                    self.records.insert(group.id(), Recorded { group, seq });
                }
                None => self.rejected.push(seq),
            }
        }
        Ok(())
    }
}

/// A well-formed group of this schema, on the stream its content hashes to.
fn read(event: &RecordedEvent) -> Option<Group> {
    if event.schema != EVENT_SCHEMA || !event.artifacts.is_empty() {
        return None;
    }
    decode(&event.payload).filter(|g| stream_of(&g.id()).is_ok_and(|s| s == event.stream))
}

/// `group/<64 hex>`: one stream per identity.
fn stream_of(id: &GroupId) -> Result<StreamId, StoreError> {
    StreamId::new(format!("group/{}", hex(&id.0))).map_err(|_| StoreError::Invalid("stream"))
}

fn command_key(payload: &[u8]) -> Result<CommandKey, StoreError> {
    let digest = Sha256::new()
        .chain_update(KEY_DOMAIN)
        .chain_update(payload)
        .finalize();
    CommandKey::new(format!("gr1:{}", hex(&digest))).map_err(|_| StoreError::Invalid("command key"))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// Payload, schema 1, big endian:
// u8 combination (1 Ordered, 2 Compatible) | u32 n |
// n x (u16 len + transaction ID, u64 version, u32 len + canonical manifest), in pin order

fn encode(group: &Group) -> Vec<u8> {
    let mut out = vec![group.combination() as u8];
    put_count(&mut out, group.pins().len());
    for (pin, manifest) in group.members() {
        let id = pin.transaction.as_str();
        // A transaction ID is a checked name, far below u16::MAX bytes.
        out.extend_from_slice(&u16::try_from(id.len()).unwrap_or(u16::MAX).to_be_bytes());
        out.extend_from_slice(id.as_bytes());
        out.extend_from_slice(&pin.version.get().to_be_bytes());
        let manifest = manifest.to_bytes();
        put_count(&mut out, manifest.len());
        out.extend_from_slice(&manifest);
    }
    out
}

fn put_count(out: &mut Vec<u8>, n: usize) {
    // A payload is bounded by the journal's 16 MiB body limit.
    out.extend_from_slice(&u32::try_from(n).unwrap_or(u32::MAX).to_be_bytes());
}

/// The group the bytes record. `None` for anything [`encode`] would not write.
fn decode(bytes: &[u8]) -> Option<Group> {
    let mut r = Reader(bytes);
    let combination = match r.array::<1>()? {
        [1] => Combination::Ordered,
        [2] => Combination::Compatible,
        _ => return None,
    };
    let n = r.count().filter(|n| *n <= MAX_GROUP_MEMBERS)?;
    let members = (0..n).map(|_| r.member()).collect::<Option<Vec<_>>>()?;
    let members = members
        .iter()
        .map(|(transaction, version, manifest)| Member {
            transaction,
            version: *version,
            manifest,
        });
    let group = Group::of_members(combination, members.collect()).ok()?;
    // Also refuses trailing bytes and unsorted members of a Compatible group.
    (encode(&group) == bytes).then_some(group)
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
    fn count(&mut self) -> Option<usize> {
        usize::try_from(u32::from_be_bytes(self.array()?)).ok()
    }
    fn member(&mut self) -> Option<(TransactionId, Version, Manifest)> {
        let len = usize::from(u16::from_be_bytes(self.array()?));
        let id = std::str::from_utf8(self.take(len)?).ok()?;
        let version = Version::new(u64::from_be_bytes(self.array()?))?;
        let len = self.count()?;
        let manifest = Manifest::from_bytes(self.take(len)?).ok()?;
        Some((TransactionId::new(id).ok()?, version, manifest))
    }
}
