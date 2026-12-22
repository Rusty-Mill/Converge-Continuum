//! Durable evidence records in the shared journal, and exact reuse.
//!
//! One `validation.evidence` event per recorded run, on the stream named by
//! the run's [`ValidationKey`]. Every log is copied into the journal's
//! artifact store first and referenced by the event, so the journal refuses
//! the record unless every log is durable and verifies.

use continuum_journal::{
    ArtifactError, ArtifactId, ArtifactReader, Command, CommandKey, Cursor, EventKind,
    ExpectedVersion, Journal, JournalError, MAX_REFS, NewEvent, Receipt, RecordedEvent,
    ReplayError, StreamId,
};
use continuum_usage::{PeakKind, Reading, Unmeasured, Usage};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::fmt;
use std::io;
use std::num::NonZeroU64;

use crate::evidence::{Artifacts, CheckResult, Evidence, LogRef, Status, verify};
use crate::inputs::{Inputs, ValidationKey};

/// Journal event kind of a recorded run.
pub const EVIDENCE_KIND: &str = "validation.evidence";
/// Payload schema written for [`EVIDENCE_KIND`].
pub const EVIDENCE_SCHEMA: u16 = 2;
/// Still read and reused; it has no resource usage.
const SCHEMA_WITHOUT_USAGE: u16 = 1;

const RECORD_DOMAIN: &[u8] = b"converge.continuum/validation-record\0";

/// Why evidence was not recorded or could not be read back.
#[derive(Debug)]
pub enum StoreError {
    /// The run was cut short or canceled: it is evidence of nothing.
    Incomplete,
    /// A check's log is gone from the run's artifact directory.
    LogMissing {
        check: String,
    },
    /// A check's log does not hold the bytes the evidence names.
    LogCorrupt {
        check: String,
    },
    LogUnreadable {
        check: String,
        source: io::Error,
    },
    /// More distinct logs than one journal event may reference.
    TooManyLogs(usize),
    Journal(JournalError),
    Artifact(ArtifactError),
    /// A lock around the journal or the store was poisoned by a panic.
    Poisoned,
    /// A journal name could not be formed (never for valid keys).
    Invalid(&'static str),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Incomplete => f.write_str("evidence store: run is incomplete or canceled"),
            Self::LogMissing { check } => write!(f, "evidence store: log of {check} is missing"),
            Self::LogCorrupt { check } => write!(f, "evidence store: log of {check} is corrupt"),
            Self::LogUnreadable { check, source } => {
                write!(f, "evidence store: reading log of {check}: {source}")
            }
            Self::TooManyLogs(n) => write!(f, "evidence store: {n} logs exceed {MAX_REFS}"),
            Self::Journal(e) => write!(f, "evidence store: {e}"),
            Self::Artifact(e) => write!(f, "evidence store: {e:?}"),
            Self::Poisoned => f.write_str("evidence store: lock poisoned"),
            Self::Invalid(what) => write!(f, "evidence store: invalid {what}"),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::LogUnreadable { source, .. } => Some(source),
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

impl From<ArtifactError> for StoreError {
    fn from(e: ArtifactError) -> Self {
        Self::Artifact(e)
    }
}

/// One recorded run as the journal holds it. The inputs are kept as their
/// canonical encoding and are compared byte for byte before reuse.
#[derive(Clone, Debug)]
struct Record {
    inputs: Vec<u8>,
    results: Vec<(CheckResult, ArtifactId)>,
    runner: String,
    started_ms: u64,
    finished_ms: u64,
}

/// Where one recorded run stands in the journal, and what its checks reported.
#[derive(Clone, Copy, Debug)]
pub struct Recorded<'a> {
    pub key: &'a ValidationKey,
    /// Sequence number of its event.
    pub seq: u64,
    /// Payload schema of its event.
    pub schema: u16,
    record: &'a Record,
}

impl<'a> Recorded<'a> {
    /// The journal stream its event is on.
    pub fn stream(&self) -> String {
        stream_name(self.key)
    }

