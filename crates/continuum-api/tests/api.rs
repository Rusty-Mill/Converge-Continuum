use continuum_api::*;
use continuum_kernel::*;
use continuum_store::{LocalChangeStore, Publication, StoreError};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Barrier},
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

type Api = ChangeApi<LocalChangeStore, LocalCommandLog>;

/// A unique scratch directory removed on drop.
struct Scratch(PathBuf);
impl Scratch {
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("cc-api-{name}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).expect("scratch dir");
        Self(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
    /// Open (or reopen, simulating a restart) the API over this directory.
    fn open(&self) -> Api {
        ChangeApi::new(
            LocalChangeStore::open(self.0.join("store")).expect("store"),
            LocalCommandLog::open(self.0.join("log")).expect("log"),
        )
    }
    fn log(&self) -> LocalCommandLog {
        LocalCommandLog::open(self.0.join("log")).expect("log")
    }
    fn store(&self) -> LocalChangeStore {
        LocalChangeStore::open(self.0.join("store")).expect("store")
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn key(text: &str) -> IdempotencyKey {
    IdempotencyKey::new(text).expect("key")
}

fn draft(seed: u8, parents: &[&ChangeId]) -> WorkingChange {
    WorkingChange {
        base: GitBase {
            repository: "repo:example".into(),
            revision: GitObjectId::Sha1([0x11; 20]),
            tree: GitObjectId::Sha1([0x22; 20]),
        },
        modifications: vec![Modification {
            path: GitPath::new(*b"src/lib.rs").expect("path"),
            before: None,
            after: Some(FileState {
                mode: FileMode::Regular,
                object: GitObjectId::Sha1([seed; 20]),
            }),
        }],
        parents: parents.iter().map(|&p| p.clone()).collect(),
        dependencies: vec![],
        provenance: Provenance {
            actor: "agent:test".into(),
            work_items: vec!["mill:895".into()],
        },
        annotations: Annotations::default(),
    }
}

fn expected_id(d: &WorkingChange) -> ChangeId {
    d.publish().expect("valid draft").id().clone()
}

#[test]
fn draft_publish_get_verify_end_to_end() {
    let scratch = Scratch::new("e2e");
    let api = scratch.open();
    let d = draft(1, &[]);
    let receipt = api.publish(&key("k1"), &d).expect("publish");
    assert_eq!(
        receipt,
        Receipt {
            id: expected_id(&d),
            command: Command::Accepted,
            publication: Publication::Created,
        }
    );
    let read = api.get(&receipt.id).expect("get");
    assert_eq!(read, d.publish().expect("publish"));
    let verified = api.verify(&receipt.id).expect("verify");
    assert_eq!(verified.id(), &receipt.id);
    assert_eq!(verified.schema_version(), SCHEMA_VERSION);
    assert_eq!(verified.hash_algorithm(), HASH_SHA256);
    assert_eq!(verified.provenance(), &d.provenance);
    assert_eq!(verified.base(), &d.base);
    assert_eq!(verified.change().canonical_bytes(), read.canonical_bytes());
    assert_eq!(api.lookup(&key("k1")).expect("lookup"), Some(receipt.id));
    assert_eq!(api.lookup(&key("unused")).expect("lookup"), None);
}

#[test]
fn same_key_same_draft_replays_across_restart() {
    let scratch = Scratch::new("replay");
    let d = draft(1, &[]);
    let first = scratch.open().publish(&key("k1"), &d).expect("publish");
    let mut annotated = d.clone();
    annotated.annotations.note = "retry with different annotations".into();
    for retry in [&d, &annotated] {
        let replay = scratch.open().publish(&key("k1"), retry).expect("replay");
        assert_eq!(replay.id, first.id);
        assert_eq!(replay.command, Command::Replayed);
        assert_eq!(replay.publication, Publication::AlreadyPresent);
    }
}

#[test]
fn reused_key_with_different_draft_conflicts_and_publishes_nothing() {
    let scratch = Scratch::new("conflict");
    let first = scratch
        .open()
        .publish(&key("k1"), &draft(1, &[]))
        .expect("publish");
    let other = draft(2, &[]);
    for api in [scratch.open(), scratch.open()] {
        match api.publish(&key("k1"), &other) {
            Err(ApiError::KeyConflict {
                key: k,
                bound,
                requested,
            }) => {
                assert_eq!(k, key("k1"));
                assert_eq!(bound, first.id);
                assert_eq!(requested, expected_id(&other));
            }
            other => panic!("expected KeyConflict, got {other:?}"),
        }
        assert!(matches!(
            api.get(&expected_id(&other)),
            Err(ApiError::UnknownChange(_))
        ));
    }
}

#[test]
fn different_keys_with_same_content_deduplicate_by_identity() {
    let scratch = Scratch::new("dedup");
    let api = scratch.open();
    let d = draft(1, &[]);
    let a = api.publish(&key("a"), &d).expect("a");
    let b = api.publish(&key("b"), &d).expect("b");
    assert_eq!(a.id, b.id);
    assert_eq!(
        (a.command, a.publication),
        (Command::Accepted, Publication::Created)
    );
    assert_eq!(
        (b.command, b.publication),
        (Command::Accepted, Publication::AlreadyPresent)
    );
}

#[test]
fn unknown_ids_are_explicit_errors() {
    let scratch = Scratch::new("unknown");
    let api = scratch.open();
    let id = expected_id(&draft(9, &[]));
    assert!(matches!(api.get(&id), Err(ApiError::UnknownChange(ref u)) if u == &id));
    assert!(matches!(api.verify(&id), Err(ApiError::UnknownChange(ref u)) if u == &id));
}

#[test]
fn invalid_draft_binds_no_key() {
    let scratch = Scratch::new("invalid");
    let api = scratch.open();
    let mut bad = draft(1, &[]);
    bad.modifications.clear();
    assert!(matches!(
        api.publish(&key("k1"), &bad),
        Err(ApiError::InvalidDraft(Error::InvalidModification))
    ));
    assert_eq!(api.lookup(&key("k1")).expect("lookup"), None);
    let good = api.publish(&key("k1"), &draft(1, &[])).expect("publish");
    assert_eq!(good.command, Command::Accepted);
}

#[test]
fn missing_parent_failure_is_retryable_under_the_same_key() {
    let scratch = Scratch::new("missing");
    let api = scratch.open();
    let parent = draft(1, &[]);
    let parent_id = expected_id(&parent);
    let child = draft(2, &[&parent_id]);
    assert!(matches!(
        api.publish(&key("child"), &child),
        Err(ApiError::Store(StoreError::MissingReference { .. }))
    ));
    // The key now names this command; another draft cannot take it.
    assert!(matches!(
        api.publish(&key("child"), &draft(3, &[])),
        Err(ApiError::KeyConflict { .. })
    ));
    api.publish(&key("parent"), &parent).expect("parent");
    let retried = scratch
        .open()
        .publish(&key("child"), &child)
        .expect("child");
    assert_eq!(
        (retried.command, retried.publication),
        (Command::Replayed, Publication::Created)
    );
    let verified = api.verify(&retried.id).expect("verify");
    assert_eq!(verified.change().manifest().parents(), &[parent_id]);
}

#[test]
fn interrupted_publication_after_binding_completes_on_replay() {
    let scratch = Scratch::new("interrupted");
    let d = draft(1, &[]);
    let id = expected_id(&d);
    // Crash between binding and the store write: only the binding exists.
    assert_eq!(
        scratch.log().bind(&key("k1"), &id).expect("bind"),
        Bound::New
    );
    let api = scratch.open();
    assert!(matches!(api.get(&id), Err(ApiError::UnknownChange(_))));
    let replay = api.publish(&key("k1"), &d).expect("replay");
    assert_eq!(
        (replay.command, replay.publication),
        (Command::Replayed, Publication::Created)
    );
    api.verify(&id).expect("verify");
}

#[test]
fn tampered_change_is_reported_and_left_unchanged() {
    let scratch = Scratch::new("tamper");
    let api = scratch.open();
    let d = draft(1, &[]);
    let receipt = api.publish(&key("k1"), &d).expect("publish");
    let path = scratch.store().object_path(&receipt.id);
    let mut bytes = fs::read(&path).expect("object");
    let last = bytes.len() - 1;
    bytes[last] ^= 0x01;
    fs::write(&path, &bytes).expect("tamper");

    let api = scratch.open();
    let corrupt = |r: Result<(), ApiError>| matches!(r, Err(ApiError::Store(StoreError::Corrupt { ref id, .. })) if id == &receipt.id);
    assert!(corrupt(api.get(&receipt.id).map(drop)));
    assert!(corrupt(api.verify(&receipt.id).map(drop)));
    assert!(corrupt(api.publish(&key("k1"), &d).map(drop)));
    assert!(corrupt(api.publish(&key("k2"), &d).map(drop)));
    assert_eq!(fs::read(&path).expect("object"), bytes, "no silent repair");
}

#[test]
fn verify_rejects_a_change_whose_parent_was_removed() {
    let scratch = Scratch::new("broken");
    let api = scratch.open();
    let parent = api.publish(&key("p"), &draft(1, &[])).expect("parent");
    let child = api
        .publish(&key("c"), &draft(2, &[&parent.id]))
        .expect("child");
    fs::remove_file(scratch.store().object_path(&parent.id)).expect("remove parent");
    api.get(&child.id).expect("child bytes still verify");
    match api.verify(&child.id) {
        Err(ApiError::BrokenReference { change, missing }) => {
            assert_eq!((change, missing), (child.id, parent.id));
        }
        other => panic!("expected BrokenReference, got {other:?}"),
    }
}

#[test]
fn tampered_key_record_is_corrupt_on_every_use() {
    let scratch = Scratch::new("tamper-key");
    let d = draft(1, &[]);
    scratch.open().publish(&key("k1"), &d).expect("publish");
    let path = scratch.log().record_path(&key("k1"));
    let mut bytes = fs::read(&path).expect("record");
    // Point the record at another change: the checksum must catch it.
    let digest_at = bytes.len() - 64;
    bytes[digest_at] ^= 0x01;
    fs::write(&path, &bytes).expect("tamper");
    let api = scratch.open();
    let corrupt =
        |r: Result<(), ApiError>| matches!(r, Err(ApiError::Log(LogError::Corrupt { .. })));
    assert!(corrupt(api.publish(&key("k1"), &d).map(drop)));
    assert!(corrupt(api.lookup(&key("k1")).map(drop)));
    assert_eq!(fs::read(&path).expect("record"), bytes, "no silent repair");
}

#[test]
fn foreign_log_layout_is_rejected() {
    let scratch = Scratch::new("layout");
    let root = scratch.path().join("log");
    fs::create_dir(&root).expect("dir");
    fs::write(root.join("FORMAT"), b"something else\n").expect("marker");
    assert!(matches!(
        LocalCommandLog::open(&root),
        Err(LogError::UnsupportedLayout { .. })
    ));
    assert!(matches!(
        LocalCommandLog::open(scratch.path().join("absent").join("log")),
        Err(LogError::Io { .. })
    ));
}

#[test]
fn concurrent_retries_of_one_key_accept_exactly_once() {
    let scratch = Scratch::new("concurrent");
    let api = Arc::new(scratch.open());
    let d = draft(1, &[]);
    let barrier = Arc::new(Barrier::new(8));
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let (api, d, barrier) = (Arc::clone(&api), d.clone(), Arc::clone(&barrier));
            thread::spawn(move || {
                barrier.wait();
                api.publish(&key("k1"), &d).expect("publish")
            })
        })
        .collect();
    let receipts: Vec<Receipt> = handles
        .into_iter()
        .map(|h| h.join().expect("thread"))
        .collect();
    let accepted = receipts
        .iter()
        .filter(|r| r.command == Command::Accepted)
        .count();
    assert_eq!(accepted, 1);
    assert!(receipts.iter().all(|r| r.id == expected_id(&d)));
}

#[test]
fn concurrent_different_drafts_on_one_key_bind_exactly_one() {
    let scratch = Scratch::new("race");
    let barrier = Arc::new(Barrier::new(8));
    let handles: Vec<_> = (0..8u8)
        .map(|seed| {
            let api = scratch.open();
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                api.publish(&key("k1"), &draft(seed + 1, &[]))
            })
        })
        .collect();
    let results: Vec<_> = handles
        .into_iter()
        .map(|h| h.join().expect("thread"))
        .collect();
    let winners: Vec<_> = results.iter().filter_map(|r| r.as_ref().ok()).collect();
    assert_eq!(winners.len(), 1);
    let conflicts = results
        .iter()
        .filter(
            |r| matches!(r, Err(ApiError::KeyConflict { bound, .. }) if bound == &winners[0].id),
        )
        .count();
    assert_eq!(conflicts, 7);
    assert_eq!(
        scratch.open().lookup(&key("k1")).expect("lookup"),
        Some(winners[0].id.clone())
    );
}
