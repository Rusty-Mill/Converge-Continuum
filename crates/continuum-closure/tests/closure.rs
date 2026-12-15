use continuum_closure::*;
use continuum_kernel::*;
use continuum_store::{ChangeStore, LocalChangeStore, Publication, StoreError};
use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

const REPO: &str = "repo:example";

/// In-memory port with no reference checks, so tests can model missing objects and
/// a faulty adapter that answers one ID with another change.
#[derive(Default)]
struct Memory(Mutex<BTreeMap<ChangeId, PublishedChange>>);
impl Memory {
    fn with(changes: &[&PublishedChange]) -> Self {
        let memory = Self::default();
        for change in changes {
            memory.plant(change.id(), change);
        }
        memory
    }
    fn plant(&self, id: &ChangeId, change: &PublishedChange) {
        self.0
            .lock()
            .expect("lock")
            .insert(id.clone(), change.clone());
    }
}
impl ChangeStore for Memory {
    fn publish(&self, change: &PublishedChange) -> Result<Publication, StoreError> {
        self.plant(change.id(), change);
        Ok(Publication::Created)
    }
    fn get(&self, id: &ChangeId) -> Result<Option<PublishedChange>, StoreError> {
        Ok(self.0.lock().expect("lock").get(id).cloned())
    }
}

