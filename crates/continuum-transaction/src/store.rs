//! Transaction versions persisted as events in the shared journal.
//!
//! Each version is one event on the transaction's own stream, so the journal's
//! per-stream version is the transaction version and its expected-version check
//! is the race guard. The read model is rebuilt from the journal on open.

use continuum_journal::{
    CommandKey, Cursor, EventKind, ExpectedVersion as JournalExpected, InvalidName, Journal,
    JournalError, NewEvent, Outcome, RecordedEvent, Recovery, ReplayError, StreamId,
};
use continuum_ports::{
    Applied, AuthContext, ChangePort, ExpectedVersion, IdempotencyKey, Permission, PortError,
    Principal, RepositoryId, Subject, TransactionId, Version,
};
use std::{
    collections::BTreeMap,
    fmt,
    path::PathBuf,
    sync::{Mutex, MutexGuard},
};

use crate::{
    Manifest, ManifestDigest,
    wire::{self, Malformed, Reader},
};

/// Journal event kind of one defined transaction version.
pub const EVENT_KIND: &str = "transaction.version-defined";
/// Payload schema of [`EVENT_KIND`].
pub const EVENT_SCHEMA: u16 = 1;

const STREAM_DOMAIN: &[u8] = b"converge.continuum/transaction-stream\0";
const KEY_DOMAIN: &[u8] = b"converge.continuum/transaction-define-key\0";

/// The journal stream of transaction `id` in `repository`: `tx/` and a SHA-256 of
/// both, since repository names may be longer than a stream name allows.
pub fn stream_of(repository: &RepositoryId, id: &TransactionId) -> Result<StreamId, InvalidName> {
    let mut bytes = Vec::new();
    wire::put_text(&mut bytes, repository.as_str());
    wire::put_text(&mut bytes, id.as_str());
    let name = format!("tx/{}", wire::hex(&wire::sha256(STREAM_DOMAIN, &bytes)));
    StreamId::new(name)
}

/// One immutable transaction version as recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransactionVersion {
    pub repository: RepositoryId,
    pub id: TransactionId,
    pub version: Version,
    pub manifest: Manifest,
    pub digest: ManifestDigest,
    /// The principal that defined this version.
    pub actor: Principal,
    /// Journal position of the event that recorded it.
    pub seq: u64,
}

/// A successful define.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Defined {
    pub version: Version,
    pub digest: ManifestDigest,
    /// `true` when this call retried an earlier command with the same key.
    pub replayed: bool,
}

/// Why [`Transactions::open`] failed.
#[derive(Debug)]
pub enum OpenError {
    Journal(JournalError),
    /// A recorded transaction event does not decode or breaks version order.
    Corrupt {
        seq: u64,
        reason: Malformed,
    },
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Journal(e) => write!(f, "transactions: {e}"),
            Self::Corrupt { seq, reason } => {
                write!(f, "transactions: event {seq} is corrupt: {}", reason.0)
            }
        }
    }
}

impl std::error::Error for OpenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Journal(e) => Some(e),
            Self::Corrupt { .. } => None,
        }
    }
}

type Histories = BTreeMap<(RepositoryId, TransactionId), Vec<TransactionVersion>>;

struct State {
    journal: Journal,
    cursor: Cursor,
    histories: Histories,
}

impl State {
    /// Apply every journal event after the cursor to the read model.
    fn catch_up(&mut self) -> Result<(), ReplayError<(u64, Malformed)>> {
        let histories = &mut self.histories;
        self.cursor = self
            .journal
            .replay(self.cursor, |event| apply(histories, event))?;
        Ok(())
    }

    fn latest(&self, repository: &RepositoryId, id: &TransactionId) -> Option<Version> {
        self.histories
            .get(&(repository.clone(), id.clone()))
            .and_then(|h| h.last())
            .map(|v| v.version)
    }
}

