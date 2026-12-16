//! The journal behind the `continuum_ports::EventPort` contract.
//!
//! Adds what the journal leaves to its caller: authorization against an
//! `AuthContext`, keys scoped per principal, port streams named per repository,
//! and the shared `PortError`. See `docs/journal-v1.md`.

use crate::{
    Command, CommandKey, EventKind, ExpectedVersion, Journal, JournalError, NewEvent,
    RecordedEvent, StreamId, ids::hex, ids::sha256,
};
use continuum_ports::{
    Appended, Applied, AuthContext, CONTRACT, ContractVersion, Event, EventPage, EventPort,
    IdempotencyKey, MAX_READ, Permission, PortError, Recorded, Stream, Version,
};
use std::sync::{Mutex, MutexGuard};

const STREAM_DOMAIN: &[u8] = b"converge.continuum/port-event-stream\0";
const KEY_DOMAIN: &[u8] = b"converge.continuum/port-event-key\0";
/// Journal event kind of every port event; the port kind travels in the envelope.
const PORT_KIND: &str = "port.event";
/// Envelope layout version, the first two payload bytes.
const ENVELOPE: u16 = 1;

/// `EventPort` over one [`Journal`]. Appends are serialized; every port stream is
/// one journal stream, so positions are that stream's versions.
#[derive(Debug)]
pub struct JournalEventPort {
    journal: Mutex<Journal>,
}

impl JournalEventPort {
    pub fn new(journal: Journal) -> Self {
        Self {
            journal: Mutex::new(journal),
        }
    }

    /// Give the journal back, for example to verify or replay it directly.
    pub fn into_inner(self) -> Result<Journal, PortError> {
        self.journal
            .into_inner()
            .map_err(|_| unavailable(Applied::No, "journal lock poisoned".into()))
    }

    fn lock(&self) -> Result<MutexGuard<'_, Journal>, PortError> {
        self.journal
            .lock()
            .map_err(|_| unavailable(Applied::No, "journal lock poisoned".into()))
    }
}

fn unavailable(applied: Applied, detail: String) -> PortError {
    PortError::Unavailable { applied, detail }
}

fn length_prefixed(parts: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for part in parts {
        out.extend_from_slice(&(part.len() as u32).to_be_bytes());
        out.extend_from_slice(part);
    }
    out
}

/// Journal stream of a port stream: `ev1:` and SHA-256 of repository and name.
pub(crate) fn journal_stream(stream: &Stream) -> Result<StreamId, PortError> {
    let parts = [
        stream.repository.as_str().as_bytes(),
        stream.name.as_str().as_bytes(),
    ];
    let digest = sha256(STREAM_DOMAIN, &[&length_prefixed(&parts)]);
    StreamId::new(format!("ev1:{}", hex(&digest)))
        .map_err(|e| unavailable(Applied::No, e.to_string()))
}

/// Journal key of a port key: `pk1:` and SHA-256 of principal and key, so two
/// principals using the same key never share a binding.
pub(crate) fn journal_key(
    auth: &AuthContext,
    key: &IdempotencyKey,
) -> Result<CommandKey, PortError> {
    let parts = [
        auth.principal().as_str().as_bytes(),
        key.as_str().as_bytes(),
    ];
    let digest = sha256(KEY_DOMAIN, &[&length_prefixed(&parts)]);
    CommandKey::new(format!("pk1:{}", hex(&digest)))
        .map_err(|e| unavailable(Applied::No, e.to_string()))
}

/// Payload: envelope version, then repository, stream name, kind and the port
/// payload, each length-prefixed. Names are kept in full so the journal stays
/// readable without the port and a read can check it got the stream it asked for.
fn encode(stream: &Stream, event: &Event) -> Vec<u8> {
    let mut out = ENVELOPE.to_be_bytes().to_vec();
    out.extend(length_prefixed(&[
        stream.repository.as_str().as_bytes(),
        stream.name.as_str().as_bytes(),
        event.kind().as_str().as_bytes(),
        event.payload(),
    ]));
    out
}

