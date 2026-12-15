//! Fault and recovery tests for the journal, its projections and artifacts.

use continuum_journal::{
    ArtifactError, ArtifactId, Command, CommandKey, Corruption, Cursor, EventKind, ExpectedVersion,
    Journal, JournalError, NewEvent, Outcome, RecordedEvent, ReplayError, Stored, StreamId,
};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU32, Ordering},
};

static NEXT: AtomicU32 = AtomicU32::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "continuum-journal-{name}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn root(&self) -> PathBuf {
        self.0.join("j")
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn open(root: &Path) -> Journal {
    Journal::open(root).expect("open journal").0
}

fn event(kind: &str, payload: &[u8], artifacts: Vec<ArtifactId>) -> NewEvent {
    NewEvent {
        kind: EventKind::new(kind).expect("kind"),
        schema: 1,
        artifacts,
        payload: payload.to_vec(),
    }
}

fn cmd(key: &str, stream: &str, expected: ExpectedVersion, events: Vec<NewEvent>) -> Command {
    Command {
        key: CommandKey::new(key).expect("key"),
        stream: StreamId::new(stream).expect("stream"),
        expected,
        events,
    }
}

fn one(key: &str, stream: &str, expected: ExpectedVersion) -> Command {
    cmd(
        key,
        stream,
        expected,
        vec![event("e", key.as_bytes(), vec![])],
    )
}

/// Sample projection: per-stream payload history plus the cursor applied.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct History {
    streams: BTreeMap<String, Vec<(u64, u64, Vec<u8>)>>,
}

impl History {
    fn apply(&mut self, e: &RecordedEvent) -> Result<(), String> {
        let entries = self.streams.entry(e.stream.to_string()).or_default();
        if entries.last().map_or(0, |l| l.0) + 1 != e.version {
            return Err(format!("version gap at seq {}", e.seq));
        }
        entries.push((e.version, e.seq, e.payload.clone()));
        Ok(())
    }
}

fn rebuild(journal: &Journal) -> (History, Cursor) {
    let mut h = History::default();
    let cursor = journal
        .replay(Cursor::START, |e| h.apply(e))
        .expect("replay");
    (h, cursor)
}

fn journal_len(root: &Path) -> u64 {
    fs::metadata(root.join("journal")).expect("stat").len()
}

#[test]
fn sequence_is_global_and_versions_are_per_stream() {
    let dir = Dir::new("order");
    let mut j = open(&dir.root());
    let a1 = j
        .append(one("a1", "a", ExpectedVersion::NoStream))
        .expect("a1");
    let b1 = j
        .append(cmd(
            "b1",
            "b",
            ExpectedVersion::NoStream,
            vec![event("e", b"x", vec![]), event("e", b"y", vec![])],
        ))
        .expect("b1");
    let a2 = j
        .append(one("a2", "a", ExpectedVersion::Exact(1)))
        .expect("a2");
    assert_eq!((a1.first_seq, a1.last_seq, a1.version), (1, 1, 1));
    assert_eq!((b1.first_seq, b1.last_seq, b1.version), (2, 3, 2));
    assert_eq!((a2.first_seq, a2.last_seq, a2.version), (4, 4, 2));
    assert_eq!(a2.outcome, Outcome::Committed);
    assert_eq!(j.head(), a2.cursor);
    let mut seqs = Vec::new();
    j.replay(Cursor::START, |e| {
        seqs.push((e.seq, e.stream.to_string(), e.version));
        Ok::<_, ()>(())
    })
    .expect("replay");
    let expect = [(1, "a", 1), (2, "b", 1), (3, "b", 2), (4, "a", 2)];
    let expect: Vec<_> = expect
        .iter()
        .map(|&(s, n, v)| (s, n.to_string(), v))
        .collect();
    assert_eq!(seqs, expect);
}

