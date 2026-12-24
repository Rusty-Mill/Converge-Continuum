//! Port-job records, payload schema 1: big endian, strict.
//!
//! One stream per job submitted through [`crate::PoolPort`]
//! (`port-job/<id hex>`): `port-job.submitted`, then `port-job.finished`. The
//! pool job behind it keeps its own coordinator and scheduler records.

use continuum_coordinator::{JobId as PoolJob, Millis};
use continuum_journal::{
    ArtifactId, Command, CommandKey, Cursor, EventKind, ExpectedVersion, Journal, NewEvent,
    RecordedEvent, ReplayError, StreamId,
};
use continuum_kernel::GitObjectId;
use continuum_ports::{
    AuthContext, EvidenceRef, ExecutionEvidence, IdempotencyKey, JobId, JobSpec, Limits, PortError,
    RepositoryId, SourceRevision, TaskName, Verdict,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

use crate::PoolError;
use crate::record::{Reader, Writer};

const SCHEMA: u16 = 1;
const PREFIX: &str = "port-job/";
const SUBMITTED: &str = "port-job.submitted";
const FINISHED: &str = "port-job.finished";
const DOMAIN: &[u8] = b"converge.continuum/port-job\0";

/// One submission: who asked for what, and the pool job that runs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Submitted {
    pub at: Millis,
    pub principal: String,
    pub key: String,
    pub spec: JobSpec,
    pub pool: PoolJob,
}

/// A submission and, once it ended, its immutable result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub submitted: Submitted,
    pub finished: Option<ExecutionEvidence>,
}

/// The job a principal's key names: SHA-256 of both, so keys never meet across
/// principals and a retry finds the first job without an index.
pub(crate) fn id(principal: &str, key: &str) -> Result<JobId, PortError> {
    let mut hash = Sha256::new();
    hash.update(DOMAIN);
    for part in [principal, key] {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    let hex: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    JobId::new(hex)
}

pub(crate) fn id_of(auth: &AuthContext, key: &IdempotencyKey) -> Result<JobId, PortError> {
    id(auth.principal().as_str(), key.as_str())
}

pub(crate) fn submit(
    journal: &mut Journal,
    id: &JobId,
    submitted: &Submitted,
) -> Result<(), PoolError> {
    let spec = &submitted.spec;
    let mut w = Writer(Vec::new());
    w.u64(submitted.at.0);
    w.0.extend_from_slice(&submitted.pool.0);
    w.text(&submitted.principal);
    w.text(&submitted.key);
    w.text(spec.at.repository.as_str());
    w.0.push(spec.at.revision.format());
    w.0.extend_from_slice(spec.at.revision.as_bytes());
    w.text(spec.task.as_str());
    w.u32(spec.limits.cpu_seconds());
    w.u32(spec.limits.memory_mib());
    append(
        journal,
        id,
        SUBMITTED,
        ExpectedVersion::NoStream,
        w.0,
        vec![],
    )
}

/// Record the result. `evidence` must already be stored in the journal's artifacts.
pub(crate) fn finish(
    journal: &mut Journal,
    id: &JobId,
    verdict: Verdict,
    evidence: ArtifactId,
) -> Result<ExecutionEvidence, PoolError> {
    let byte = match verdict {
        Verdict::Passed => 0,
        Verdict::Failed => 1,
    };
    append(
        journal,
        id,
        FINISHED,
        ExpectedVersion::Exact(1),
        vec![byte],
        vec![evidence],
    )?;
    Ok(ExecutionEvidence {
        verdict,
        evidence: EvidenceRef(evidence.0),
    })
}

fn append(
    journal: &mut Journal,
    id: &JobId,
    kind: &str,
    expected: ExpectedVersion,
    payload: Vec<u8>,
    artifacts: Vec<ArtifactId>,
) -> Result<(), PoolError> {
    let stream = StreamId::new(format!("{PREFIX}{id}"))
        .map_err(|_| PoolError::Invariant("port-job stream name"))?;
    let key = CommandKey::new(format!("{kind}/{id}"))
        .map_err(|_| PoolError::Invariant("port-job command key"))?;
    let kind = EventKind::new(kind).map_err(|_| PoolError::Invariant("port-job kind"))?;
    journal
        .append(Command {
            key,
            stream,
            expected,
            events: vec![NewEvent {
                kind,
                schema: SCHEMA,
                artifacts,
                payload,
            }],
        })
        .map_err(PoolError::Journal)?;
    Ok(())
}

/// Every submission in `journal`, and the ids of unfinished ones in submission order.
pub(crate) fn load(journal: &Journal) -> Result<(BTreeMap<JobId, Entry>, Vec<JobId>), PoolError> {
    let mut entries = BTreeMap::new();
    let mut order = Vec::new();
    journal
        .replay(Cursor::START, |event| {
            apply(&mut entries, &mut order, event).map_err(|why| PoolError::Record {
                seq: event.seq,
                why,
            })
        })
        .map_err(|e| match e {
            ReplayError::Journal(e) => PoolError::Journal(e),
            ReplayError::Apply(e) => e,
        })?;
    order.retain(|id| {
        entries
            .get(id)
            .is_some_and(|e: &Entry| e.finished.is_none())
    });
    Ok((entries, order))
}

fn apply(
    entries: &mut BTreeMap<JobId, Entry>,
    order: &mut Vec<JobId>,
    event: &RecordedEvent,
) -> Result<(), &'static str> {
    let kind = event.kind.as_str();
    if kind != SUBMITTED && kind != FINISHED {
        return Ok(());
    }
    if event.schema != SCHEMA {
        return Err("unknown schema");
    }
    let stream = event
        .stream
        .as_str()
        .strip_prefix(PREFIX)
        .and_then(|id| JobId::new(id).ok())
        .ok_or("bad stream")?;
    if kind == FINISHED {
        let entry = entries
            .get_mut(&stream)
            .ok_or("finished before submitted")?;
        if entry.finished.is_some() {
            return Err("finished twice");
        }
        let [evidence] = event.artifacts.as_slice() else {
            return Err("needs one evidence artifact");
        };
        let verdict = match event.payload.as_slice() {
            [0] => Verdict::Passed,
            [1] => Verdict::Failed,
            _ => return Err("bad verdict"),
        };
        entry.finished = Some(ExecutionEvidence {
            verdict,
            evidence: EvidenceRef(evidence.0),
        });
        return Ok(());
    }
    let submitted = decode(&event.payload)?;
    if id(&submitted.principal, &submitted.key).ok().as_ref() != Some(&stream) {
        return Err("stream is not its principal and key");
    }
    if entries.contains_key(&stream) {
        return Err("submitted twice");
    }
    order.push(stream.clone());
    entries.insert(
        stream,
        Entry {
            submitted,
            finished: None,
        },
    );
    Ok(())
}

