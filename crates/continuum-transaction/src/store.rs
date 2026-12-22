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

const STREAM_PREFIX: &str = "tx/";
const STREAM_DOMAIN: &[u8] = b"converge.continuum/transaction-stream\0";
const KEY_DOMAIN: &[u8] = b"converge.continuum/transaction-define-key\0";

/// The journal stream of transaction `id` in `repository`: `tx/` and a SHA-256 of
/// both, since repository names may be longer than a stream name allows.
pub fn stream_of(repository: &RepositoryId, id: &TransactionId) -> Result<StreamId, InvalidName> {
    let mut bytes = Vec::new();
    wire::put_text(&mut bytes, repository.as_str());
    wire::put_text(&mut bytes, id.as_str());
    let name = format!(
        "{STREAM_PREFIX}{}",
        wire::hex(&wire::sha256(STREAM_DOMAIN, &bytes))
    );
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
    /// Set when the read model may be behind a committed event; only a reopen clears it.
    stale: bool,
}

impl State {
    /// Apply every journal event after the cursor to the read model.
    ///
    /// Events are read first and folded only after the replay succeeds. Any
    /// failure, read or fold, marks the model stale: every later call fails
    /// until a reopen, so no check runs against a model behind the journal.
    fn catch_up(&mut self) -> Result<(), ReplayError<(u64, Malformed)>> {
        let mut pending = Vec::new();
        let replayed = self.journal.replay(self.cursor, |event| {
            pending.push(event.clone());
            Ok::<(), (u64, Malformed)>(())
        });
        let cursor = match replayed {
            Ok(cursor) => cursor,
            Err(e) => {
                // Committed events may be unread: refuse further use until a
                // reopen rather than check new writes against a partial model.
                self.stale = true;
                return Err(e);
            }
        };
        for event in &pending {
            if let Err(e) = apply(&mut self.histories, event) {
                self.stale = true;
                return Err(ReplayError::Apply(e));
            }
        }
        self.cursor = cursor;
        Ok(())
    }

    fn usable(&self) -> Result<(), PortError> {
        if self.stale {
            return Err(unavailable(
                Applied::No,
                "transaction read model is stale; reopen the store",
            ));
        }
        Ok(())
    }
}

/// Fold one journal event into the read model. Events of other kinds on other
/// streams belong to other domains and are skipped; a `tx/` stream holds only
/// transaction versions, so anything else there is corruption.
fn apply(histories: &mut Histories, event: &RecordedEvent) -> Result<(), (u64, Malformed)> {
    let corrupt = |why| (event.seq, Malformed(why));
    if event.kind.as_str() != EVENT_KIND {
        if event.stream.as_str().starts_with(STREAM_PREFIX) {
            return Err(corrupt("foreign event on a transaction stream"));
        }
        return Ok(());
    }
    let recorded = recorded(event)
        .ok_or_else(|| corrupt("foreign event"))?
        .map_err(|m| (event.seq, m))?;
    let history = histories
        .entry((recorded.repository.clone(), recorded.id.clone()))
        .or_default();
    if event.version != history.len() as u64 + 1 {
        return Err(corrupt("transaction versions out of order"));
    }
    history.push(recorded);
    Ok(())
}

/// Read one journal event as a transaction version, for read-only projections.
/// `None` for an event of another kind. The version's place in its history is not
/// checked here; [`Transactions::open`] checks it.
pub fn recorded(event: &RecordedEvent) -> Option<Result<TransactionVersion, Malformed>> {
    (event.kind.as_str() == EVENT_KIND).then(|| decode_event(event))
}

fn decode_event(event: &RecordedEvent) -> Result<TransactionVersion, Malformed> {
    if event.schema != EVENT_SCHEMA {
        return Err(Malformed("unsupported event schema"));
    }
    let (id, actor, manifest) = decode_payload(&event.payload)?;
    let repository = manifest.target().repository.clone();
    let stream = stream_of(&repository, &id).map_err(|_| Malformed("stream name"))?;
    if event.stream != stream {
        return Err(Malformed("event is on another transaction's stream"));
    }
    Ok(TransactionVersion {
        repository,
        id,
        version: Version::new(event.version).ok_or(Malformed("version zero"))?,
        digest: manifest.digest(),
        manifest,
        actor,
        seq: event.seq,
    })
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

/// Evidence bindings are stated by the caller, so the store refuses the one
/// misuse it can see: an evidence object that an earlier version of this
/// transaction recorded for a different membership.
fn check_evidence(
    histories: &Histories,
    repository: &RepositoryId,
    id: &TransactionId,
    manifest: &Manifest,
) -> Result<(), PortError> {
    let Some(history) = histories.get(&(repository.clone(), id.clone())) else {
        return Ok(());
    };
    let current = manifest.membership().digest();
    for item in manifest.evidence() {
        let reused = history.iter().find(|v| {
            v.manifest.membership().digest() != current
                && v.manifest.evidence().any(|e| e.evidence == item.evidence)
        });
        if let Some(earlier) = reused {
            return Err(PortError::Invalid(format!(
                "evidence {} validated {} at {}, not this membership",
                item.evidence,
                earlier.manifest.membership().digest(),
                earlier.version
            )));
        }
    }
    Ok(())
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
            stale: false,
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
        self.state.lock().map_err(|_| {
            unavailable(
                Applied::No,
                "transaction state lock poisoned; reopen the store",
            )
        })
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
        state.usable()?;
        if state.journal.lookup(&command.key).is_none() {
            let actual = Version::new(state.journal.stream_version(&command.stream));
            expected.check(actual)?;
            self.check_references(auth, manifest)?;
            check_evidence(&state.histories, repository, id, manifest)?;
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
            // Nothing is written yet, so no lookup failure leaves an unknown outcome.
            let change = self.changes.change(auth, id).map_err(|e| match e {
                PortError::Unavailable { detail, .. } => unavailable(Applied::No, detail),
                other => other,
            })?;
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
        state.usable()?;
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
        auth.require(Permission::ReadChanges, repository)?;
        let state = self.lock()?;
        state.usable()?;
        state
            .histories
            .get(&(repository.clone(), id.clone()))
            .and_then(|h| h.last())
            .cloned()
            .ok_or_else(|| {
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
        state.usable()?;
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
