//! Scheduler records, payload schema 1: big endian, fixed width, strict.
//!
//! The pool journals the scheduler decisions it acts on, one stream per job
//! (`scheduler/job/<job hex>`), so admission order, deferrals and every
//! reservation release are auditable from the journal alone.

use continuum_coordinator::{JobId, Millis};
use continuum_journal::{
    Command, CommandKey, Cursor, EventKind, ExpectedVersion, Journal, NewEvent, RecordedEvent,
    ReplayError, StreamId,
};
use continuum_scheduler::{Deferral, Lock, Priority, Rank, Resources};

use crate::PoolError;

/// Payload schema written and read by this crate.
pub const RECORD_SCHEMA: u16 = 1;
const KIND_PREFIX: &str = "scheduler.";
const STREAM_PREFIX: &str = "scheduler/job/";

/// How a reservation was released.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ending {
    /// The job was verified.
    Passed,
    /// The job failed for good: no attempts remain.
    Failed,
    /// The attempt ended without verifying and the job is queued again
    /// (failed with attempts left, expired, crashed); it keeps its wait.
    Aborted,
    Cancelled,
}

/// One scheduler decision or release, as the pool acted on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scheduled {
    /// Reserved `reserved` and handed to the next idle worker that admits it.
    Admitted { reserved: Resources, rank: Rank },
    /// Not admitted. Recorded when the reason changes, not on every pass.
    Deferred { reason: Deferral, rank: Rank },
    /// A prerequisite ended without passing; the pool cancelled the job.
    Blocked { prerequisite: JobId },
    /// The reservation was given back.
    Released(Ending),
}

/// A journaled [`Scheduled`] with its job and the coordinator time it was made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub job: JobId,
    pub at: Millis,
    pub scheduled: Scheduled,
}

impl Record {
    fn kind(&self) -> &'static str {
        match self.scheduled {
            Scheduled::Admitted { .. } => "scheduler.admitted",
            Scheduled::Deferred { .. } => "scheduler.deferred",
            Scheduled::Blocked { .. } => "scheduler.blocked",
            Scheduled::Released(_) => "scheduler.released",
        }
    }

    fn encode(&self) -> Vec<u8> {
        let mut w = Writer(Vec::new());
        w.u64(self.at.0);
        match &self.scheduled {
            Scheduled::Admitted { reserved, rank } => {
                w.resources(reserved);
                w.rank(rank);
            }
            Scheduled::Deferred { reason, rank } => {
                w.deferral(reason);
                w.rank(rank);
            }
            Scheduled::Blocked { prerequisite } => w.0.extend_from_slice(&prerequisite.0),
            Scheduled::Released(ending) => w.0.push(match ending {
                Ending::Passed => 0,
                Ending::Failed => 1,
                Ending::Aborted => 2,
                Ending::Cancelled => 3,
            }),
        }
        w.0
    }

    /// `None` for an event this crate does not write; `Some(Err)` for a bad one.
    fn decode(event: &RecordedEvent) -> Option<Result<Self, &'static str>> {
        let kind = event.kind.as_str().strip_prefix(KIND_PREFIX)?;
        let job = event
            .stream
            .as_str()
            .strip_prefix(STREAM_PREFIX)
            .and_then(JobId::from_hex);
        Some(decode(kind, event.schema, job, &event.payload))
    }

    /// Append this record to its job's stream.
    pub(crate) fn append(&self, journal: &mut Journal) -> Result<(), PoolError> {
        let stream = StreamId::new(format!("{STREAM_PREFIX}{}", self.job.to_hex()))
            .map_err(|_| PoolError::Invariant("scheduler stream name"))?;
        let version = journal.stream_version(&stream);
        let key = CommandKey::new(format!("scheduler/{}/{version}", self.job.to_hex()))
            .map_err(|_| PoolError::Invariant("scheduler command key"))?;
        let expected = match version {
            0 => ExpectedVersion::NoStream,
            v => ExpectedVersion::Exact(v),
        };
        let kind =
            EventKind::new(self.kind()).map_err(|_| PoolError::Invariant("scheduler kind"))?;
        journal
            .append(Command {
                key,
                stream,
                expected,
                events: vec![NewEvent {
                    kind,
                    schema: RECORD_SCHEMA,
                    artifacts: Vec::new(),
                    payload: self.encode(),
                }],
            })
            .map_err(PoolError::Journal)?;
        Ok(())
    }
}