#[test]
fn restart_rebuilds_essential_state_and_projections_equivalently() {
    let dir = Dir::new("restart");
    let root = dir.root();
    let mut incremental = History::default();
    let mut cursor = Cursor::START;
    let head = {
        let mut j = open(&root);
        for i in 0..20u64 {
            let stream = format!("s{}", i % 3);
            let version = j.stream_version(&StreamId::new(stream.clone()).expect("s"));
            let expected = if version == 0 {
                ExpectedVersion::NoStream
            } else {
                ExpectedVersion::Exact(version)
            };
            j.append(one(&format!("k{i}"), &stream, expected))
                .expect("append");
            cursor = j
                .replay(cursor, |e| incremental.apply(e))
                .expect("catch up");
        }
        j.head()
    };
    let (j, recovery) = Journal::open(&root).expect("reopen");
    assert_eq!(recovery.commits, 20);
    assert_eq!(recovery.quarantined, None);
    assert_eq!(j.head(), head);
    assert_eq!(cursor, head);
    assert_eq!(j.stream_version(&StreamId::new("s0").expect("s")), 7);
    let (rebuilt, end) = rebuild(&j);
    assert_eq!(rebuilt, incremental);
    assert_eq!(end, head);
    let lookup = j
        .lookup(&CommandKey::new("k4").expect("key"))
        .expect("bound");
    assert_eq!((lookup.first_seq, lookup.outcome), (5, Outcome::Replayed));
    // A projection persisted at a cursor resumes from it without re-applying.
    let mut tail = 0;
    let resumed = j
        .replay(lookup.cursor, |_| {
            tail += 1;
            Ok::<_, ()>(())
        })
        .expect("resume");
    assert_eq!((tail, resumed), (15, head));
}

#[test]
fn duplicate_command_replays_without_writing() {
    let dir = Dir::new("dup");
    let root = dir.root();
    let mut j = open(&root);
    let first = j
        .append(one("k", "s", ExpectedVersion::NoStream))
        .expect("first");
    j.append(one("k2", "s", ExpectedVersion::Exact(1)))
        .expect("move stream on");
    let len = journal_len(&root);
    let again = j
        .append(one("k", "s", ExpectedVersion::NoStream))
        .expect("retry");
    assert_eq!(again.outcome, Outcome::Replayed);
    assert_eq!(
        (again.first_seq, again.cursor),
        (first.first_seq, first.cursor)
    );
    assert_eq!(journal_len(&root), len);
    drop(j);
    let mut j = open(&root);
    let after = j
        .append(one("k", "s", ExpectedVersion::NoStream))
        .expect("retry after restart");
    assert_eq!(
        (after.outcome, after.cursor),
        (Outcome::Replayed, first.cursor)
    );
}

#[test]
fn reused_key_with_a_different_request_conflicts() {
    let dir = Dir::new("conflict");
    let root = dir.root();
    let mut j = open(&root);
    j.append(one("k", "s", ExpectedVersion::NoStream))
        .expect("first");
    let len = journal_len(&root);
    let other = cmd(
        "k",
        "s",
        ExpectedVersion::NoStream,
        vec![event("e", b"other", vec![])],
    );
    assert!(matches!(
        j.append(other),
        Err(JournalError::KeyConflict { .. })
    ));
    assert!(matches!(
        j.append(one("k", "elsewhere", ExpectedVersion::NoStream)),
        Err(JournalError::KeyConflict { .. })
    ));
    assert_eq!(journal_len(&root), len);
}

#[test]
fn stale_updates_are_rejected() {
    let dir = Dir::new("stale");
    let root = dir.root();
    let mut j = open(&root);
    j.append(one("a", "s", ExpectedVersion::NoStream))
        .expect("create");
    j.append(one("b", "s", ExpectedVersion::Exact(1)))
        .expect("update");
    let len = journal_len(&root);
    for (key, expected) in [
        ("c", ExpectedVersion::Exact(1)),
        ("d", ExpectedVersion::NoStream),
        ("e", ExpectedVersion::Exact(5)),
    ] {
        match j.append(one(key, "s", expected)) {
            Err(JournalError::VersionConflict { actual, .. }) => assert_eq!(actual, 2),
            other => panic!("{key}: expected a version conflict, got {other:?}"),
        }
    }
    assert!(matches!(
        j.append(one("f", "fresh", ExpectedVersion::Exact(1))),
        Err(JournalError::VersionConflict { actual: 0, .. })
    ));
    assert!(matches!(
        j.append(one("g", "s", ExpectedVersion::Exact(0))),
        Err(JournalError::Invalid(_))
    ));
    assert!(matches!(
        j.append(cmd("h", "s", ExpectedVersion::Any, vec![])),
        Err(JournalError::Invalid(_))
    ));
    assert_eq!(journal_len(&root), len);
    // A rejected command binds no key: it can commit once corrected.
    let ok = j
        .append(one("c", "s", ExpectedVersion::Exact(2)))
        .expect("corrected");
    assert_eq!(ok.outcome, Outcome::Committed);
}