    /// Each check's result, in check order.
    pub fn results(&self) -> impl Iterator<Item = &'a CheckResult> + use<'a> {
        self.record.results.iter().map(|(result, _)| result)
    }
}

/// The evidence projection over a journal: every recorded run by key.
///
/// It borrows the journal for each call, like `continuum-authority`, so one
/// journal writer serves every projection. Each call first catches up.
#[derive(Debug)]
pub struct EvidenceStore {
    cursor: Cursor,
    records: BTreeMap<ValidationKey, Vec<Entry>>,
    /// Log SHA-256 to the journal artifact holding it, for [`JournalLogs`].
    logs: BTreeMap<[u8; 32], ArtifactId>,
    rejected: Vec<u64>,
}

impl EvidenceStore {
    /// Rebuild from the journal: on restart, only recorded runs exist.
    pub fn load(journal: &Journal) -> Result<Self, StoreError> {
        let mut store = Self {
            cursor: Cursor::START,
            records: BTreeMap::new(),
            logs: BTreeMap::new(),
            rejected: Vec::new(),
        };
        store.sync(journal)?;
        Ok(store)
    }

    /// Durably record complete evidence. Refused with [`StoreError::Incomplete`]
    /// if a check has no result or was canceled. Each log is read from `logs`,
    /// verified, and stored in the journal's artifacts before the event that
    /// references it is appended, so no record exists before its logs are
    /// durable. Recording the same evidence twice writes it once.
    pub fn record(
        &mut self,
        journal: &mut Journal,
        logs: &impl Artifacts,
        evidence: &Evidence,
    ) -> Result<Receipt, StoreError> {
        if !complete(evidence) {
            return Err(StoreError::Incomplete);
        }
        let mut results = Vec::with_capacity(evidence.results().len());
        for result in evidence.results() {
            let bytes = read_log(logs, result)?;
            let (id, _) = journal.artifacts().put(&bytes)?;
            results.push((result.clone(), id));
        }
        let artifacts: Vec<ArtifactId> = results
            .iter()
            .map(|(_, id)| *id)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if artifacts.len() > MAX_REFS {
            return Err(StoreError::TooManyLogs(artifacts.len()));
        }
        let record = Record {
            inputs: evidence.inputs().encode(),
            results,
            runner: evidence.runner().to_owned(),
            started_ms: evidence.started_ms(),
            finished_ms: evidence.finished_ms(),
        };
        let payload = encode(&record);
        let command = Command {
            key: command_key(&payload)?,
            stream: stream(&evidence.key())?,
            expected: ExpectedVersion::Any,
            events: vec![NewEvent {
                kind: kind()?,
                schema: EVIDENCE_SCHEMA,
                artifacts,
                payload,
            }],
        };
        let appended = journal.append(command);
        self.sync(journal)?;
        Ok(appended?)
    }

    /// The latest recorded evidence for exactly `inputs` that passed every
    /// check and whose logs are all present and intact in the journal, or
    /// `None`. A record whose encoded inputs differ in any byte is never used,
    /// whatever its key. Failed, missing-log and corrupt-log records are
    /// skipped, so they are run again rather than reused.
    pub fn reusable(
        &mut self,
        journal: &Journal,
        inputs: &Inputs,
    ) -> Result<Option<Evidence>, StoreError> {
        self.find(journal, inputs, Evidence::passed)
    }

    /// The latest complete, intact evidence for exactly `inputs`, passed or
    /// not: for reporting a run's outcome, such as a failed check. Never a
    /// basis for reuse or readiness; use [`Self::reusable`] and the gate.
    pub fn latest(
        &mut self,
        journal: &Journal,
        inputs: &Inputs,
    ) -> Result<Option<Evidence>, StoreError> {
        self.find(journal, inputs, |_| true)
    }