/// Fold one journal event into the read model. Events of other kinds belong to
/// other domains and are skipped; a transaction stream holds only this kind.
fn apply(histories: &mut Histories, event: &RecordedEvent) -> Result<(), (u64, Malformed)> {
    if event.kind.as_str() != EVENT_KIND {
        return Ok(());
    }
    let corrupt = |why| (event.seq, Malformed(why));
    if event.schema != EVENT_SCHEMA {
        return Err(corrupt("unsupported event schema"));
    }
    let (id, actor, manifest) = decode_payload(&event.payload).map_err(|m| (event.seq, m))?;
    let repository = manifest.target().repository.clone();
    let stream = stream_of(&repository, &id).map_err(|_| corrupt("stream name"))?;
    if event.stream != stream {
        return Err(corrupt("event is on another transaction's stream"));
    }
    let history = histories
        .entry((repository.clone(), id.clone()))
        .or_default();
    let version = Version::new(event.version).ok_or_else(|| corrupt("version zero"))?;
    if event.version != history.len() as u64 + 1 {
        return Err(corrupt("transaction versions out of order"));
    }
    history.push(TransactionVersion {
        repository,
        id,
        version,
        digest: manifest.digest(),
        manifest,
        actor,
        seq: event.seq,
    });
    Ok(())
}

fn encode_payload(id: &TransactionId, actor: &Principal, manifest: &Manifest) -> Vec<u8> {
    let mut out = Vec::new();
    wire::put_text(&mut out, id.as_str());
    wire::put_text(&mut out, actor.as_str());
    out.extend_from_slice(&manifest.to_bytes());
    out
}

fn decode_payload(bytes: &[u8]) -> Result<(TransactionId, Principal, Manifest), Malformed> {
    let mut r = Reader::new(bytes);
    let id = TransactionId::new(r.text()?).map_err(|_| Malformed("transaction id"))?;
    let actor = Principal::new(r.text()?).map_err(|_| Malformed("actor"))?;
    let manifest = Manifest::from_bytes(r.rest()).map_err(|_| Malformed("manifest"))?;
    Ok((id, actor, manifest))
}

/// The journal key for a define: SHA-256 of the principal and its key, so two
/// principals never share a binding. 67 visible ASCII bytes.
fn journal_key(auth: &AuthContext, key: &IdempotencyKey) -> Result<CommandKey, InvalidName> {
    let mut bytes = Vec::new();
    wire::put_text(&mut bytes, auth.principal().as_str());
    wire::put_text(&mut bytes, key.as_str());
    let name = format!("t1:{}", wire::hex(&wire::sha256(KEY_DOMAIN, &bytes)));
    CommandKey::new(name)
}

fn unavailable(applied: Applied, detail: impl Into<String>) -> PortError {
    PortError::Unavailable {
        applied,
        detail: detail.into(),
    }
}

/// A name this crate derives failed validation: nothing was written.
fn internal(e: InvalidName) -> PortError {
    unavailable(Applied::No, e.to_string())
}

fn append_error(error: JournalError, key: &IdempotencyKey, expected: ExpectedVersion) -> PortError {
    match error {
        JournalError::KeyConflict { .. } => PortError::IdempotencyConflict(key.clone()),
        JournalError::VersionConflict { actual, .. } => PortError::VersionConflict {
            expected,
            actual: Version::new(actual),
        },
        JournalError::Invalid(m) => PortError::Invalid(m.to_string()),
        JournalError::Poisoned => unavailable(Applied::No, error.to_string()),
        other => unavailable(Applied::Unknown, other.to_string()),
    }
}

/// Versioned transaction definitions over the shared journal.
///
/// Every version is immutable and found again by number. A define writes the
/// next version only over the one the caller expected. Member and required
/// changes are read through the Change port with the caller's own grants, so a
/// change the caller cannot see is `NotFound`, as if absent.
pub struct Transactions<C> {
    changes: C,
    state: Mutex<State>,
}

impl<C: ChangePort> Transactions<C> {
    /// Open (or create) the journal at `root` and rebuild the read model from it.
    pub fn open(root: impl Into<PathBuf>, changes: C) -> Result<(Self, Recovery), OpenError> {
        let (journal, recovery) = Journal::open(root).map_err(OpenError::Journal)?;
        let mut state = State {
            journal,
            cursor: Cursor::START,
            histories: BTreeMap::new(),
        };
        state.catch_up().map_err(|e| match e {
            ReplayError::Journal(e) => OpenError::Journal(e),
            ReplayError::Apply((seq, reason)) => OpenError::Corrupt { seq, reason },
        })?;
        let store = Self {
            changes,
            state: Mutex::new(state),
        };
        Ok((store, recovery))
    }

