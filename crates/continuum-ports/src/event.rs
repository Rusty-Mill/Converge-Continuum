//! Event API: durable, versioned state-transition events with cursor replay.

use crate::{
    AuthContext, ContractVersion, ExpectedVersion, IdempotencyKey, PortError, RepositoryId, Version,
};

name!(
    /// Name of a stream within one repository.
    StreamName,
    crate::common::MAX_NAME_BYTES
);
name!(
    /// Event type, for example `change.published`.
    EventKind,
    crate::common::MAX_NAME_BYTES
);

/// Largest accepted payload, in bytes.
pub const MAX_PAYLOAD: usize = 1024 * 1024;
/// Most events one read returns.
pub const MAX_READ: usize = 1024;

/// One ordered stream of events. Streams exist implicitly; an unwritten one is empty.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Stream {
    pub repository: RepositoryId,
    pub name: StreamName,
}

/// A versioned envelope; `payload` is opaque to the port and decoded by `kind` and `schema`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    kind: EventKind,
    schema: u16,
    payload: Vec<u8>,
}

impl Event {
    pub fn new(kind: EventKind, schema: u16, payload: Vec<u8>) -> Result<Self, PortError> {
        if payload.len() > MAX_PAYLOAD {
            return Err(PortError::Invalid(format!(
                "Event: payload over {MAX_PAYLOAD} bytes"
            )));
        }
        Ok(Self {
            kind,
            schema,
            payload,
        })
    }
    pub fn kind(&self) -> &EventKind {
        &self.kind
    }
    pub fn schema(&self) -> u16 {
        self.schema
    }
    pub fn payload(&self) -> &[u8] {
        &self.payload
    }
}

/// An event at its position; positions are 1, 2, 3, ... with no gaps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recorded {
    pub position: Version,
    pub event: Event,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Appended {
    pub position: Version,
    pub replayed: bool,
}

/// Events strictly after the cursor, contiguous, oldest first, and the stream head.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventPage {
    pub events: Vec<Recorded>,
    /// The latest position; `None` for an empty stream. Caught up when the last
    /// event (or the cursor) equals it.
    pub head: Option<Version>,
}

pub trait EventPort {
    fn contract(&self) -> ContractVersion;

    /// Append `event` as the next position. Needs `AppendEvents`. `expected` is the
    /// head the caller saw (`Absent` for an empty stream). Checked in order:
    /// authorization, key (a replay returns the first position), then `expected`.
    fn append(
        &self,
        auth: &AuthContext,
        key: &IdempotencyKey,
        stream: &Stream,
        event: &Event,
        expected: ExpectedVersion,
    ) -> Result<Appended, PortError>;

    /// Up to `limit` (1 to [`MAX_READ`]) events after `after` (`None`: from the start).
    /// Needs `ReadEvents`. A cursor past the head is `Invalid`; one before the oldest
    /// retained event is `CursorExpired`.
    fn read(
        &self,
        auth: &AuthContext,
        stream: &Stream,
        after: Option<Version>,
        limit: usize,
    ) -> Result<EventPage, PortError>;
}