    fn find(
        &mut self,
        journal: &Journal,
        inputs: &Inputs,
        accept: impl Fn(&Evidence) -> bool,
    ) -> Result<Option<Evidence>, StoreError> {
        self.sync(journal)?;
        let encoded = inputs.encode();
        let Some(records) = self.records.get(&inputs.key()) else {
            return Ok(None);
        };
        let newest_first = records.iter().rev().map(|entry| &entry.record);
        for record in newest_first.filter(|r| r.inputs == encoded) {
            let evidence = Evidence {
                inputs: inputs.clone(),
                results: record.results.iter().map(|(r, _)| r.clone()).collect(),
                runner: record.runner.clone(),
                started_ms: record.started_ms,
                finished_ms: record.finished_ms,
            };
            if complete(&evidence) && accept(&evidence) && intact(journal, record)? {
                return Ok(Some(evidence));
            }
        }
        Ok(None)
    }

    /// How many runs are recorded under `key`, in any state.
    pub fn recorded(
        &mut self,
        journal: &Journal,
        key: &ValidationKey,
    ) -> Result<usize, StoreError> {
        self.sync(journal)?;
        Ok(self.records.get(key).map_or(0, Vec::len))
    }

    /// Every recorded run as of the last call that read the journal, in journal
    /// order, passed or not: for reporting only. Logs are not checked.
    pub fn runs(&self) -> Vec<Recorded<'_>> {
        let mut runs: Vec<Recorded<'_>> = self
            .records
            .iter()
            .flat_map(|(key, entries)| {
                entries.iter().map(move |entry| Recorded {
                    key,
                    seq: entry.seq,
                    schema: entry.schema,
                    record: &entry.record,
                })
            })
            .collect();
        runs.sort_unstable_by_key(|run| run.seq);
        runs
    }

    /// Journal sequence numbers of evidence events that could not be read.
    pub fn rejected(&self) -> &[u64] {
        &self.rejected
    }

    /// Recorded logs as the gate reads them, from the journal's artifacts. The
    /// view does not borrow the journal, so it can be passed to a call that
    /// writes it. Each read goes to disk and is verified; nothing is cached.
    pub fn logs(&self, journal: &Journal) -> JournalLogs<'_> {
        JournalLogs {
            artifacts: journal.artifacts().reader(),
            index: &self.logs,
        }
    }

    fn sync(&mut self, journal: &Journal) -> Result<(), StoreError> {
        let kind = kind()?;
        // Applied only once replay completes, so a failure changes nothing.
        let mut fresh: Vec<(u64, u16, Option<Admitted>)> = Vec::new();
        let cursor = journal
            .replay(self.cursor, |event: &RecordedEvent| {
                if event.kind == kind {
                    fresh.push((event.seq, event.schema, admit(event)));
                }
                Ok::<(), Infallible>(())
            })
            .map_err(|e| match e {
                ReplayError::Journal(e) => StoreError::Journal(e),
                ReplayError::Apply(never) => match never {},
            })?;
        for (seq, schema, admitted) in fresh {
            match admitted {
                Some((key, record)) => {
                    for (result, id) in &record.results {
                        self.logs.insert(result.log.sha256, *id);
                    }
                    let entry = Entry {
                        seq,
                        schema,
                        record,
                    };
                    self.records.entry(key).or_default().push(entry);
                }
                None => self.rejected.push(seq),
            }
        }
        self.cursor = cursor;
        Ok(())
    }
}

type Admitted = (ValidationKey, Record);

/// An admitted record and the event that holds it.
#[derive(Debug)]
struct Entry {
    seq: u64,
    schema: u16,
    record: Record,
}

/// A readable record of a known schema, on the stream of the key its inputs hash
/// to, whose event references every log it names. `None` otherwise.
fn admit(event: &RecordedEvent) -> Option<Admitted> {
    let record = decode(event.schema, &event.payload)?;
    let key = ValidationKey::of_encoding(&record.inputs);
    let on_stream = stream(&key).is_ok_and(|s| s == event.stream);
    let referenced = record
        .results
        .iter()
        .all(|(_, id)| event.artifacts.contains(id));
    (on_stream && referenced).then_some((key, record))
}

/// Gate reads of recorded logs, through the journal's verified artifacts.
#[derive(Clone, Debug)]
pub struct JournalLogs<'a> {
    artifacts: ArtifactReader,
    index: &'a BTreeMap<[u8; 32], ArtifactId>,
}