fn decode(payload: &[u8]) -> Result<Submitted, &'static str> {
    let mut r = Reader(payload);
    let at = Millis(r.u64()?);
    let pool = PoolJob(r.id()?);
    let principal = r.text()?;
    let key = r.text()?;
    let repository = RepositoryId::new(r.text()?).map_err(|_| "bad repository")?;
    let revision = match r.u8()? {
        1 => {
            let mut id = [0; 20];
            id.copy_from_slice(r.take(20)?);
            GitObjectId::Sha1(id)
        }
        2 => GitObjectId::Sha256(r.id()?),
        _ => return Err("bad object format"),
    };
    let task = TaskName::new(r.text()?).map_err(|_| "bad task")?;
    let limits = Limits::new(r.u32()?, r.u32()?).map_err(|_| "bad limits")?;
    if !r.0.is_empty() {
        return Err("trailing bytes");
    }
    Ok(Submitted {
        at,
        principal,
        key,
        spec: JobSpec {
            at: SourceRevision {
                repository,
                revision,
            },
            task,
            limits,
        },
        pool,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    fn submitted(revision: GitObjectId) -> Submitted {
        Submitted {
            at: Millis(7),
            principal: "agent:a".into(),
            key: "k".into(),
            spec: JobSpec {
                at: SourceRevision {
                    repository: RepositoryId::new("repo:mill").expect("repository"),
                    revision,
                },
                task: TaskName::new("check").expect("task"),
                limits: Limits::new(1, 2).expect("limits"),
            },
            pool: PoolJob([9; 32]),
        }
    }

    /// Run `test` on a fresh journal.
    fn journaled(test: impl FnOnce(&mut Journal)) {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("cc-port-job-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (mut journal, _) = Journal::open(&dir).expect("journal");
        test(&mut journal);
        drop(journal);
        std::fs::remove_dir_all(&dir).expect("remove");
    }

    #[test]
    fn records_round_trip_through_the_journal() {
        for revision in [GitObjectId::Sha1([1; 20]), GitObjectId::Sha256([2; 32])] {
            journaled(|journal| {
                let submitted = submitted(revision);
                let id = id("agent:a", "k").expect("id");
                submit(journal, &id, &submitted).expect("submit");
                let (entries, open) = load(journal).expect("load");
                assert_eq!(entries[&id].submitted, submitted);
                assert_eq!((entries[&id].finished, open), (None, vec![id.clone()]));

                let (artifact, _) = journal.artifacts().put(b"report").expect("put");
                let done = finish(journal, &id, Verdict::Failed, artifact).expect("finish");
                let (entries, open) = load(journal).expect("load");
                assert_eq!((entries[&id].finished, open), (Some(done), vec![]));
            });
        }
    }

    #[test]
    fn a_record_under_another_jobs_stream_is_refused() {
        journaled(|journal| {
            let other = id("agent:b", "k").expect("id");
            let submitted = submitted(GitObjectId::Sha1([1; 20]));
            submit(journal, &other, &submitted).expect("append");
            assert!(matches!(
                load(journal),
                Err(PoolError::Record { seq: 1, .. })
            ));
        });
    }

    #[test]
    fn ids_separate_principal_from_key() {
        assert_ne!(id("ab", "c"), id("a", "bc"));
    }
}