    fn lock(&self) -> Result<MutexGuard<'_, State>, PortError> {
        self.state
            .lock()
            .map_err(|_| unavailable(Applied::Unknown, "transaction state lock poisoned"))
    }

    /// Record `manifest` as the next version of `id` in its target repository.
    /// Needs `DefineTransactions` there, and `ReadChanges` to see the changes.
    ///
    /// Checked in order: authorization; the key (a retry of the same command
    /// returns its first result even after newer versions); `expected`; then
    /// every member and required change must be published, readable and in the
    /// target repository. A refused define records nothing and binds no key.
    pub fn define(
        &self,
        auth: &AuthContext,
        key: &IdempotencyKey,
        id: &TransactionId,
        manifest: &Manifest,
        expected: ExpectedVersion,
    ) -> Result<Defined, PortError> {
        let repository = &manifest.target().repository;
        auth.require(Permission::DefineTransactions, repository)?;
        let command = continuum_journal::Command {
            key: journal_key(auth, key).map_err(internal)?,
            stream: stream_of(repository, id).map_err(internal)?,
            expected: match expected {
                ExpectedVersion::Absent => JournalExpected::NoStream,
                ExpectedVersion::Exactly(v) => JournalExpected::Exact(v.get()),
            },
            events: vec![NewEvent {
                kind: EventKind::new(EVENT_KIND).map_err(internal)?,
                schema: EVENT_SCHEMA,
                artifacts: vec![],
                payload: encode_payload(id, auth.principal(), manifest),
            }],
        };
        let mut state = self.lock()?;
        if state.journal.lookup(&command.key).is_none() {
            expected.check(state.latest(repository, id))?;
            self.check_references(auth, manifest)?;
        }
        let receipt = state
            .journal
            .append(command)
            .map_err(|e| append_error(e, key, expected))?;
        state
            .catch_up()
            .map_err(|e| unavailable(Applied::Unknown, format!("read model: {e:?}")))?;
        let version = Version::new(receipt.version)
            .ok_or_else(|| unavailable(Applied::Unknown, "journal returned version zero"))?;
        Ok(Defined {
            version,
            digest: manifest.digest(),
            replayed: receipt.outcome == Outcome::Replayed,
        })
    }

    fn check_references(&self, auth: &AuthContext, manifest: &Manifest) -> Result<(), PortError> {
        let repository = &manifest.target().repository;
        for id in manifest.membership().references() {
            let change = self.changes.change(auth, id)?;
            if change.manifest().base().repository != repository.as_str() {
                return Err(PortError::Invalid(format!(
                    "change {id} targets another repository than {repository}"
                )));
            }
        }
        Ok(())
    }

    /// Every version of `id`, oldest first. Needs `ReadChanges`; unknown is `NotFound`.
    pub fn history(
        &self,
        auth: &AuthContext,
        repository: &RepositoryId,
        id: &TransactionId,
    ) -> Result<Vec<TransactionVersion>, PortError> {
        auth.require(Permission::ReadChanges, repository)?;
        let state = self.lock()?;
        state
            .histories
            .get(&(repository.clone(), id.clone()))
            .cloned()
            .ok_or_else(|| {
                PortError::NotFound(Subject::Transaction(repository.clone(), id.clone()))
            })
    }

    /// The latest version of `id`.
    pub fn latest(
        &self,
        auth: &AuthContext,
        repository: &RepositoryId,
        id: &TransactionId,
    ) -> Result<TransactionVersion, PortError> {
        let mut history = self.history(auth, repository, id)?;
        history.pop().ok_or_else(|| {
            PortError::NotFound(Subject::Transaction(repository.clone(), id.clone()))
        })
    }

    /// Exactly version `version` of `id`, as it was defined.
    pub fn version(
        &self,
        auth: &AuthContext,
        repository: &RepositoryId,
        id: &TransactionId,
        version: Version,
    ) -> Result<TransactionVersion, PortError> {
        auth.require(Permission::ReadChanges, repository)?;
        let state = self.lock()?;
        let index = usize::try_from(version.get() - 1).ok();
        state
            .histories
            .get(&(repository.clone(), id.clone()))
            .and_then(|h| index.and_then(|i| h.get(i)))
            .cloned()
            .ok_or_else(|| {
                PortError::NotFound(Subject::Transaction(repository.clone(), id.clone()))
            })
    }
}