/// Every prefix of the final frame is an interrupted append: open restores the
/// previous head, quarantines the tail bytes and the command can then commit.
#[test]
fn torn_final_frame_is_quarantined_at_every_cut() {
    let dir = Dir::new("torn");
    let root = dir.root();
    let (before, full, tail) = {
        let mut j = open(&root);
        j.append(one("a", "s", ExpectedVersion::NoStream))
            .expect("a");
        let before = j.head();
        let start = journal_len(&root);
        j.append(one("b", "s", ExpectedVersion::Exact(1)))
            .expect("b");
        let bytes = fs::read(root.join("journal")).expect("read");
        (before, bytes.clone(), bytes[start as usize..].to_vec())
    };
    let start = full.len() - tail.len();
    for cut in 1..tail.len() {
        fs::write(root.join("journal"), &full[..start + cut]).expect("tear");
        let (mut j, recovery) = Journal::open(&root).expect("recover");
        assert_eq!(j.head(), before, "cut {cut}");
        assert_eq!(recovery.commits, 1);
        let q = recovery.quarantined.expect("quarantined");
        assert_eq!(fs::read(&q).expect("read quarantine"), &tail[..cut]);
        assert_eq!(journal_len(&root), start as u64);
        assert!(j.lookup(&CommandKey::new("b").expect("k")).is_none());
        let redo = j
            .append(one("b", "s", ExpectedVersion::Exact(1)))
            .expect("redo");
        assert_eq!((redo.outcome, redo.first_seq), (Outcome::Committed, 2));
        drop(j);
        fs::write(root.join("journal"), &full[..start]).expect("reset");
    }
}

/// A failed quarantine publication leaves no staging file and no journal change,
/// and recovery succeeds once the cause is gone.
#[test]
fn failed_quarantine_cleans_its_staging_and_retries() {
    use sha2::{Digest as _, Sha256};
    let dir = Dir::new("qfail");
    let root = dir.root();
    let (before, start) = {
        let mut j = open(&root);
        j.append(one("a", "s", ExpectedVersion::NoStream))
            .expect("a");
        let before = j.head();
        let start = journal_len(&root) as usize;
        j.append(one("b", "s", ExpectedVersion::Exact(1)))
            .expect("b");
        (before, start)
    };
    let full = fs::read(root.join("journal")).expect("read");
    let torn = &full[..full.len() - 5];
    fs::write(root.join("journal"), torn).expect("tear");
    let tail = &torn[start..];
    let hex: String = Sha256::digest(tail)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    // Injected failure: a directory occupies the quarantine name, so linking fails
    // and the existing entry cannot be read as the same bytes.
    let blocker = root.join("quarantine").join(format!("tail-{start}-{hex}"));
    fs::create_dir(&blocker).expect("block quarantine name");

    assert!(matches!(Journal::open(&root), Err(JournalError::Io(_))));
    assert_eq!(
        fs::read(root.join("journal")).expect("read"),
        torn,
        "journal unchanged"
    );
    assert_eq!(
        fs::read_dir(root.join("tmp")).expect("list").count(),
        0,
        "no staging residue"
    );
    assert!(blocker.is_dir());

    fs::remove_dir(&blocker).expect("unblock");
    let (j, recovery) = Journal::open(&root).expect("retry");
    assert_eq!(j.head(), before);
    assert_eq!(recovery.quarantined.as_deref(), Some(blocker.as_path()));
    assert_eq!(fs::read(&blocker).expect("quarantine"), tail);
    assert_eq!(fs::read_dir(root.join("tmp")).expect("list").count(), 0);
}

#[test]
fn garbled_final_frame_is_quarantined_not_deleted() {
    let dir = Dir::new("garbled");
    let root = dir.root();
    let before = {
        let mut j = open(&root);
        j.append(one("a", "s", ExpectedVersion::NoStream))
            .expect("a");
        let before = j.head();
        j.append(one("b", "s", ExpectedVersion::Exact(1)))
            .expect("b");
        before
    };
    let mut bytes = fs::read(root.join("journal")).expect("read");
    let last = bytes.len() - 40;
    bytes[last] ^= 0xff;
    fs::write(root.join("journal"), &bytes).expect("garble");
    let (j, recovery) = Journal::open(&root).expect("recover");
    assert_eq!(j.head(), before);
    let q = recovery.quarantined.expect("quarantined");
    assert!(bytes.ends_with(&fs::read(q).expect("read quarantine")));
}

#[test]
fn damage_before_the_final_frame_refuses_to_open() {
    let dir = Dir::new("midcorrupt");
    let root = dir.root();
    {
        let mut j = open(&root);
        for k in ["a", "b", "c"] {
            j.append(one(k, k, ExpectedVersion::NoStream))
                .expect("append");
        }
    }
    let original = fs::read(root.join("journal")).expect("read");
    let mut flipped = original.clone();
    flipped[10] ^= 0x01;
    fs::write(root.join("journal"), &flipped).expect("flip");
    match Journal::open(&root) {
        Err(JournalError::Corrupt { offset: 0, reason }) => {
            assert_eq!(reason, Corruption::DigestMismatch)
        }
        other => panic!("expected corruption, got {other:?}"),
    }
    assert_eq!(
        fs::read(root.join("journal")).expect("read"),
        flipped,
        "no repair"
    );
}