fn decode(stream: &Stream, recorded: &RecordedEvent) -> Result<Recorded, PortError> {
    let corrupt = |what: &str| {
        unavailable(
            Applied::No,
            format!("journal event {}: {what}", recorded.seq),
        )
    };
    if recorded.kind.as_str() != PORT_KIND {
        return Err(corrupt("not a port event"));
    }
    let bytes = recorded.payload.as_slice();
    let (version, mut rest) = bytes
        .split_at_checked(2)
        .ok_or_else(|| corrupt("short envelope"))?;
    if version != ENVELOPE.to_be_bytes() {
        return Err(corrupt("unknown envelope version"));
    }
    let mut fields = Vec::with_capacity(4);
    for _ in 0..4 {
        let (len, tail) = rest
            .split_at_checked(4)
            .ok_or_else(|| corrupt("short field"))?;
        let len = u32::from_be_bytes([len[0], len[1], len[2], len[3]]) as usize;
        let (field, tail) = tail
            .split_at_checked(len)
            .ok_or_else(|| corrupt("short field"))?;
        fields.push(field);
        rest = tail;
    }
    if !rest.is_empty() {
        return Err(corrupt("trailing bytes"));
    }
    if fields[0] != stream.repository.as_str().as_bytes()
        || fields[1] != stream.name.as_str().as_bytes()
    {
        return Err(corrupt("belongs to another stream"));
    }
    let kind = std::str::from_utf8(fields[2]).map_err(|_| corrupt("kind is not UTF-8"))?;
    let kind = continuum_ports::EventKind::new(kind)?;
    let event = Event::new(kind, recorded.schema, fields[3].to_vec())?;
    let position = Version::new(recorded.version).ok_or_else(|| corrupt("version 0"))?;
    Ok(Recorded { position, event })
}

fn append_error(
    error: JournalError,
    key: &IdempotencyKey,
    expected: continuum_ports::ExpectedVersion,
) -> PortError {
    match error {
        JournalError::Invalid(m) => PortError::Invalid(m.to_string()),
        JournalError::KeyConflict { .. } => PortError::IdempotencyConflict(key.clone()),
        JournalError::VersionConflict { actual, .. } => PortError::VersionConflict {
            expected,
            actual: Version::new(actual),
        },
        // Refused before anything was written.
        e @ (JournalError::Poisoned | JournalError::Locked { .. }) => {
            unavailable(Applied::No, e.to_string())
        }
        // A write or sync may have failed part-way: reconcile before a new key.
        e => unavailable(Applied::Unknown, e.to_string()),
    }
}

impl EventPort for JournalEventPort {
    fn contract(&self) -> ContractVersion {
        CONTRACT
    }

    fn append(
        &self,
        auth: &AuthContext,
        key: &IdempotencyKey,
        stream: &Stream,
        event: &Event,
        expected: continuum_ports::ExpectedVersion,
    ) -> Result<Appended, PortError> {
        auth.require(Permission::AppendEvents, &stream.repository)?;
        let command = Command {
            key: journal_key(auth, key)?,
            stream: journal_stream(stream)?,
            expected: match expected {
                continuum_ports::ExpectedVersion::Absent => ExpectedVersion::NoStream,
                continuum_ports::ExpectedVersion::Exactly(v) => ExpectedVersion::Exact(v.get()),
            },
            events: vec![NewEvent {
                kind: EventKind::new(PORT_KIND)
                    .map_err(|e| unavailable(Applied::No, e.to_string()))?,
                schema: event.schema(),
                artifacts: Vec::new(),
                payload: encode(stream, event),
            }],
        };
        let receipt = self
            .lock()?
            .append(command)
            .map_err(|e| append_error(e, key, expected))?;
        let position = Version::new(receipt.version)
            .ok_or_else(|| unavailable(Applied::Unknown, "journal returned version 0".into()))?;
        Ok(Appended {
            position,
            replayed: receipt.outcome == crate::Outcome::Replayed,
        })
    }

    fn read(
        &self,
        auth: &AuthContext,
        stream: &Stream,
        after: Option<Version>,
        limit: usize,
    ) -> Result<EventPage, PortError> {
        auth.require(Permission::ReadEvents, &stream.repository)?;
        if !(1..=MAX_READ).contains(&limit) {
            return Err(PortError::Invalid(format!("limit must be 1 to {MAX_READ}")));
        }
        let id = journal_stream(stream)?;
        let journal = self.lock()?;
        let head = Version::new(journal.stream_version(&id));
        let after = after.map_or(0, Version::get);
        if after > head.map_or(0, Version::get) {
            return Err(PortError::Invalid("cursor is past the stream head".into()));
        }
        // No retention exists yet, so every position is retained and
        // `CursorExpired` cannot arise.
        let events = journal
            .read_stream(&id, after, limit)
            .map_err(|e| unavailable(Applied::No, e.to_string()))?
            .iter()
            .map(|r| decode(stream, r))
            .collect::<Result<_, _>>()?;
        Ok(EventPage { events, head })
    }
}
