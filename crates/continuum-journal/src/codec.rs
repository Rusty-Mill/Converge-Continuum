//! Journal record encoding, envelope version 1. See `docs/journal-v1.md`.
//!
//! Big endian, no padding, every length bounded; decoding is strict and rejects
//! trailing bytes, so one record has exactly one encoding.

use crate::ids::{ArtifactId, CommandKey, Digest, EventKind, StreamId, sha256};
use std::fmt;

/// Envelope version written by this crate; older versions stay readable when added.
pub const ENVELOPE_VERSION: u16 = 1;
/// Largest record body, in bytes.
pub const MAX_BODY: usize = 16 * 1024 * 1024;
/// Most events in one commit.
pub const MAX_EVENTS: usize = 4096;
/// Most artifact references on one event.
pub const MAX_REFS: usize = 1024;

const FRAME_DOMAIN: &[u8] = b"converge.continuum/journal-frame\0";
const REQUEST_DOMAIN: &[u8] = b"converge.continuum/journal-request\0";
const HEADER_DOMAIN: &[u8] = b"converge.continuum/journal-header\0";
/// Frame header (body length and its check) and trailer (chained digest) sizes.
pub(crate) const HEADER: usize = 8;
pub(crate) const TRAILER: usize = 32;

/// Precondition on a stream's version before a commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExpectedVersion {
    /// No check. Use only for streams with a single writer.
    Any,
    /// The stream must have no events yet.
    NoStream,
    /// The stream's latest event must have exactly this version (1-based).
    Exact(u64),
}

impl ExpectedVersion {
    /// Whether a stream currently at `actual` (0 = no events) satisfies this.
    pub fn admits(self, actual: u64) -> bool {
        match self {
            Self::Any => true,
            Self::NoStream => actual == 0,
            Self::Exact(v) => v == actual && v > 0,
        }
    }
}

/// One event to append. `schema` versions the payload format of `kind`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewEvent {
    pub kind: EventKind,
    pub schema: u16,
    /// Artifacts this event references; each must be stored before the commit.
    pub artifacts: Vec<ArtifactId>,
    pub payload: Vec<u8>,
}

/// An idempotent command: append `events` to `stream` atomically, once per `key`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    pub key: CommandKey,
    pub stream: StreamId,
    pub expected: ExpectedVersion,
    pub events: Vec<NewEvent>,
}

/// A committed event as replay delivers it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedEvent {
    /// Journal-wide position: contiguous from 1, never reused.
    pub seq: u64,
    pub stream: StreamId,
    /// Position within `stream`: contiguous from 1.
    pub version: u64,
    /// Command that appended it.
    pub key: CommandKey,
    pub kind: EventKind,
    pub schema: u16,
    pub artifacts: Vec<ArtifactId>,
    pub payload: Vec<u8>,
}

/// One frame's content: a command placed at its journal and stream positions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Commit {
    pub first_seq: u64,
    /// Stream version before this commit (0 = new stream).
    pub base_version: u64,
    pub command: Command,
}

impl Commit {
    pub fn last_seq(&self) -> u64 {
        self.first_seq + self.command.events.len() as u64 - 1
    }

    pub fn events(&self) -> impl Iterator<Item = RecordedEvent> + '_ {
        let c = &self.command;
        c.events
            .iter()
            .zip(0u64..)
            .map(move |(e, i)| RecordedEvent {
                seq: self.first_seq + i,
                stream: c.stream.clone(),
                version: self.base_version + 1 + i,
                key: c.key.clone(),
                kind: e.kind.clone(),
                schema: e.schema,
                artifacts: e.artifacts.clone(),
                payload: e.payload.clone(),
            })
    }
}

/// Why bytes are not a valid record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Malformed(pub &'static str);

impl fmt::Display for Malformed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "malformed journal record: {}", self.0)
    }
}

/// Encoding of everything a retry must repeat exactly (the key excluded).
fn request_bytes(cmd: &Command) -> Vec<u8> {
    let mut out = Vec::new();
    put_name(&mut out, cmd.stream.as_str());
    let (tag, version) = match cmd.expected {
        ExpectedVersion::Any => (0u8, 0u64),
        ExpectedVersion::NoStream => (1, 0),
        ExpectedVersion::Exact(v) => (2, v),
    };
    out.push(tag);
    out.extend_from_slice(&version.to_be_bytes());
    out.extend_from_slice(&(cmd.events.len() as u32).to_be_bytes());
    for e in &cmd.events {
        put_name(&mut out, e.kind.as_str());
        out.extend_from_slice(&e.schema.to_be_bytes());
        out.extend_from_slice(&(e.artifacts.len() as u32).to_be_bytes());
        for a in &e.artifacts {
            out.extend_from_slice(&a.0);
        }
        out.extend_from_slice(&(e.payload.len() as u32).to_be_bytes());
        out.extend_from_slice(&e.payload);
    }
    out
}