/// A flipped length field must not pass for a torn tail: that would cut
/// acknowledged frames after it.
#[test]
fn damaged_length_field_is_corruption_not_a_torn_tail() {
    let dir = Dir::new("badlen");
    let root = dir.root();
    {
        let mut j = open(&root);
        for k in ["a", "b"] {
            j.append(one(k, k, ExpectedVersion::NoStream))
                .expect("append");
        }
    }
    let mut bytes = fs::read(root.join("journal")).expect("read");
    bytes[0] ^= 0x40;
    fs::write(root.join("journal"), &bytes).expect("flip");
    assert!(matches!(
        Journal::open(&root),
        Err(JournalError::Corrupt {
            offset: 0,
            reason: Corruption::HeaderMismatch
        })
    ));
    assert_eq!(fs::read(root.join("journal")).expect("read"), bytes);
}

/// A crash can extend the file with unwritten (zero) bytes.
#[test]
fn zero_filled_tail_is_quarantined() {
    let dir = Dir::new("zeros");
    let root = dir.root();
    let head = {
        let mut j = open(&root);
        j.append(one("a", "s", ExpectedVersion::NoStream))
            .expect("a");
        j.head()
    };
    let mut bytes = fs::read(root.join("journal")).expect("read");
    let len = bytes.len();
    bytes.resize(len + 4096, 0);
    fs::write(root.join("journal"), &bytes).expect("extend");
    let (j, recovery) = Journal::open(&root).expect("recover");
    assert_eq!(j.head(), head);
    assert_eq!(journal_len(&root), len as u64);
    let q = recovery.quarantined.expect("quarantined");
    assert_eq!(fs::read(q).expect("read"), vec![0u8; 4096]);
}

/// Removing a whole middle frame breaks the digest chain at the next frame.
#[test]
fn journal_gap_is_detected() {
    let dir = Dir::new("gap");
    let root = dir.root();
    let mut ends = Vec::new();
    {
        let mut j = open(&root);
        for k in ["a", "b", "c"] {
            j.append(one(k, k, ExpectedVersion::NoStream))
                .expect("append");
            ends.push(journal_len(&root) as usize);
        }
    }
    let bytes = fs::read(root.join("journal")).expect("read");
    let mut gapped = bytes[..ends[0]].to_vec();
    gapped.extend_from_slice(&bytes[ends[1]..]);
    // Two frames remain, so the broken one is final: append a third to make it mid-journal.
    gapped.extend_from_slice(&bytes[ends[1]..]);
    fs::write(root.join("journal"), &gapped).expect("gap");
    assert!(matches!(
        Journal::open(&root),
        Err(JournalError::Corrupt {
            reason: Corruption::DigestMismatch,
            ..
        })
    ));
}

#[test]
fn artifacts_are_durable_before_references_commit() {
    let dir = Dir::new("artifacts");
    let root = dir.root();
    let mut j = open(&root);
    let absent = ArtifactId::of(b"never stored");
    let len = journal_len(&root);
    let missing = cmd(
        "m",
        "s",
        ExpectedVersion::NoStream,
        vec![event("e", b"", vec![absent])],
    );
    assert!(matches!(
        j.append(missing),
        Err(JournalError::MissingArtifact { id }) if id == absent
    ));
    assert_eq!(journal_len(&root), len);
    let (id, stored) = j.artifacts().put(b"log bytes").expect("put");
    assert_eq!(stored, Stored::Created);
    assert_eq!(
        j.artifacts().put(b"log bytes").expect("again").1,
        Stored::AlreadyPresent
    );
    let ok = cmd(
        "m",
        "s",
        ExpectedVersion::NoStream,
        vec![event("e", b"", vec![id])],
    );
    j.append(ok).expect("commit with artifact");
    assert_eq!(
        j.artifacts().get(&id).expect("get"),
        Some(b"log bytes".to_vec())
    );
    assert!(j.referenced_artifacts().contains(&id));
}