/// A unique scratch directory removed on drop.
struct Scratch(PathBuf);
impl Scratch {
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("cc-closure-{name}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).expect("scratch dir");
        Self(dir)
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

fn required(id: &PublishedChange) -> Dependency {
    Dependency {
        change: id.id().clone(),
        kind: DependencyKind::Required,
    }
}
fn optional(id: &PublishedChange) -> Dependency {
    Dependency {
        change: id.id().clone(),
        kind: DependencyKind::Optional,
    }
}

fn change_in(repository: &str, sha256: bool, seed: u8, deps: &[Dependency]) -> PublishedChange {
    let object = |b: u8| {
        if sha256 {
            GitObjectId::Sha256([b; 32])
        } else {
            GitObjectId::Sha1([b; 20])
        }
    };
    WorkingChange {
        base: GitBase {
            repository: repository.into(),
            revision: object(0x11),
            tree: object(0x22),
        },
        modifications: vec![Modification {
            path: GitPath::new(format!("src/c{seed}.rs").into_bytes()).expect("path"),
            before: None,
            after: Some(FileState {
                mode: FileMode::Regular,
                object: object(seed),
            }),
        }],
        parents: vec![],
        dependencies: deps.to_vec(),
        provenance: Provenance {
            actor: "agent:test".into(),
            work_items: vec!["mill:984".into()],
        },
        annotations: Annotations::default(),
    }
    .publish()
    .expect("valid draft")
}

fn change(seed: u8, deps: &[Dependency]) -> PublishedChange {
    change_in(REPO, false, seed, deps)
}

fn target() -> Target {
    Target {
        repository: REPO.into(),
        revision: GitObjectId::Sha1([0x33; 20]),
    }
}

fn ids(closure: &Closure) -> Vec<ChangeId> {
    closure.members().iter().map(|c| c.id().clone()).collect()
}

/// Every member's dependencies that are members come earlier.
fn assert_dependency_order(closure: &Closure) {
    let order = ids(closure);
    for (position, member) in closure.members().iter().enumerate() {
        for dependency in member.manifest().dependencies() {
            if let Some(at) = order.iter().position(|id| id == &dependency.change) {
                assert!(at < position, "dependency after dependent");
            }
        }
    }
}

#[test]
fn chain_resolves_dependencies_first() {
    let a = change(1, &[]);
    let b = change(2, &[required(&a)]);
    let c = change(3, &[required(&b)]);
    let store = Memory::with(&[&a, &b, &c]);
    let closure = resolve(&store, &target(), &[c.id().clone()]).expect("resolve");
    assert_eq!(
        ids(&closure),
        vec![a.id().clone(), b.id().clone(), c.id().clone()]
    );
    assert_eq!(closure.roots(), &[c.id().clone()]);
    assert_eq!(closure.target(), &target());
    assert!(closure.deferred().is_empty());
}

#[test]
fn diamond_includes_shared_dependency_once() {
    let d = change(1, &[]);
    let b = change(2, &[required(&d)]);
    let c = change(3, &[required(&d)]);
    let a = change(4, &[required(&b), required(&c)]);
    let store = Memory::with(&[&a, &b, &c, &d]);
    let closure = resolve(&store, &target(), &[a.id().clone()]).expect("resolve");
    let order = ids(&closure);
    assert_eq!(order.len(), 4);
    assert_eq!(order.first(), Some(d.id()));
    assert_eq!(order.last(), Some(a.id()));
    let (lo, hi) = if b.id() < c.id() { (&b, &c) } else { (&c, &b) };
    assert_eq!(&order[1..3], &[lo.id().clone(), hi.id().clone()]);
    assert_dependency_order(&closure);
}

#[test]
fn unrelated_roots_resolve_independently_and_together() {
    let c1 = change(1, &[]);
    let c2 = change(2, &[required(&c1)]);
    let c3 = change(3, &[]);
    let store = Memory::with(&[&c1, &c2, &c3]);
    let t1 = resolve(&store, &target(), &[c2.id().clone()]).expect("t1");
    let t2 = resolve(&store, &target(), &[c3.id().clone()]).expect("t2");
    assert_eq!(ids(&t1), vec![c1.id().clone(), c2.id().clone()]);
    assert_eq!(ids(&t2), vec![c3.id().clone()]);
    let both = resolve(&store, &target(), &[c3.id().clone(), c2.id().clone()]).expect("both");
    assert_eq!(both.members().len(), 3);
    assert_dependency_order(&both);
}

#[test]
fn repeat_resolution_is_deterministic() {
    let a = change(1, &[]);
    let b = change(2, &[required(&a)]);
    let c = change(3, &[required(&a), optional(&b)]);
    let roots = [b.id().clone(), c.id().clone()];
    let memory = Memory::with(&[&a, &b, &c]);
    let first = resolve(&memory, &target(), &roots).expect("first");
    let again = resolve(&memory, &target(), &roots).expect("again");
    let permuted = [c.id().clone(), b.id().clone()];
    let swapped = resolve(&memory, &target(), &permuted).expect("swap");
    // A different adapter (on-disk, reference-checked) holding the same changes.
    let scratch = Scratch::new("determinism");
    let local = scratch.store();
    for change in [&a, &b, &c] {
        local.publish(change).expect("publish");
    }
    let adapter = resolve(&local, &target(), &roots).expect("local");
    assert_eq!(first, again);
    assert_eq!(first, swapped);
    assert_eq!(first, adapter);
    assert_eq!(
        first.id().to_string().len(),
        "cc-closure:v1:sha256:".len() + 64
    );
}

#[test]
fn first_failure_is_deterministic() {
    let x = change(1, &[]);
    let y = change(2, &[]);
    let z = change(3, &[]);
    let root = change(4, &[required(&x), required(&y)]);
    let other = change(5, &[required(&z)]);
    let store = Memory::with(&[&root, &other]);
    // Several required changes are missing; the same one is reported every time,
    // whatever the root order.
    let mut reported = Vec::new();
    for roots in [
        [root.id().clone(), other.id().clone()],
        [other.id().clone(), root.id().clone()],
    ] {
        for _ in 0..3 {
            match resolve(&store, &target(), &roots) {
                Err(ClosureError::MissingRequired { change, missing }) => {
                    reported.push((change, missing))
                }
                other => panic!("expected MissingRequired, got {other:?}"),
            }
        }
    }
    assert!([x.id(), y.id(), z.id()].contains(&&reported[0].1));
    assert!(reported.iter().all(|r| r == &reported[0]));
}

#[test]
fn too_many_roots_fail_before_any_read() {
    let roots: Vec<ChangeId> = (0..=MAX_ITEMS as u32)
        .map(|n| {
            let mut digest = [0u8; 32];
            digest[..4].copy_from_slice(&n.to_be_bytes());
            ChangeId::from_parts(1, 1, digest).expect("id")
        })
        .collect();
    assert!(matches!(
        resolve(&Memory::default(), &target(), &roots),
        Err(ClosureError::LimitExceeded)
    ));
}

#[test]
fn identity_binds_target_and_roots() {
    let a = change(1, &[]);
    let b = change(2, &[required(&a)]);
    let store = Memory::with(&[&a, &b]);
    let base = resolve(&store, &target(), &[b.id().clone()]).expect("base");
    let both = resolve(&store, &target(), &[a.id().clone(), b.id().clone()]).expect("both");
    assert_eq!(ids(&base), ids(&both));
    assert_ne!(base.id(), both.id(), "roots are bound");
    let moved = Target {
        revision: GitObjectId::Sha1([0x44; 20]),
        ..target()
    };
    let other = resolve(&store, &moved, &[b.id().clone()]).expect("moved");
    assert_eq!(ids(&base), ids(&other));
    assert_ne!(base.id(), other.id(), "target revision is bound");
}

#[test]
fn missing_required_dependency_fails() {
    let a = change(1, &[]);
    let b = change(2, &[required(&a)]);
    let c = change(3, &[required(&b)]);
    let store = Memory::with(&[&b, &c]);
    match resolve(&store, &target(), &[c.id().clone()]) {
        Err(ClosureError::MissingRequired { change, missing }) => {
            assert_eq!(&change, b.id());
            assert_eq!(&missing, a.id());
        }
        other => panic!("expected MissingRequired, got {other:?}"),
    }
}

#[test]
fn unknown_root_fails() {
    let a = change(1, &[]);
    match resolve(&Memory::default(), &target(), &[a.id().clone()]) {
        Err(ClosureError::UnknownRoot(id)) => assert_eq!(&id, a.id()),
        other => panic!("expected UnknownRoot, got {other:?}"),
    }
}

#[test]
fn invalid_roots_fail() {
    let a = change(1, &[]);
    let store = Memory::with(&[&a]);
    assert!(matches!(
        resolve(&store, &target(), &[]),
        Err(ClosureError::NoRoots)
    ));
    match resolve(&store, &target(), &[a.id().clone(), a.id().clone()]) {
        Err(ClosureError::DuplicateRoot(id)) => assert_eq!(&id, a.id()),
        other => panic!("expected DuplicateRoot, got {other:?}"),
    }
}

#[test]
fn corrupt_stored_dependency_fails_without_repair() {
    let scratch = Scratch::new("corrupt");
    let store = scratch.store();
    let a = change(1, &[]);
    let b = change(2, &[required(&a)]);
    store.publish(&a).expect("publish a");
    store.publish(&b).expect("publish b");
    let path = store.object_path(a.id());
    let mut bytes = fs::read(&path).expect("read");
    let last = bytes.len() - 1;
    bytes[last] ^= 0x01;
    fs::write(&path, &bytes).expect("tamper");
    match resolve(&store, &target(), &[b.id().clone()]) {
        Err(ClosureError::Store(StoreError::Corrupt { id, .. })) => assert_eq!(&id, a.id()),
        other => panic!("expected Corrupt, got {other:?}"),
    }
    assert_eq!(fs::read(&path).expect("reread"), bytes, "left as found");
}

#[test]
fn substituted_read_fails() {
    let a = change(1, &[]);
    let impostor = change(9, &[]);
    let b = change(2, &[required(&a)]);
    let store = Memory::with(&[&b]);
    store.plant(a.id(), &impostor);
    match resolve(&store, &target(), &[b.id().clone()]) {
        Err(ClosureError::Substituted {
            requested,
            returned,
        }) => {
            assert_eq!(&requested, a.id());
            assert_eq!(&returned, impostor.id());
        }
        other => panic!("expected Substituted, got {other:?}"),
    }
}

#[test]
fn optional_dependency_is_deferred_not_pulled_in() {
    let a = change(1, &[]);
    let b = change(2, &[optional(&a)]);
    let deferred = |availability| {
        vec![Deferred {
            change: b.id().clone(),
            optional: a.id().clone(),
            availability,
        }]
    };
    // Absent or present, an optional dependency adds no member.
    for (store, availability) in [
        (Memory::with(&[&b]), Availability::Absent),
        (Memory::with(&[&a, &b]), Availability::Available),
    ] {
        let closure = resolve(&store, &target(), &[b.id().clone()]).expect("resolve");
        assert_eq!(ids(&closure), vec![b.id().clone()]);
        assert_eq!(closure.deferred(), deferred(availability).as_slice());
    }
}

#[test]
fn availability_does_not_change_identity() {
    let a = change(1, &[]);
    let b = change(2, &[optional(&a)]);
    let absent = resolve(&Memory::with(&[&b]), &target(), &[b.id().clone()]).expect("absent");
    let present = resolve(&Memory::with(&[&a, &b]), &target(), &[b.id().clone()]).expect("present");
    assert_eq!(absent.id(), present.id());
    assert_ne!(absent.deferred(), present.deferred());
}

#[test]
fn incompatible_optional_dependency_is_reported_not_fatal() {
    let a = change_in("repo:other", false, 1, &[]);
    let b = change(2, &[optional(&a)]);
    let store = Memory::with(&[&a, &b]);
    let closure = resolve(&store, &target(), &[b.id().clone()]).expect("resolve");
    assert_eq!(ids(&closure), vec![b.id().clone()]);
    assert_eq!(
        closure.deferred()[0].availability,
        Availability::Incompatible(Incompatibility::Repository)
    );
}

#[test]
fn corrupt_optional_dependency_is_reported_without_repair() {
    let scratch = Scratch::new("corrupt-optional");
    let store = scratch.store();
    let a = change(1, &[]);
    let b = change(2, &[optional(&a)]);
    store.publish(&a).expect("publish a");
    store.publish(&b).expect("publish b");
    let path = store.object_path(a.id());
    let mut bytes = fs::read(&path).expect("read");
    bytes[0] ^= 0x01;
    fs::write(&path, &bytes).expect("tamper");
    let closure = resolve(&store, &target(), &[b.id().clone()]).expect("resolve");
    assert_eq!(ids(&closure), vec![b.id().clone()]);
    assert_eq!(closure.deferred()[0].availability, Availability::Corrupt);
    assert_eq!(fs::read(&path).expect("reread"), bytes, "left as found");
}

#[test]
fn optional_dependency_orders_members_already_present() {
    // Pick seeds so the dependent sorts first by ID: order must come from the edge.
    let (a, b) = (1..=u8::MAX)
        .map(|seed| {
            let a = change(seed, &[]);
            let b = change(100, &[optional(&a)]);
            (a, b)
        })
        .find(|(a, b)| b.id() < a.id())
        .expect("some seed orders the dependent first");
    let store = Memory::with(&[&a, &b]);
    let closure = resolve(&store, &target(), &[a.id().clone(), b.id().clone()]).expect("resolve");
    assert_eq!(ids(&closure), vec![a.id().clone(), b.id().clone()]);
    assert!(closure.deferred().is_empty());
}

#[test]
fn required_and_optional_differ_only_in_traversal() {
    let a = change(1, &[]);
    let opt = change(2, &[optional(&a)]);
    let req = change(3, &[required(&a)]);
    let store = Memory::with(&[&opt, &req]);
    assert!(resolve(&store, &target(), &[opt.id().clone()]).is_ok());
    assert!(matches!(
        resolve(&store, &target(), &[req.id().clone()]),
        Err(ClosureError::MissingRequired { .. })
    ));
}

#[test]
fn dependency_for_another_repository_is_incompatible() {
    let a = change_in("repo:other", false, 1, &[]);
    let b = change(2, &[required(&a)]);
    let store = Memory::with(&[&a, &b]);
    match resolve(&store, &target(), &[b.id().clone()]) {
        Err(ClosureError::Incompatible { change, reason }) => {
            assert_eq!(&change, a.id());
            assert_eq!(reason, Incompatibility::Repository);
        }
        other => panic!("expected Incompatible, got {other:?}"),
    }
}

#[test]
fn object_format_mismatch_is_incompatible() {
    let a = change(1, &[]);
    let store = Memory::with(&[&a]);
    let sha256 = Target {
        repository: REPO.into(),
        revision: GitObjectId::Sha256([0x33; 32]),
    };
    match resolve(&store, &sha256, &[a.id().clone()]) {
        Err(ClosureError::Incompatible { change, reason }) => {
            assert_eq!(&change, a.id());
            assert_eq!(reason, Incompatibility::ObjectFormat);
        }
        other => panic!("expected Incompatible, got {other:?}"),
    }
    let b = change_in(REPO, true, 2, &[]);
    let ok = resolve(&Memory::with(&[&b]), &sha256, &[b.id().clone()]).expect("sha256");
    assert_eq!(ids(&ok), vec![b.id().clone()]);
}

#[test]
/// `resolve` takes no lineage, so supersession cannot be consulted; this shows a
/// replacement recorded in lineage and present in the store is not pulled in.
fn superseded_dependency_is_never_substituted() {
    let a = change(1, &[]);
    let revision = change(5, &[]);
    let b = change(2, &[required(&a)]);
    let mut lineage = Lineage::default();
    lineage.add_change(&a).expect("a");
    lineage.add_change(&revision).expect("revision");
    let record = SupersessionRecord::new(
        a.id().clone(),
        Disposition::Replaced(revision.id().clone()),
        Provenance {
            actor: "agent:test".into(),
            work_items: vec![],
        },
    )
    .expect("record");
    lineage.add_record(&record).expect("record added");
    assert!(!lineage.is_live(a.id()).expect("known"));
    let store = Memory::with(&[&a, &revision, &b]);
    let closure = resolve(&store, &target(), &[b.id().clone()]).expect("resolve");
    assert_eq!(ids(&closure), vec![a.id().clone(), b.id().clone()]);
}

#[test]
fn published_bytes_and_ids_are_preserved() {
    let scratch = Scratch::new("bytes");
    let store = scratch.store();
    let a = change(1, &[]);
    let b = change(2, &[required(&a)]);
    store.publish(&a).expect("publish a");
    store.publish(&b).expect("publish b");
    let before: Vec<Vec<u8>> = [&a, &b]
        .iter()
        .map(|c| fs::read(store.object_path(c.id())).expect("read"))
        .collect();
    let closure = resolve(&store, &target(), &[b.id().clone()]).expect("resolve");
    for (member, original) in closure.members().iter().zip([&a, &b]) {
        assert_eq!(member.id(), original.id());
        assert_eq!(member.canonical_bytes(), original.canonical_bytes());
        assert_eq!(member, original);
    }
    let after: Vec<Vec<u8>> = [&a, &b]
        .iter()
        .map(|c| fs::read(store.object_path(c.id())).expect("read"))
        .collect();
    assert_eq!(before, after);
}

/// Independently assembled Python `struct`/`hashlib` vector for the chain fixture.
#[test]
fn chain_matches_reference_vector() {
    let a = change(1, &[]);
    let b = change(2, &[required(&a)]);
    let c = change(3, &[required(&b)]);
    let store = Memory::with(&[&a, &b, &c]);
    let closure = resolve(&store, &target(), &[c.id().clone()]).expect("resolve");
    let hex: String = closure
        .canonical_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(hex, include_str!("fixtures/closure-v1.hex").trim());
    assert_eq!(
        closure.id().to_string(),
        include_str!("fixtures/closure-v1.id").trim()
    );
}