impl Artifacts for JournalLogs<'_> {
    fn read(&self, log: &LogRef) -> io::Result<Option<Vec<u8>>> {
        let Some(id) = self.index.get(&log.sha256) else {
            return Ok(None);
        };
        match self.artifacts.get(id) {
            Ok(bytes) => Ok(bytes),
            // Bytes that do not hash to their identity are not the log.
            Err(ArtifactError::Corrupt { .. }) => Ok(corrupt(log)),
            Err(ArtifactError::Io(e)) => Err(e.source),
        }
    }
}

/// A stand-in that can never verify as `log`, so the gate reports it corrupt.
fn corrupt(log: &LogRef) -> Option<Vec<u8>> {
    let len = usize::try_from(log.len).unwrap_or(0);
    Some(if len == 0 { vec![0] } else { Vec::new() })
}

/// Every required check has a result, in order, and none was canceled.
fn complete(evidence: &Evidence) -> bool {
    let checks = evidence.inputs().checks();
    evidence.results().len() == checks.len()
        && checks
            .iter()
            .zip(evidence.results())
            .all(|(c, r)| c.name() == r.name && r.status != Status::Canceled)
}

fn read_log(logs: &impl Artifacts, result: &CheckResult) -> Result<Vec<u8>, StoreError> {
    let check = || result.name.clone();
    let stored = logs
        .read(&result.log)
        .map_err(|source| StoreError::LogUnreadable {
            check: check(),
            source,
        })?;
    if !verify(&result.log, &stored) {
        return Err(match stored {
            None => StoreError::LogMissing { check: check() },
            Some(_) => StoreError::LogCorrupt { check: check() },
        });
    }
    Ok(stored.unwrap_or_default())
}