#[test]
fn corrupt_artifact_blocks_reference_and_is_never_repaired() {
    let dir = Dir::new("corrupt-artifact");
    let root = dir.root();
    let mut j = open(&root);
    let (id, _) = j.artifacts().put(b"evidence").expect("put");
    let path = artifact_path(&root, &id);
    fs::write(&path, b"tampered").expect("tamper");
    let c = cmd(
        "k",
        "s",
        ExpectedVersion::NoStream,
        vec![event("e", b"", vec![id])],
    );
    assert!(matches!(
        j.append(c),
        Err(JournalError::Artifact(ArtifactError::Corrupt { .. }))
    ));
    assert!(matches!(
        j.artifacts().put(b"evidence"),
        Err(ArtifactError::Corrupt { .. })
    ));
    assert_eq!(fs::read(&path).expect("read"), b"tampered");
}

fn artifact_path(root: &Path, id: &ArtifactId) -> PathBuf {
    let hex = id.to_hex();
    root.join("artifacts/sha256")
        .join(&hex[..2])
        .join(&hex[2..])
}

#[test]
fn verify_reports_missing_corrupt_and_unreferenced_artifacts() {
    let dir = Dir::new("verify");
    let root = dir.root();
    let mut j = open(&root);
    let (kept, _) = j.artifacts().put(b"kept").expect("put");
    let (lost, _) = j.artifacts().put(b"lost").expect("put");
    let (bent, _) = j.artifacts().put(b"bent").expect("put");
    let (orphan, _) = j.artifacts().put(b"orphan").expect("put");
    let refs = vec![kept, lost, bent];
    j.append(cmd(
        "k",
        "s",
        ExpectedVersion::NoStream,
        vec![event("e", b"", refs)],
    ))
    .expect("commit");
    fs::remove_file(artifact_path(&root, &lost)).expect("lose");
    fs::write(artifact_path(&root, &bent), b"x").expect("bend");
    fs::write(root.join("artifacts/sha256/stray"), b"").expect("stray");
    let report = j.verify().expect("verify");
    assert_eq!(report.events, 1);
    assert_eq!(report.head, Some(j.head()));
    assert_eq!(report.missing, vec![lost]);
    assert_eq!(report.corrupt, vec![bent]);
    assert_eq!(report.unreferenced, vec![orphan]);
    assert_eq!(report.stray.len(), 1);
    assert!(j.referenced_artifacts().contains(&kept));
    assert!(!j.referenced_artifacts().contains(&orphan));
}

#[test]
fn replay_refuses_a_cursor_from_another_history() {
    let dir = Dir::new("diverged");
    let mut j = open(&dir.root());
    let r = j
        .append(one("a", "s", ExpectedVersion::NoStream))
        .expect("a");
    j.append(one("b", "s", ExpectedVersion::Exact(1)))
        .expect("b");
    let forged = Cursor {
        seq: r.cursor.seq,
        digest: [7; 32],
    };
    let between = Cursor { seq: 5, ..r.cursor };
    for cursor in [forged, between] {
        assert!(matches!(
            j.replay(cursor, |_| Ok::<_, ()>(())),
            Err(ReplayError::Journal(JournalError::Diverged { .. }))
        ));
    }
    let failing = j.replay(Cursor::START, |_| Err("projection failed"));
    assert!(matches!(
        failing,
        Err(ReplayError::Apply("projection failed"))
    ));
}

#[test]
fn concurrent_replays_on_one_journal_agree() {
    let dir = Dir::new("concurrent");
    let mut j = open(&dir.root());
    for i in 0..50 {
        let payload = vec![i as u8; 200 + i];
        let c = cmd(
            &format!("k{i}"),
            "s",
            ExpectedVersion::Any,
            vec![event("e", &payload, vec![])],
        );
        j.append(c).expect("append");
    }
    let (expected, head) = rebuild(&j);
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    for _ in 0..20 {
                        assert_eq!(rebuild(&j), (expected.clone(), head));
                        j.verify().expect("verify");
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("reader thread");
        }
    });
}

#[test]
fn one_writer_per_directory() {
    let dir = Dir::new("lock");
    let root = dir.root();
    let j = open(&root);
    assert!(matches!(
        Journal::open(&root),
        Err(JournalError::Locked { .. })
    ));
    drop(j);
    open(&root);
}

#[test]
fn foreign_layout_is_refused() {
    let dir = Dir::new("layout");
    let root = dir.root();
    fs::create_dir(&root).expect("mkdir");
    fs::write(root.join("FORMAT"), b"something else\n").expect("marker");
    assert!(matches!(
        Journal::open(&root),
        Err(JournalError::UnsupportedLayout { .. })
    ));
}

#[test]
fn missing_parent_is_refused() {
    let dir = Dir::new("parent");
    let root = dir.0.join("absent").join("j");
    assert!(matches!(Journal::open(&root), Err(JournalError::Io(_))));
    assert!(!root.exists());
}