/// Request fingerprint: a retry under the same key must match it.
pub(crate) fn fingerprint(cmd: &Command) -> Digest {
    sha256(REQUEST_DOMAIN, &[&request_bytes(cmd)])
}

fn put_name(out: &mut Vec<u8>, name: &str) {
    // Names are at most 128 bytes, so the length fits a u8.
    out.push(name.len() as u8);
    out.extend_from_slice(name.as_bytes());
}

/// Check bounds a command must meet before it is encoded.
pub(crate) fn check_bounds(cmd: &Command) -> Result<(), Malformed> {
    if cmd.expected == ExpectedVersion::Exact(0) {
        return Err(Malformed("expected version 0: use NoStream"));
    }
    if cmd.events.is_empty() {
        return Err(Malformed("a commit needs at least one event"));
    }
    if cmd.events.len() > MAX_EVENTS {
        return Err(Malformed("too many events"));
    }
    if cmd.events.iter().any(|e| e.artifacts.len() > MAX_REFS) {
        return Err(Malformed("too many artifact references"));
    }
    Ok(())
}

pub(crate) fn encode_body(commit: &Commit) -> Result<Vec<u8>, Malformed> {
    check_bounds(&commit.command)?;
    let mut out = Vec::new();
    out.extend_from_slice(&ENVELOPE_VERSION.to_be_bytes());
    out.extend_from_slice(&commit.first_seq.to_be_bytes());
    out.extend_from_slice(&commit.base_version.to_be_bytes());
    put_name(&mut out, commit.command.key.as_str());
    out.extend_from_slice(&request_bytes(&commit.command));
    if out.len() > MAX_BODY {
        return Err(Malformed("record too large"));
    }
    Ok(out)
}

/// Digest closing a frame: chains `prev` (zeros for the first frame) to `body`.
pub(crate) fn frame_digest(prev: &Digest, body: &[u8]) -> Digest {
    sha256(FRAME_DOMAIN, &[prev, body])
}

/// `len | check(len)`: lets a damaged length be told apart from a torn append.
pub(crate) fn header(body_len: u32) -> [u8; HEADER] {
    let len = body_len.to_be_bytes();
    let check = sha256(HEADER_DOMAIN, &[&len]);
    let mut out = [0u8; HEADER];
    out[..4].copy_from_slice(&len);
    out[4..].copy_from_slice(&check[..4]);
    out
}

/// Body length of a header whose check verifies.
pub(crate) fn parse_header(bytes: [u8; HEADER]) -> Option<u32> {
    let len = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    (header(len) == bytes).then_some(len)
}

