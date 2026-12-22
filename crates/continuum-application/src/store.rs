//! Finalized applications in the shared journal, once per identity.
//!
//! One `application.recorded` event per application, on the stream its
//! [`ApplicationId`] names. The store borrows the journal for each call, so the
//! one journal writer records them beside every other projection.

use continuum_journal::{
    Command, CommandKey, Cursor, EventKind, ExpectedVersion, Journal, JournalError, NewEvent,
    RecordedEvent, ReplayError, StreamId,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fmt;

use crate::codec::{decode, encode};
use crate::{Application, ApplicationId};

/// Journal event kind of a finalized application.
pub const EVENT_KIND: &str = "application.recorded";
/// Payload schema of [`EVENT_KIND`].
pub const EVENT_SCHEMA: u16 = 1;

const KEY_DOMAIN: &[u8] = b"converge.continuum/application-record\0";

/// Why an application was not recorded or the records could not be read.
#[derive(Debug)]
pub enum StoreError {
    /// This attempt is already recorded with another outcome. An attempt ends once.
    OutcomeConflict(ApplicationId),
    /// The attempt retries one that is not recorded, or that it cannot follow.
    UnrecordedRetry(ApplicationId),
    Journal(JournalError),
    /// A journal name could not be formed (never for a valid application).
    Invalid(&'static str),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutcomeConflict(id) => {
                write!(
                    f,
                    "application store: {id} is recorded with another outcome"
                )
            }
            Self::UnrecordedRetry(id) => {
                write!(f, "application store: {id} retries no recorded attempt")
            }
            Self::Journal(e) => write!(f, "application store: {e}"),
            Self::Invalid(what) => write!(f, "application store: invalid {what}"),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Journal(e) => Some(e),
            _ => None,
        }
    }
}

impl From<JournalError> for StoreError {
    fn from(e: JournalError) -> Self {
        Self::Journal(e)
    }
}

/// An application and the journal event that records it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recorded {
    pub application: Application,
    pub seq: u64,
}

/// Every recorded application, rebuilt from the journal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Applications {
    cursor: Cursor,
    records: BTreeMap<ApplicationId, Recorded>,
    rejected: Vec<u64>,
}

impl Applications {
    pub fn load(journal: &Journal) -> Result<Self, StoreError> {
        let mut store = Self {
            cursor: Cursor::START,
            records: BTreeMap::new(),
            rejected: Vec::new(),
        };
        store.sync(journal)?;
        Ok(store)
    }

    /// Durably record `application`, whatever its outcome, and return the
    /// sequence number of its event. Recording it again writes nothing. A retry
    /// is refused until the attempt it retries is recorded.
    pub fn record(
        &mut self,
        journal: &mut Journal,
        application: &Application,
    ) -> Result<u64, StoreError> {
        self.sync(journal)?;
        let id = application.id();
        if let Some(known) = self.records.get(id) {
            return match known.application == *application {
                true => Ok(known.seq),
                false => Err(StoreError::OutcomeConflict(id.clone())),
            };
        }
        if !self.follows(application) {
            return Err(StoreError::UnrecordedRetry(id.clone()));
        }
        let stream = stream_of(id)?;
        let payload = encode(application);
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

    pub fn get(&self, id: &ApplicationId) -> Option<&Recorded> {
        self.records.get(id)
    }

    /// Every recorded application, by identity.
    pub fn iter(&self) -> impl Iterator<Item = &Recorded> {
        self.records.values()
    }

    /// Journal sequence numbers of `application.recorded` events refused on replay.
    pub fn rejected(&self) -> &[u64] {
        &self.rejected
    }

    fn follows(&self, application: &Application) -> bool {
        application.retry_of().is_none_or(|previous| {
            self.records
                .get(previous)
                .is_some_and(|p| application.retries(&p.application))
        })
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
        for (seq, application) in fresh {
            self.admit(seq, application);
        }
        Ok(())
    }

    /// The first valid record of an identity stands; anything else is refused.
    fn admit(&mut self, seq: u64, application: Option<Application>) {
        let admitted = application
            .filter(|a| !self.records.contains_key(a.id()))
            .filter(|a| self.follows(a));
        match admitted {
            Some(application) => {
                let id = application.id().clone();
                self.records.insert(id, Recorded { application, seq });
            }
            None => self.rejected.push(seq),
        }
    }
}

/// A well-formed application of this schema, on the stream its inputs hash to.
fn read(event: &RecordedEvent) -> Option<Application> {
    if event.schema != EVENT_SCHEMA || !event.artifacts.is_empty() {
        return None;
    }
    decode(&event.payload).filter(|a| stream_of(a.id()).is_ok_and(|s| s == event.stream))
}

/// `application/<64 hex>`: one stream per identity.
fn stream_of(id: &ApplicationId) -> Result<StreamId, StoreError> {
    StreamId::new(format!("application/{}", hex(id.digest())))
        .map_err(|_| StoreError::Invalid("stream"))
}

fn command_key(payload: &[u8]) -> Result<CommandKey, StoreError> {
    let digest = Sha256::new()
        .chain_update(KEY_DOMAIN)
        .chain_update(payload)
        .finalize();
    CommandKey::new(format!("ap1:{}", hex(&digest))).map_err(|_| StoreError::Invalid("command key"))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
