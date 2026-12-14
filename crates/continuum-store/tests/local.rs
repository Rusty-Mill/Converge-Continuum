use continuum_kernel::*;
use continuum_store::*;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Barrier},
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

/// A unique scratch directory removed on drop.
struct Scratch(PathBuf);
impl Scratch {
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("cc-store-{name}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).expect("scratch dir");
        Self(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn change(seed: u8, parents: &[&PublishedChange], deps: &[&PublishedChange]) -> PublishedChange {
    WorkingChange {
        base: GitBase {
            repository: "repo:example".into(),
            revision: GitObjectId::Sha1([0x11; 20]),
            tree: GitObjectId::Sha1([0x22; 20]),
        },
        modifications: vec![Modification {
            path: GitPath::new(*b"bin/\xff\n").expect("path"),
            before: None,
            after: Some(FileState {
                mode: FileMode::Regular,
                object: GitObjectId::Sha1([seed; 20]),
            }),
        }],
        parents: parents.iter().map(|p| p.id().clone()).collect(),
        dependencies: deps
            .iter()
            .map(|d| Dependency {
                change: d.id().clone(),
                kind: DependencyKind::Required,
            })
            .collect(),
        provenance: Provenance {
            actor: "agent:test".into(),
            work_items: vec!["mill:894".into()],
        },
        annotations: Annotations::default(),
    }
    .publish()
    .expect("publish")
}

fn open(scratch: &Scratch) -> LocalChangeStore {
    LocalChangeStore::open(scratch.path().join("store")).expect("open")
}

#[test]
fn publish_then_read_returns_exact_verified_bytes() {
    let scratch = Scratch::new("roundtrip");
    let store = open(&scratch);
    let c = change(1, &[], &[]);
    assert_eq!(store.publish(&c).expect("publish"), Publication::Created);
    let path = store.object_path(c.id());
    assert_eq!(fs::read(&path).expect("object"), c.canonical_bytes());
    let first = store.get(c.id()).expect("get").expect("present");
    let second = store.get(c.id()).expect("get").expect("present");
    assert_eq!(first, c);
    assert_eq!(first, second);
    assert!(store.get(change(2, &[], &[]).id()).expect("get").is_none());
}

#[test]
fn republish_is_idempotent_and_never_rewrites() {
    let scratch = Scratch::new("idempotent");
    let store = open(&scratch);
    let c = change(1, &[], &[]);
    store.publish(&c).expect("publish");
    let before = fs::metadata(store.object_path(c.id()))
        .and_then(|m| m.modified())
        .expect("mtime");
    assert_eq!(
        store.publish(&c).expect("again"),
        Publication::AlreadyPresent
    );
    let after = fs::metadata(store.object_path(c.id()))
        .and_then(|m| m.modified())
        .expect("mtime");
    assert_eq!(before, after);
    assert!(store.scan().expect("scan").pending_staging.is_empty());
}

#[test]
fn restart_preserves_objects_and_layout() {
    let scratch = Scratch::new("restart");
    let parent = change(1, &[], &[]);
    let child = change(2, &[&parent], &[]);
    {
        let store = open(&scratch);
        store.publish(&parent).expect("parent");
        store.publish(&child).expect("child");
    }
    let store = open(&scratch);
    assert_eq!(store.get(child.id()).expect("get"), Some(child.clone()));
    let report = store.scan().expect("scan");
    assert!(report.is_clean(), "{report:?}");
    let mut expected = vec![parent.id().clone(), child.id().clone()];
    expected.sort();
    assert_eq!(report.verified, expected);
}

#[test]
fn references_must_be_stored_first() {
    let scratch = Scratch::new("refs");
    let store = open(&scratch);
    let parent = change(1, &[], &[]);
    let dep = change(2, &[], &[]);
    let child = change(3, &[&parent], &[&dep]);
    match store.publish(&child) {
        Err(StoreError::MissingReference { change, missing }) => {
            assert_eq!(&change, child.id());
            assert_eq!(&missing, parent.id());
        }
        other => panic!("expected missing parent, got {other:?}"),
    }
    store.publish(&parent).expect("parent");
    assert!(matches!(
        store.publish(&child),
        Err(StoreError::MissingReference { missing, .. }) if &missing == dep.id()
    ));
    assert!(!store.object_path(child.id()).exists());
    store.publish(&dep).expect("dep");
    assert_eq!(store.publish(&child).expect("child"), Publication::Created);
}

#[test]
fn corrupt_reference_target_blocks_publication() {
    let scratch = Scratch::new("corrupt-ref");
    let store = open(&scratch);
    let parent = change(1, &[], &[]);
    store.publish(&parent).expect("parent");
    fs::write(store.object_path(parent.id()), b"junk").expect("damage");
    assert!(matches!(
        store.publish(&change(2, &[&parent], &[])),
        Err(StoreError::Corrupt { .. })
    ));
}

#[test]
fn corruption_is_detected_and_never_repaired_silently() {
    let scratch = Scratch::new("corrupt");
    let store = open(&scratch);
    let c = change(1, &[], &[]);
    store.publish(&c).expect("publish");
    let path = store.object_path(c.id());
    let good = c.canonical_bytes().to_vec();

    let mut damaged = Vec::new();
    damaged.push(good[..good.len() - 1].to_vec()); // truncated
    let mut flipped = good.clone();
    flipped[good.len() / 2] ^= 0x01;
    damaged.push(flipped); // bit flip
    damaged.push(change(2, &[], &[]).canonical_bytes().to_vec()); // valid bytes, wrong ID
    damaged.push(Vec::new()); // empty

    for bytes in damaged {
        fs::write(&path, &bytes).expect("damage");
        assert!(
            matches!(store.get(c.id()), Err(StoreError::Corrupt { ref id, .. }) if id == c.id())
        );
        assert!(matches!(store.publish(&c), Err(StoreError::Corrupt { .. })));
        assert_eq!(
            fs::read(&path).expect("unchanged"),
            bytes,
            "no silent repair"
        );
        let report = store.scan().expect("scan");
        assert!(!report.is_clean());
        assert_eq!(report.corrupt.len(), 1);
        assert!(report.verified.is_empty());
    }
}

#[test]
fn interrupted_publication_leaves_no_visible_object() {
    let scratch = Scratch::new("interrupted");
    let store = open(&scratch);
    let c = change(1, &[], &[]);
    // A crash after staging but before linking: partial bytes in tmp/ only.
    let staged = store.root().join("tmp").join("crashed.tmp");
    fs::write(&staged, &c.canonical_bytes()[..10]).expect("stage");
    assert!(store.get(c.id()).expect("get").is_none());
    let report = store.scan().expect("scan");
    assert!(report.is_clean());
    assert!(report.verified.is_empty());
    assert_eq!(report.pending_staging, vec![staged.clone()]);
    // Retrying publishes normally and leaves the leftover for an explicit policy.
    drop(store);
    let store = open(&scratch);
    assert_eq!(store.publish(&c).expect("retry"), Publication::Created);
    assert!(staged.exists());
    // A crash after linking but before removing the staging file is also harmless.
    let linked = store.root().join("tmp").join("linked.tmp");
    fs::write(&linked, c.canonical_bytes()).expect("stage");
    assert_eq!(
        store.publish(&c).expect("again"),
        Publication::AlreadyPresent
    );
    assert!(store.scan().expect("scan").is_clean());
}

#[test]
fn concurrent_writers_publish_exactly_once() {
    const WRITERS: usize = 8;
    let scratch = Scratch::new("concurrent");
    let root = scratch.path().join("store");
    let shared = change(1, &[], &[]);
    let barrier = Arc::new(Barrier::new(WRITERS));
    let handles: Vec<_> = (0..WRITERS)
        .map(|n| {
            let (root, shared, barrier) = (root.clone(), shared.clone(), barrier.clone());
            thread::spawn(move || {
                barrier.wait();
                // Separate instances model separate processes racing on one directory.
                let store = LocalChangeStore::open(&root).expect("open");
                let own = change(10 + n as u8, &[], &[]);
                let same = store.publish(&shared).expect("shared");
                assert_eq!(store.publish(&own).expect("own"), Publication::Created);
                same
            })
        })
        .collect();
    let outcomes: Vec<Publication> = handles
        .into_iter()
        .map(|h| h.join().expect("writer"))
        .collect();
    let created = outcomes
        .iter()
        .filter(|p| **p == Publication::Created)
        .count();
    assert_eq!(created, 1, "{outcomes:?}");
    let store = LocalChangeStore::open(&root).expect("open");
    let report = store.scan().expect("scan");
    assert!(report.is_clean(), "{report:?}");
    assert_eq!(report.verified.len(), WRITERS + 1);
    assert!(report.pending_staging.is_empty());
}

#[test]
fn shared_instance_is_thread_safe() {
    let scratch = Scratch::new("shared");
    let store = Arc::new(open(&scratch));
    let c = change(1, &[], &[]);
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let (store, c) = (store.clone(), c.clone());
            thread::spawn(move || store.publish(&c).expect("publish"))
        })
        .collect();
    let created = handles
        .into_iter()
        .map(|h| h.join().expect("writer"))
        .filter(|p| *p == Publication::Created)
        .count();
    assert_eq!(created, 1);
}

#[test]
fn scan_reports_dangling_references_and_stray_entries() {
    let scratch = Scratch::new("scan");
    let store = open(&scratch);
    let parent = change(1, &[], &[]);
    let child = change(2, &[&parent], &[]);
    store.publish(&parent).expect("parent");
    store.publish(&child).expect("child");
    // External damage: the parent disappears and foreign files appear.
    fs::remove_file(store.object_path(parent.id())).expect("remove");
    let fan = store
        .object_path(child.id())
        .parent()
        .expect("fan")
        .to_path_buf();
    fs::write(fan.join("not-an-object"), b"x").expect("stray");
    fs::write(fan.parent().expect("shards").join("ZZ"), b"x").expect("stray");
    let report = store.scan().expect("scan");
    assert!(!report.is_clean());
    assert_eq!(
        report.dangling,
        vec![Reference {
            from: child.id().clone(),
            to: parent.id().clone()
        }]
    );
    assert_eq!(report.stray.len(), 2);
    assert_eq!(report.verified, vec![child.id().clone()]);
}

#[test]
fn foreign_layout_is_rejected() {
    let scratch = Scratch::new("layout");
    let root = scratch.path().join("store");
    open(&scratch);
    fs::write(root.join("FORMAT"), b"something else\n").expect("marker");
    assert!(matches!(
        LocalChangeStore::open(&root),
        Err(StoreError::UnsupportedLayout { .. })
    ));
}

#[test]
fn missing_root_parent_is_rejected_without_creating_ancestors() {
    let scratch = Scratch::new("nested");
    let missing = scratch.path().join("a");
    let root = missing.join("b").join("store");
    assert!(matches!(
        LocalChangeStore::open(&root),
        Err(StoreError::Io { ref path, .. }) if path == &missing.join("b")
    ));
    assert!(!missing.exists(), "no ancestor may be created");
    fs::create_dir_all(missing.join("b")).expect("caller-created parent");
    let store = LocalChangeStore::open(&root).expect("open");
    assert_eq!(
        store.publish(&change(1, &[], &[])).expect("publish"),
        Publication::Created
    );
}