/// Every scheduler record in `journal`, in journal order: the admission log.
pub fn records(journal: &Journal) -> Result<Vec<Record>, PoolError> {
    let mut out = Vec::new();
    journal
        .replay(Cursor::START, |event| match Record::decode(event) {
            None => Ok(()),
            Some(Ok(record)) => {
                out.push(record);
                Ok(())
            }
            Some(Err(why)) => Err(PoolError::Record {
                seq: event.seq,
                why,
            }),
        })
        .map_err(|e| match e {
            ReplayError::Journal(e) => PoolError::Journal(e),
            ReplayError::Apply(e) => e,
        })?;
    Ok(out)
}

fn decode(
    kind: &str,
    schema: u16,
    job: Option<JobId>,
    payload: &[u8],
) -> Result<Record, &'static str> {
    if schema != RECORD_SCHEMA {
        return Err("unknown schema");
    }
    let job = job.ok_or("bad stream")?;
    let mut r = Reader(payload);
    let at = Millis(r.u64()?);
    let scheduled = match kind {
        "admitted" => Scheduled::Admitted {
            reserved: r.resources()?,
            rank: r.rank()?,
        },
        "deferred" => Scheduled::Deferred {
            reason: r.deferral()?,
            rank: r.rank()?,
        },
        "blocked" => Scheduled::Blocked {
            prerequisite: JobId(r.id()?),
        },
        "released" => Scheduled::Released(match r.u8()? {
            0 => Ending::Passed,
            1 => Ending::Failed,
            2 => Ending::Aborted,
            3 => Ending::Cancelled,
            _ => return Err("bad ending"),
        }),
        _ => return Err("unknown kind"),
    };
    if !r.0.is_empty() {
        return Err("trailing bytes");
    }
    Ok(Record { job, at, scheduled })
}

pub(crate) struct Writer(pub(crate) Vec<u8>);

impl Writer {
    /// u16 length and bytes. Every text written here is a validated name of at
    /// most 256 bytes.
    pub(crate) fn text(&mut self, text: &str) {
        let len = u16::try_from(text.len()).unwrap_or(u16::MAX);
        self.0.extend_from_slice(&len.to_be_bytes());
        self.0.extend_from_slice(text.as_bytes());
    }

    pub(crate) fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }

    pub(crate) fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }

    fn resources(&mut self, r: &Resources) {
        self.u64(r.cpu_millis);
        self.u64(r.memory_mib);
        self.u64(r.disk_mib);
        self.u32(r.slots);
    }

    fn rank(&mut self, r: &Rank) {
        self.u32(r.position);
        self.0.push(r.priority.0);
        self.u64(r.effective);
        self.u32(r.unblocks);
        self.u64(r.waited_ms);
        self.0.push(u8::from(r.starving));
    }

    fn deferral(&mut self, d: &Deferral) {
        match d {
            Deferral::Capacity => self.0.push(0),
            Deferral::HeldFor(id) => {
                self.0.push(1);
                self.0.extend_from_slice(&id.0);
            }
            Deferral::WorkstreamShare { held } => {
                self.0.push(2);
                self.u32(*held);
            }
            Deferral::Locked { lock, by } => {
                self.0.push(3);
                // Lock names are at most continuum_scheduler::MAX_NAME (128) bytes.
                let name = lock.as_str().as_bytes();
                self.0.push(u8::try_from(name.len()).unwrap_or(u8::MAX));
                self.0.extend_from_slice(name);
                self.0.extend_from_slice(&by.0);
            }
        }
    }
}

pub(crate) struct Reader<'a>(pub(crate) &'a [u8]);

