//! Applications in a real journal: once per identity, rebuilt equally, forgeries refused.

mod common;

use common::*;
use continuum_application::*;
use continuum_journal::{
    Command, CommandKey, EventKind, ExpectedVersion, Journal, JournalError, NewEvent,
    RecordedEvent, StreamId,
};
use continuum_ports::EvidenceRef;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

static NEXT: AtomicU32 = AtomicU32::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("continuum-application-{}-{n}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
    fn journal(&self, name: &str) -> Journal {
        Journal::open(self.0.join(name)).expect("open journal").0
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// One attempt per outcome, then two retries: of the stale one and the failed one.
fn every_outcome(f: &Fixture) -> Vec<Application> {
    let on_11 = closure(f, &[&f.b], 0x11);
    let on_12 = closure(f, &[&f.b], 0x12);
    let run = |tool: &str, base: u8, report: Report| {
        let strategy = Strategy::new("exact-path", tool).expect("strategy");
        Attempt::begin(&on_11, strategy, actor())
            .finish(&commit(base), report)
            .expect("finish")
    };
    let conflicts = vec![conflict(f, b"src/z.rs"), conflict(f, b"src/a.rs")];
    let stale = run("git 1", 0x12, applied());
    let conflicted = run("git 2", 0x11, Report::Conflicted(conflicts));
    let failed = run("git 3", 0x11, Report::Failed("git exited 128".into()));
    let done = run("git 4", 0x11, applied());
    let rebased = stale.retry(policy(3), &on_12, actor()).expect("retry");
    let rebased = rebased.finish(&commit(0x12), applied()).expect("finish");
    let again = failed.retry(policy(3), &on_11, actor()).expect("retry");
    let again = again
        .finish(&commit(0x11), Report::Failed("again".into()))
        .expect("finish");
    vec![stale, conflicted, failed, done, rebased, again]
}

fn events(journal: &Journal) -> Vec<RecordedEvent> {
    let mut all = Vec::new();
    journal
        .replay(continuum_journal::Cursor::START, |e| {
            all.push(e.clone());
            Ok::<(), ()>(())
        })
        .expect("replay");
    all
}

fn append(journal: &mut Journal, stream: &str, schema: u16, payload: Vec<u8>) -> u64 {
    let command = Command {
        key: CommandKey::new(format!("forged-{}", journal.head().seq)).expect("key"),
        stream: StreamId::new(stream).expect("stream"),
        expected: ExpectedVersion::Any,
        events: vec![NewEvent {
            kind: EventKind::new(EVENT_KIND).expect("kind"),
            schema,
            artifacts: Vec::new(),
            payload,
        }],
    };
    journal.append(command).expect("append").first_seq
}

#[test]
fn every_outcome_is_recorded_once_and_rebuilt_equally() {
    let f = fixture();
    let dir = Dir::new();
    let mut journal = dir.journal("j");
    let mut store = Applications::load(&journal).expect("load");
    let all = every_outcome(&f);
    for (n, application) in (1u64..).zip(&all) {
        let seq = store.record(&mut journal, application).expect("record");
        assert_eq!(seq, n);
        let again = store.record(&mut journal, application).expect("repeat");
        assert_eq!(again, n, "recording again writes nothing");
    }
    assert_eq!(journal.head().seq, all.len() as u64);

    drop(journal);
    let mut journal = dir.journal("j");
    let mut rebuilt = Applications::load(&journal).expect("reload");
    assert_eq!(rebuilt, store);
    assert!(rebuilt.rejected().is_empty());
    assert_eq!(rebuilt.iter().count(), all.len());
    for (n, application) in (1u64..).zip(&all) {
        let recorded = rebuilt.get(application.id()).expect("recorded");
        assert_eq!((&recorded.application, recorded.seq), (application, n));
        let again = rebuilt.record(&mut journal, application).expect("repeat");
        assert_eq!(again, n, "a restart does not record twice");
    }
    assert_eq!(journal.head().seq, all.len() as u64);
}

#[test]
fn an_attempt_ends_once() {
    let f = fixture();
    let dir = Dir::new();
    let mut journal = dir.journal("j");
    let mut store = Applications::load(&journal).expect("load");
    let on_11 = closure(&f, &[&f.b], 0x11);
    let end = |report| {
        Attempt::begin(&on_11, strategy(), actor())
            .finish(&commit(0x11), report)
            .expect("finish")
    };
    let failed = end(Report::Failed("disk full".into()));
    store.record(&mut journal, &failed).expect("record");
    let refused = store.record(&mut journal, &end(applied()));
    assert!(matches!(refused, Err(StoreError::OutcomeConflict(id)) if id == *failed.id()));
    assert_eq!(journal.head().seq, 1);
}

#[test]
fn a_retry_needs_the_attempt_it_retries() {
    let f = fixture();
    let dir = Dir::new();
    let mut journal = dir.journal("j");
    let mut store = Applications::load(&journal).expect("load");
    let all = every_outcome(&f);
    let (stale, rebased) = (&all[0], &all[4]);
    let refused = store.record(&mut journal, rebased);
    assert!(matches!(refused, Err(StoreError::UnrecordedRetry(id)) if id == *rebased.id()));
    assert_eq!(journal.head().seq, 0);
    store.record(&mut journal, stale).expect("first");
    store.record(&mut journal, rebased).expect("then its retry");
}

#[test]
fn forged_events_are_refused_and_do_not_block_the_real_record() {
    let f = fixture();
    let dir = Dir::new();
    let all = every_outcome(&f);
    // The genuine events, to forge from.
    let mut honest = dir.journal("honest");
    let mut store = Applications::load(&honest).expect("load");
    for application in &all {
        store.record(&mut honest, application).expect("record");
    }
    let genuine = events(&honest);
    let stream = |n: usize| genuine[n].stream.as_str();
    let payload = |n: usize| genuine[n].payload.clone();

    let mut journal = dir.journal("forged");
    let mut altered = payload(3);
    altered[4] ^= 1; // the repository's first byte: other inputs, another identity
    let mut trailing = payload(3);
    trailing.push(0);
    let truncated = payload(3)[..payload(3).len() - 1].to_vec();
    let forged = [
        append(&mut journal, stream(3), 1, altered),
        append(&mut journal, stream(3), 1, trailing),
        append(&mut journal, stream(3), 1, truncated),
        append(&mut journal, stream(3), 2, payload(3)),
        append(&mut journal, stream(2), 1, payload(3)),
        append(&mut journal, "promotion/op", 1, payload(3)),
        // A retry whose predecessor is not recorded.
        append(&mut journal, stream(4), 1, payload(4)),
    ];
    let mut store = Applications::load(&journal).expect("load");
    assert_eq!(store.rejected(), forged);
    assert_eq!(store.iter().count(), 0);

    for application in &all {
        store.record(&mut journal, application).expect("record");
    }
    assert_eq!(store.iter().count(), all.len());
    // A second record of one identity, even a well-formed one, is refused.
    let twice = append(&mut journal, stream(3), 1, payload(3));
    let store = Applications::load(&journal).expect("load");
    assert_eq!(store.rejected().last(), Some(&twice));
    assert_eq!(store.iter().count(), all.len());
}

#[test]
fn a_damaged_payload_is_never_read_as_the_same_application() {
    let f = fixture();
    let dir = Dir::new();
    let mut honest = dir.journal("honest");
    let mut store = Applications::load(&honest).expect("load");
    let conflicted = &every_outcome(&f)[1];
    store.record(&mut honest, conflicted).expect("record");
    let genuine = &events(&honest)[0];
    let mut journal = dir.journal("cut");
    let cuts = genuine.payload.len();
    for cut in 0..cuts {
        let bytes = genuine.payload[..cut].to_vec();
        append(&mut journal, genuine.stream.as_str(), 1, bytes);
    }
    let store = Applications::load(&journal).expect("load");
    assert_eq!(store.rejected().len(), cuts);
}

#[test]
fn a_record_too_large_for_the_journal_is_refused_whole() {
    let f = fixture();
    let dir = Dir::new();
    let mut journal = dir.journal("j");
    let mut store = Applications::load(&journal).expect("load");
    // 600,000 references of 32 bytes: over the 16 MiB body limit.
    let huge = Attempt::begin(&closure(&f, &[&f.b], 0x11), strategy(), actor())
        .finish(
            &commit(0x11),
            Report::Applied {
                tree: commit(0x99),
                evidence: vec![EvidenceRef([5; 32]); 600_000],
            },
        )
        .expect("finish");
    let refused = store.record(&mut journal, &huge);
    assert!(matches!(
        refused,
        Err(StoreError::Journal(JournalError::Invalid(_)))
    ));
    assert_eq!(journal.head().seq, 0);
}