/// `header | body | digest`.
pub(crate) fn frame(prev: &Digest, body: &[u8]) -> (Vec<u8>, Digest) {
    let digest = frame_digest(prev, body);
    let mut out = Vec::with_capacity(HEADER + body.len() + TRAILER);
    out.extend_from_slice(&header(body.len() as u32));
    out.extend_from_slice(body);
    out.extend_from_slice(&digest);
    (out, digest)
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], Malformed> {
        if self.0.len() < n {
            return Err(Malformed("truncated field"));
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], Malformed> {
        let mut out = [0u8; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }

    fn u8(&mut self) -> Result<u8, Malformed> {
        Ok(self.array::<1>()?[0])
    }
    fn u16(&mut self) -> Result<u16, Malformed> {
        Ok(u16::from_be_bytes(self.array()?))
    }
    fn u32(&mut self) -> Result<usize, Malformed> {
        Ok(u32::from_be_bytes(self.array()?) as usize)
    }
    fn u64(&mut self) -> Result<u64, Malformed> {
        Ok(u64::from_be_bytes(self.array()?))
    }

    fn name(&mut self) -> Result<String, Malformed> {
        let len = self.u8()? as usize;
        let bytes = self.take(len)?;
        String::from_utf8(bytes.to_vec()).map_err(|_| Malformed("name is not ASCII"))
    }

    fn count(&mut self, max: usize, what: &'static str) -> Result<usize, Malformed> {
        let n = self.u32()?;
        if n > max { Err(Malformed(what)) } else { Ok(n) }
    }
}

pub(crate) fn decode_body(body: &[u8]) -> Result<Commit, Malformed> {
    let mut r = Reader(body);
    if r.u16()? != ENVELOPE_VERSION {
        return Err(Malformed("unsupported envelope version"));
    }
    let first_seq = r.u64()?;
    let base_version = r.u64()?;
    let bad = |_| Malformed("invalid name");
    let key = CommandKey::new(r.name()?).map_err(bad)?;
    let stream = StreamId::new(r.name()?).map_err(bad)?;
    let expected = match (r.u8()?, r.u64()?) {
        (0, 0) => ExpectedVersion::Any,
        (1, 0) => ExpectedVersion::NoStream,
        (2, v) => ExpectedVersion::Exact(v),
        _ => return Err(Malformed("invalid expected version")),
    };
    let count = r.count(MAX_EVENTS, "too many events")?;
    let mut events = Vec::with_capacity(count);
    for _ in 0..count {
        let kind = EventKind::new(r.name()?).map_err(bad)?;
        let schema = r.u16()?;
        let refs = r.count(MAX_REFS, "too many artifact references")?;
        let artifacts = (0..refs)
            .map(|_| r.array().map(ArtifactId))
            .collect::<Result<_, _>>()?;
        let len = r.u32()?;
        let payload = r.take(len)?.to_vec();
        events.push(NewEvent {
            kind,
            schema,
            artifacts,
            payload,
        });
    }
    if !r.0.is_empty() {
        return Err(Malformed("trailing bytes"));
    }
    let command = Command {
        key,
        stream,
        expected,
        events,
    };
    check_bounds(&command)?;
    if first_seq == 0 || first_seq.checked_add(command.events.len() as u64).is_none() {
        return Err(Malformed("sequence out of range"));
    }
    if !expected.admits(base_version) {
        return Err(Malformed("base version violates the expected version"));
    }
    Ok(Commit {
        first_seq,
        base_version,
        command,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit() -> Commit {
        Commit {
            first_seq: 7,
            base_version: 2,
            command: Command {
                key: CommandKey::new("k-1").expect("key"),
                stream: StreamId::new("tx/1").expect("stream"),
                expected: ExpectedVersion::Exact(2),
                events: vec![NewEvent {
                    kind: EventKind::new("tx.revised").expect("kind"),
                    schema: 3,
                    artifacts: vec![ArtifactId::of(b"a")],
                    payload: b"payload".to_vec(),
                }],
            },
        }
    }

    #[test]
    fn body_round_trips_exactly() {
        let c = commit();
        let body = encode_body(&c).expect("encode");
        assert_eq!(decode_body(&body).expect("decode"), c);
    }

    #[test]
    fn decoding_rejects_trailing_and_truncated_bytes() {
        let mut body = encode_body(&commit()).expect("encode");
        body.push(0);
        assert_eq!(decode_body(&body), Err(Malformed("trailing bytes")));
        body.truncate(body.len() - 2);
        assert!(decode_body(&body).is_err());
    }

    #[test]
    fn decoding_rejects_unknown_envelope_version() {
        let mut body = encode_body(&commit()).expect("encode");
        body[1] = 9;
        assert_eq!(
            decode_body(&body),
            Err(Malformed("unsupported envelope version"))
        );
    }

    #[test]
    fn fingerprint_ignores_key_but_binds_request() {
        let a = commit().command;
        let mut b = a.clone();
        b.key = CommandKey::new("other").expect("key");
        assert_eq!(fingerprint(&a), fingerprint(&b));
        b.events[0].payload.push(1);
        assert_ne!(fingerprint(&a), fingerprint(&b));
    }

    #[test]
    fn header_check_detects_a_changed_length() {
        let h = header(300);
        assert_eq!(parse_header(h), Some(300));
        let mut bad = h;
        bad[3] ^= 1;
        assert_eq!(parse_header(bad), None);
        assert_eq!(parse_header([0; HEADER]), None);
    }

    #[test]
    fn expected_version_admits() {
        assert!(ExpectedVersion::Any.admits(5));
        assert!(ExpectedVersion::NoStream.admits(0));
        assert!(!ExpectedVersion::NoStream.admits(1));
        assert!(ExpectedVersion::Exact(3).admits(3));
        assert!(!ExpectedVersion::Exact(3).admits(2));
        assert!(!ExpectedVersion::Exact(0).admits(0));
    }
}