impl Reader<'_> {
    pub(crate) fn text(&mut self) -> Result<String, &'static str> {
        let b = self.take(2)?;
        let len = usize::from(u16::from_be_bytes([b[0], b[1]]));
        String::from_utf8(self.take(len)?.to_vec()).map_err(|_| "text is not UTF-8")
    }

    pub(crate) fn take(&mut self, n: usize) -> Result<&[u8], &'static str> {
        if self.0.len() < n {
            return Err("truncated");
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }

    pub(crate) fn u8(&mut self) -> Result<u8, &'static str> {
        Ok(self.take(1)?[0])
    }

    pub(crate) fn u32(&mut self) -> Result<u32, &'static str> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub(crate) fn u64(&mut self) -> Result<u64, &'static str> {
        let mut a = [0u8; 8];
        a.copy_from_slice(self.take(8)?);
        Ok(u64::from_be_bytes(a))
    }

    pub(crate) fn id(&mut self) -> Result<[u8; 32], &'static str> {
        let mut a = [0u8; 32];
        a.copy_from_slice(self.take(32)?);
        Ok(a)
    }

    fn resources(&mut self) -> Result<Resources, &'static str> {
        Ok(Resources {
            cpu_millis: self.u64()?,
            memory_mib: self.u64()?,
            disk_mib: self.u64()?,
            slots: self.u32()?,
        })
    }

    fn rank(&mut self) -> Result<Rank, &'static str> {
        Ok(Rank {
            position: self.u32()?,
            priority: Priority(self.u8()?),
            effective: self.u64()?,
            unblocks: self.u32()?,
            waited_ms: self.u64()?,
            starving: match self.u8()? {
                0 => false,
                1 => true,
                _ => return Err("bad flag"),
            },
        })
    }

    fn deferral(&mut self) -> Result<Deferral, &'static str> {
        Ok(match self.u8()? {
            0 => Deferral::Capacity,
            1 => Deferral::HeldFor(continuum_scheduler::RequestId(self.id()?)),
            2 => Deferral::WorkstreamShare { held: self.u32()? },
            3 => {
                let len = usize::from(self.u8()?);
                let name = std::str::from_utf8(self.take(len)?).map_err(|_| "bad lock")?;
                let lock = Lock::new(name).map_err(|_| "bad lock")?;
                Deferral::Locked {
                    lock,
                    by: continuum_scheduler::RequestId(self.id()?),
                }
            }
            _ => return Err("bad deferral"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rank() -> Rank {
        Rank {
            position: 2,
            priority: Priority(7),
            effective: 9,
            unblocks: 1,
            waited_ms: 2500,
            starving: true,
        }
    }

    #[test]
    fn every_record_round_trips_and_rejects_trailing_bytes() {
        let job = JobId([7; 32]);
        let records = [
            Scheduled::Admitted {
                reserved: Resources {
                    cpu_millis: 1500,
                    memory_mib: 2048,
                    disk_mib: 512,
                    slots: 1,
                },
                rank: rank(),
            },
            Scheduled::Deferred {
                reason: Deferral::Capacity,
                rank: rank(),
            },
            Scheduled::Deferred {
                reason: Deferral::HeldFor(continuum_scheduler::RequestId([3; 32])),
                rank: rank(),
            },
            Scheduled::Deferred {
                reason: Deferral::WorkstreamShare { held: 4 },
                rank: rank(),
            },
            Scheduled::Deferred {
                reason: Deferral::Locked {
                    lock: Lock::new("refs/heads/main").expect("lock"),
                    by: continuum_scheduler::RequestId([4; 32]),
                },
                rank: rank(),
            },
            Scheduled::Blocked {
                prerequisite: JobId([5; 32]),
            },
            Scheduled::Released(Ending::Passed),
            Scheduled::Released(Ending::Failed),
            Scheduled::Released(Ending::Aborted),
            Scheduled::Released(Ending::Cancelled),
        ];
        for scheduled in records {
            let record = Record {
                job,
                at: Millis(42),
                scheduled,
            };
            let kind = record.kind().strip_prefix(KIND_PREFIX).expect("prefix");
            let mut bytes = record.encode();
            assert_eq!(decode(kind, RECORD_SCHEMA, Some(job), &bytes), Ok(record));
            bytes.push(0);
            assert_eq!(
                decode(kind, RECORD_SCHEMA, Some(job), &bytes),
                Err("trailing bytes")
            );
        }
    }

    #[test]
    fn bad_payloads_are_refused() {
        let job = Some(JobId([1; 32]));
        let at = 1u64.to_be_bytes();
        assert_eq!(decode("released", 2, job, &at), Err("unknown schema"));
        assert_eq!(decode("released", 1, None, &at), Err("bad stream"));
        assert_eq!(decode("released", 1, job, &at), Err("truncated"));
        let mut bad = at.to_vec();
        bad.push(9);
        assert_eq!(decode("released", 1, job, &bad), Err("bad ending"));
        assert_eq!(decode("other", 1, job, &bad), Err("unknown kind"));
    }
}