/// Every log of `record` is in the journal and verifies against its reference.
fn intact(journal: &Journal, record: &Record) -> Result<bool, StoreError> {
    for (result, id) in &record.results {
        let bytes = match journal.artifacts().get(id) {
            Ok(bytes) => bytes,
            Err(ArtifactError::Corrupt { .. }) => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        if !verify(&result.log, &bytes) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn kind() -> Result<EventKind, StoreError> {
    EventKind::new(EVIDENCE_KIND).map_err(|_| StoreError::Invalid("event kind"))
}

/// `validation/<64 hex>`: one stream per key.
fn stream(key: &ValidationKey) -> Result<StreamId, StoreError> {
    StreamId::new(stream_name(key)).map_err(|_| StoreError::Invalid("stream"))
}

fn stream_name(key: &ValidationKey) -> String {
    format!("validation/{}", hex(key.digest()))
}

/// Content-derived, so recording identical evidence again is a replay.
fn command_key(payload: &[u8]) -> Result<CommandKey, StoreError> {
    let mut hash = Sha256::new();
    hash.update(RECORD_DOMAIN);
    hash.update(payload);
    let digest: [u8; 32] = hash.finalize().into();
    CommandKey::new(format!("ve1:{}", hex(&digest))).map_err(|_| StoreError::Invalid("command key"))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// Payload, schema 2, big endian:
// u32 len + inputs encoding | u16 len + runner | u64 started | u64 finished |
// u32 n | n x (u16 len + name, status, 32 log sha256, u64 log len,
//              u64 elapsed ms, 32 artifact id, usage)
// status: u8 0 Passed, 1 Failed by signal, 2 Failed + i32 code, 3 TimedOut,
//         4 Canceled, 5 LogLimit.
// usage: u8 peak kind (0 none, 1 ProcessResident, 2 JobCommitted) |
//        reading of CPU microseconds | reading of peak bytes
// reading: u8 0 + nonzero u64, or u8 reason (see `reason`).
// Schema 1 is the same without usage.

fn encode(record: &Record) -> Vec<u8> {
    let mut out = Vec::with_capacity(record.inputs.len() + 128);
    put_u32(&mut out, record.inputs.len());
    out.extend_from_slice(&record.inputs);
    put_text(&mut out, &record.runner);
    out.extend_from_slice(&record.started_ms.to_be_bytes());
    out.extend_from_slice(&record.finished_ms.to_be_bytes());
    put_u32(&mut out, record.results.len());
    for (result, id) in &record.results {
        put_text(&mut out, &result.name);
        match result.status {
            Status::Passed => out.push(0),
            Status::Failed { code: None } => out.push(1),
            Status::Failed { code: Some(code) } => {
                out.push(2);
                out.extend_from_slice(&code.to_be_bytes());
            }
            Status::TimedOut => out.push(3),
            Status::Canceled => out.push(4),
            Status::LogLimit => out.push(5),
        }
        out.extend_from_slice(&result.log.sha256);
        out.extend_from_slice(&result.log.len.to_be_bytes());
        out.extend_from_slice(&result.elapsed_ms.to_be_bytes());
        out.extend_from_slice(&id.0);
        put_usage(&mut out, &result.usage);
    }
    out
}

fn put_usage(out: &mut Vec<u8>, usage: &Usage) {
    out.push(match usage.peak_kind {
        None => 0,
        Some(PeakKind::ProcessResident) => 1,
        Some(PeakKind::JobCommitted) => 2,
    });
    for reading in [usage.cpu_us, usage.peak_bytes] {
        match reading {
            Ok(value) => {
                out.push(0);
                out.extend_from_slice(&value.get().to_be_bytes());
            }
            Err(why) => out.push(reason(why)),
        }
    }
}

/// Every reason a reading can be missing.
const REASONS: [Unmeasured; 7] = [
    Unmeasured::NotRun,
    Unmeasured::NotRecorded,
    Unmeasured::Unsupported,
    Unmeasured::Killed,
    Unmeasured::BelowRunner,
    Unmeasured::BelowResolution,
    Unmeasured::Refused,
];

/// The wire code of a reason; 0 is a measured value.
const fn reason(why: Unmeasured) -> u8 {
    match why {
        Unmeasured::NotRun => 1,
        Unmeasured::NotRecorded => 2,
        Unmeasured::Unsupported => 3,
        Unmeasured::Killed => 4,
        Unmeasured::BelowRunner => 5,
        Unmeasured::BelowResolution => 6,
        Unmeasured::Refused => 7,
    }
}

/// Strict: a known schema, every bound checked, no trailing bytes. `None` if
/// malformed.
fn decode(schema: u16, bytes: &[u8]) -> Option<Record> {
    let measured = match schema {
        EVIDENCE_SCHEMA => true,
        SCHEMA_WITHOUT_USAGE => false,
        _ => return None,
    };
    let mut r = Reader(bytes);
    let len = r.u32()?;
    let inputs = r.take(len)?.to_vec();
    let runner = r.text()?;
    let started_ms = r.u64()?;
    let finished_ms = r.u64()?;
    let n = r.u32()?;
    let mut results = Vec::with_capacity(n.min(1024));
    for _ in 0..n {
        let name = r.text()?;
        let status = match r.u8()? {
            0 => Status::Passed,
            1 => Status::Failed { code: None },
            2 => Status::Failed {
                code: Some(i32::from_be_bytes(r.array()?)),
            },
            3 => Status::TimedOut,
            4 => Status::Canceled,
            5 => Status::LogLimit,
            _ => return None,
        };
        let log = LogRef {
            sha256: r.array()?,
            len: r.u64()?,
        };
        let elapsed_ms = r.u64()?;
        let id = ArtifactId(r.array()?);
        let usage = match measured {
            true => r.usage()?,
            false => Usage::unmeasured(Unmeasured::NotRecorded),
        };
        let result = CheckResult {
            name,
            status,
            log,
            elapsed_ms,
            usage,
        };
        results.push((result, id));
    }
    r.0.is_empty().then_some(Record {
        inputs,
        results,
        runner,
        started_ms,
        finished_ms,
    })
}

fn put_u32(out: &mut Vec<u8>, n: usize) {
    // Payloads are bounded by the journal's 16 MiB body limit.
    out.extend_from_slice(&u32::try_from(n).unwrap_or(u32::MAX).to_be_bytes());
}

fn put_text(out: &mut Vec<u8>, text: &str) {
    // Names and the runner are bounded by MAX_TEXT_BYTES, far below u16::MAX.
    out.extend_from_slice(&u16::try_from(text.len()).unwrap_or(u16::MAX).to_be_bytes());
    out.extend_from_slice(text.as_bytes());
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
    fn u32(&mut self) -> Option<usize> {
        usize::try_from(u32::from_be_bytes(self.array()?)).ok()
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_be_bytes(self.array()?))
    }
    fn text(&mut self) -> Option<String> {
        let n = usize::from(u16::from_be_bytes(self.array()?));
        String::from_utf8(self.take(n)?.to_vec()).ok()
    }
    fn usage(&mut self) -> Option<Usage> {
        let peak_kind = match self.u8()? {
            0 => None,
            1 => Some(PeakKind::ProcessResident),
            2 => Some(PeakKind::JobCommitted),
            _ => return None,
        };
        Some(Usage {
            cpu_us: self.reading()?,
            peak_bytes: self.reading()?,
            peak_kind,
        })
    }
    fn reading(&mut self) -> Option<Reading> {
        match self.u8()? {
            0 => NonZeroU64::new(self.u64()?).map(Ok),
            code => REASONS
                .into_iter()
                .find(|&why| reason(why) == code)
                .map(Err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measured(value: u64) -> Reading {
        NonZeroU64::new(value).ok_or(Unmeasured::BelowResolution)
    }

    fn record() -> Record {
        let result = |name: &str, status| CheckResult {
            name: name.into(),
            status,
            log: LogRef {
                sha256: [7; 32],
                len: 3,
            },
            elapsed_ms: 12,
            usage: Usage {
                cpu_us: measured(1500),
                peak_bytes: measured(1 << 30),
                peak_kind: Some(PeakKind::JobCommitted),
            },
        };
        Record {
            inputs: b"inputs".to_vec(),
            results: vec![
                (result("a", Status::Passed), ArtifactId([1; 32])),
                (
                    result("b", Status::Failed { code: Some(-2) }),
                    ArtifactId([2; 32]),
                ),
                (
                    result("c", Status::Failed { code: None }),
                    ArtifactId([3; 32]),
                ),
                (result("d", Status::TimedOut), ArtifactId([4; 32])),
                (result("e", Status::LogLimit), ArtifactId([5; 32])),
            ],
            runner: "runner 1".into(),
            started_ms: 5,
            finished_ms: 9,
        }
    }

    #[test]
    fn payload_round_trips_and_rejects_damage() {
        let record = record();
        let bytes = encode(&record);
        let back = decode(EVIDENCE_SCHEMA, &bytes).expect("decode");
        assert_eq!(encode(&back), bytes);
        assert_eq!(back.results, record.results);
        let mut longer = bytes.clone();
        longer.push(0);
        assert!(decode(EVIDENCE_SCHEMA, &longer).is_none(), "trailing byte");
        for cut in 0..bytes.len() {
            assert!(
                decode(EVIDENCE_SCHEMA, &bytes[..cut]).is_none(),
                "truncated at {cut}"
            );
        }
    }

    #[test]
    fn every_missing_reason_round_trips_and_a_measured_zero_is_refused() {
        for why in REASONS {
            for peak_kind in [None, Some(PeakKind::ProcessResident)] {
                let usage = Usage {
                    peak_kind,
                    ..Usage::unmeasured(why)
                };
                let mut bytes = Vec::new();
                put_usage(&mut bytes, &usage);
                assert_eq!(Reader(&bytes).usage(), Some(usage));
            }
        }
        let zero = [&[0u8, 0][..], &[0; 8], &[1]].concat();
        assert_eq!(Reader(&zero).usage(), None, "measured zero");
        assert_eq!(Reader(&[0, 8, 1]).usage(), None, "unknown reason");
        assert_eq!(Reader(&[3, 1, 1]).usage(), None, "unknown peak kind");
    }

    #[test]
    fn schemas_are_never_read_as_each_other() {
        let bytes = encode(&record());
        for schema in [0, SCHEMA_WITHOUT_USAGE, 3] {
            assert!(decode(schema, &bytes).is_none(), "schema {schema}");
        }
    }
}
