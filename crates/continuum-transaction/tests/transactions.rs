//! Transaction versions over the real Change API and the shared journal.

use continuum_api::{ChangeApi, LocalCommandLog};
use continuum_journal::{
    Command, CommandKey, EventKind, ExpectedVersion as JournalExpected, Journal, NewEvent, StreamId,
};
use continuum_kernel::*;
use continuum_ports::{
    AuthContext, ChangePort, EvidenceRef, ExpectedVersion, IdempotencyKey, Permission, PortError,
    Principal, RepositoryId, Subject, TransactionDefinition, TransactionPort, Version,
    compat::{TransactionFixture, transaction_port},
};
use continuum_store::LocalChangeStore;
use continuum_transaction::{
    Branch, CheckName, EVENT_KIND, EVENT_SCHEMA, Evidence, Manifest, Membership, OpenError,
    PolicyRef, Target, TransactionId, Transactions, stream_of,
};
use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc, Barrier,
        atomic::{AtomicU32, Ordering},
    },
    thread,
};

type Api = ChangeApi<LocalChangeStore, LocalCommandLog>;
type Store = Transactions<Api>;

static NEXT: AtomicU32 = AtomicU32::new(0);

/// A unique scratch directory removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("cc-tx-{name}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch dir");
        Self(dir)
    }
    fn api(&self) -> Api {
        ChangeApi::new(
            LocalChangeStore::open(self.0.join("store")).expect("store"),
            LocalCommandLog::open(self.0.join("log")).expect("log"),
        )
    }
    fn journal(&self) -> PathBuf {
        self.0.join("journal")
    }
    fn open(&self) -> Store {
        Transactions::open(self.journal(), self.api())
            .expect("open transactions")
            .0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn repo() -> RepositoryId {
    RepositoryId::new("repo:tx").expect("repository")
}

fn principal(name: &str) -> Principal {
    Principal::new(name).expect("principal")
}

/// Publishes, defines and reads in `repo()`.
fn definer(name: &str) -> AuthContext {
    AuthContext::new(
        principal(name),
        [
            (Permission::PublishChanges, repo()),
            (Permission::ReadChanges, repo()),
            (Permission::DefineTransactions, repo()),
        ],
    )
}

fn key(k: &str) -> IdempotencyKey {
    IdempotencyKey::new(k).expect("key")
}

fn tx(name: &str) -> TransactionId {
    TransactionId::new(name).expect("transaction id")
}

fn draft(repository: &str, seed: u8) -> WorkingChange {
    WorkingChange {
        base: GitBase {
            repository: repository.into(),
            revision: GitObjectId::Sha1([0x11; 20]),
            tree: GitObjectId::Sha1([0x22; 20]),
        },
        modifications: vec![Modification {
            path: GitPath::new(format!("src/f{seed}.rs").into_bytes()).expect("path"),
            before: None,
            after: Some(FileState {
                mode: FileMode::Regular,
                object: GitObjectId::Sha1([seed; 20]),
            }),
        }],
        parents: vec![],
        dependencies: vec![],
        provenance: Provenance {
            actor: "agent:test".into(),
            work_items: vec!["mill:986".into()],
        },
        annotations: Annotations::default(),
    }
}

/// The identity `seed` would publish as, without publishing it.
fn id_of(seed: u8) -> ChangeId {
    draft(repo().as_str(), seed)
        .publish()
        .expect("valid draft")
        .id()
        .clone()
}

/// Publish `seeds` through the Change API the store reads.
fn publish(api: &Api, seeds: &[u8]) -> Vec<ChangeId> {
    seeds
        .iter()
        .map(|&s| {
            let auth = definer("agent:publisher");
            ChangePort::publish(
                api,
                &auth,
                &key(&format!("pub-{s}")),
                &draft(repo().as_str(), s),
            )
            .expect("publish")
            .change
        })
        .collect()
}

fn target(base: u8) -> Target {
    Target {
        repository: repo(),
        branch: Branch::new("refs/heads/main").expect("branch"),
        base: GitObjectId::Sha1([base; 20]),
    }
}

fn manifest(changes: &[ChangeId], requires: &[ChangeId]) -> Manifest {
    Manifest::new(
        Membership::new(target(0x11), changes.to_vec(), requires.iter().cloned())
            .expect("membership"),
        [CheckName::new("cargo test --workspace").expect("check")],
        [PolicyRef::new("policy:default@1").expect("policy")],
    )
    .expect("manifest")
}

/// A store whose Change API already holds changes 1 to 5.
fn seeded(scratch: &Scratch) -> (Store, Vec<ChangeId>) {
    let ids = publish(&scratch.api(), &[1, 2, 3, 4, 5]);
    (scratch.open(), ids)
}

const ABSENT: ExpectedVersion = ExpectedVersion::Absent;

fn exactly(n: u64) -> ExpectedVersion {
    ExpectedVersion::Exactly(Version::new(n).expect("version"))
}

#[test]
fn versions_form_an_immutable_history() {
    let scratch = Scratch::new("history");
    let (store, c) = seeded(&scratch);
    let auth = definer("agent:a");
    let t = tx("T-1");
    let v1 = manifest(&c[..2], &[]);
    let v2 = manifest(&c[..3], &[c[3].clone()]);

    let first = store
        .define(&auth, &key("k1"), &t, &v1, ABSENT)
        .expect("v1");
    assert_eq!((first.version.get(), first.replayed), (1, false));
    assert_eq!(first.digest, v1.digest());
    let second = store
        .define(&auth, &key("k2"), &t, &v2, exactly(1))
        .expect("v2");
    assert_eq!(second.version.get(), 2);

    let history = store.history(&auth, &repo(), &t).expect("history");
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].manifest, v1, "v1 is exactly as defined");
    assert_eq!(history[1].manifest, v2);
    assert_eq!(history[0].actor, principal("agent:a"));
    assert!(history[0].seq < history[1].seq);
    let old = store
        .version(&auth, &repo(), &t, Version::FIRST)
        .expect("v1 by number");
    assert_eq!(old.manifest.to_bytes(), v1.to_bytes());
    assert_eq!(
        store
            .latest(&auth, &repo(), &t)
            .expect("latest")
            .version
            .get(),
        2
    );
    let missing = store.version(&auth, &repo(), &t, Version::new(3).expect("v3"));
    assert!(matches!(
        missing,
        Err(PortError::NotFound(Subject::Transaction(..)))
    ));
    assert!(matches!(
        store.latest(&auth, &repo(), &tx("T-unknown")),
        Err(PortError::NotFound(Subject::Transaction(..)))
    ));
}

#[test]
fn transactions_are_independent_of_each_other_and_of_changes() {
    let scratch = Scratch::new("independent");
    let (store, c) = seeded(&scratch);
    let auth = definer("agent:a");
    let same = manifest(&c[..2], &[]);
    let a = store
        .define(&auth, &key("a"), &tx("A"), &same, ABSENT)
        .expect("A");
    let b = store
        .define(&auth, &key("b"), &tx("B"), &same, ABSENT)
        .expect("B");
    assert_eq!((a.version, b.version), (Version::FIRST, Version::FIRST));
    assert_eq!(a.digest, b.digest, "same definition, distinct transactions");
    // Defining never touches the published changes it references.
    let api = scratch.api();
    for id in &c[..2] {
        assert_eq!(
            ChangePort::change(&api, &auth, id)
                .expect("still published")
                .id(),
            id
        );
    }
}

#[test]
fn expected_version_guards_competing_writers() {
    let scratch = Scratch::new("race");
    let (store, c) = seeded(&scratch);
    let (a, b) = (definer("agent:a"), definer("agent:b"));
    let t = tx("T-race");
    store
        .define(&a, &key("base"), &t, &manifest(&c[..1], &[]), ABSENT)
        .expect("v1");
    store
        .define(&a, &key("a2"), &t, &manifest(&c[..2], &[]), exactly(1))
        .expect("a wins");
    let lost = store.define(&b, &key("b2"), &t, &manifest(&c[..3], &[]), exactly(1));
    assert_eq!(
        lost,
        Err(PortError::VersionConflict {
            expected: exactly(1),
            actual: Version::new(2),
        })
    );
    assert_eq!(
        store.define(&b, &key("b3"), &t, &manifest(&c[..3], &[]), ABSENT),
        Err(PortError::VersionConflict {
            expected: ABSENT,
            actual: Version::new(2),
        })
    );
    // The loser's key stayed unbound: it succeeds once it states the right version.
    let retried = store
        .define(&b, &key("b2"), &t, &manifest(&c[..3], &[]), exactly(2))
        .expect("b on v2");
    assert_eq!((retried.version.get(), retried.replayed), (3, false));
}

#[test]
fn concurrent_writers_on_one_version_have_exactly_one_winner() {
    let scratch = Scratch::new("threads");
    let (store, c) = seeded(&scratch);
    let t = tx("T-threads");
    store
        .define(
            &definer("agent:a"),
            &key("base"),
            &t,
            &manifest(&c[..1], &[]),
            ABSENT,
        )
        .expect("v1");
    let store = Arc::new(store);
    let writers = 4;
    let barrier = Arc::new(Barrier::new(writers));
    let handles: Vec<_> = (0..writers)
        .map(|i| {
            let (store, barrier, t) = (Arc::clone(&store), Arc::clone(&barrier), t.clone());
            let m = manifest(&c[..=i + 1], &[]);
            thread::spawn(move || {
                barrier.wait();
                let auth = definer(&format!("agent:w{i}"));
                store.define(&auth, &key("next"), &t, &m, exactly(1))
            })
        })
        .collect();
    let results: Vec<_> = handles
        .into_iter()
        .map(|h| h.join().expect("writer thread"))
        .collect();
    let won = results.iter().filter(|r| r.is_ok()).count();
    let lost = results
        .iter()
        .filter(|r| matches!(r, Err(PortError::VersionConflict { .. })))
        .count();
    assert_eq!((won, lost), (1, writers - 1), "{results:?}");
    let auth = definer("agent:a");
    assert_eq!(store.history(&auth, &repo(), &t).expect("history").len(), 2);
}

#[test]
fn commands_are_idempotent_per_principal() {
    let scratch = Scratch::new("idempotent");
    let (store, c) = seeded(&scratch);
    let (a, b) = (definer("agent:a"), definer("agent:b"));
    let t = tx("T-keys");
    let v1 = manifest(&c[..1], &[]);
    store.define(&a, &key("k1"), &t, &v1, ABSENT).expect("v1");
    store
        .define(&a, &key("k2"), &t, &manifest(&c[..2], &[]), exactly(1))
        .expect("v2");

    let replay = store
        .define(&a, &key("k1"), &t, &v1, ABSENT)
        .expect("replay");
    assert_eq!((replay.version.get(), replay.replayed), (1, true));
    assert_eq!(replay.digest, v1.digest());
    assert_eq!(
        store.define(&a, &key("k1"), &t, &manifest(&c[..3], &[]), ABSENT),
        Err(PortError::IdempotencyConflict(key("k1")))
    );
    assert_eq!(
        store.define(&a, &key("k1"), &t, &v1, exactly(2)),
        Err(PortError::IdempotencyConflict(key("k1"))),
        "the expected version is part of the command"
    );
    // Another principal's k1 is its own command, checked on its own.
    assert!(matches!(
        store.define(&b, &key("k1"), &t, &v1, ABSENT),
        Err(PortError::VersionConflict { .. })
    ));
    assert_eq!(store.history(&a, &repo(), &t).expect("history").len(), 2);
}

#[test]
fn missing_and_foreign_change_references_are_refused() {
    let scratch = Scratch::new("references");
    let (store, c) = seeded(&scratch);
    let auth = definer("agent:a");
    let t = tx("T-refs");
    let unpublished = id_of(42);

    let missing_member = manifest(&[c[0].clone(), unpublished.clone()], &[]);
    assert_eq!(
        store.define(&auth, &key("k"), &t, &missing_member, ABSENT),
        Err(PortError::NotFound(Subject::Change(unpublished.clone())))
    );
    let missing_requirement = manifest(&c[..1], std::slice::from_ref(&unpublished));
    assert_eq!(
        store.define(&auth, &key("k"), &t, &missing_requirement, ABSENT),
        Err(PortError::NotFound(Subject::Change(unpublished.clone())))
    );
    assert!(matches!(
        store.latest(&auth, &repo(), &t),
        Err(PortError::NotFound(_))
    ));

    // A refusal binds no key: once the change is published the same command succeeds.
    publish(&scratch.api(), &[42]);
    let defined = store
        .define(&auth, &key("k"), &t, &missing_member, ABSENT)
        .expect("defined after publish");
    assert!(!defined.replayed);

    // A change published for another repository cannot join this one.
    let other = RepositoryId::new("repo:other").expect("repository");
    let foreign_auth = AuthContext::new(
        principal("agent:a"),
        [
            (Permission::PublishChanges, other.clone()),
            (Permission::ReadChanges, other),
            (Permission::ReadChanges, repo()),
            (Permission::DefineTransactions, repo()),
        ],
    );
    let foreign = ChangePort::publish(
        &scratch.api(),
        &foreign_auth,
        &key("foreign"),
        &draft("repo:other", 9),
    )
    .expect("publish foreign")
    .change;
    let mixed = manifest(std::slice::from_ref(&foreign), &[]);
    assert!(matches!(
        store.define(&foreign_auth, &key("mixed"), &tx("T-mixed"), &mixed, ABSENT),
        Err(PortError::Invalid(_))
    ));
}

#[test]
fn authorization_comes_first_and_hides_unreadable_changes() {
    let scratch = Scratch::new("auth");
    let (store, c) = seeded(&scratch);
    let t = tx("T-auth");
    let m = manifest(&c[..1], &[]);
    let reader = AuthContext::new(principal("agent:r"), [(Permission::ReadChanges, repo())]);
    assert!(matches!(
        store.define(&reader, &key("k"), &t, &m, ABSENT),
        Err(PortError::Forbidden {
            permission: Permission::DefineTransactions,
            ..
        })
    ));
    // Defining without ReadChanges cannot see the changes, so they are not found.
    let blind = AuthContext::new(
        principal("agent:blind"),
        [(Permission::DefineTransactions, repo())],
    );
    assert_eq!(
        store.define(&blind, &key("k"), &t, &m, ABSENT),
        Err(PortError::NotFound(Subject::Change(c[0].clone())))
    );
    let outsider = AuthContext::new(principal("agent:x"), []);
    assert!(matches!(
        store.history(&outsider, &repo(), &t),
        Err(PortError::Forbidden { .. })
    ));
    assert!(matches!(
        store.version(&outsider, &repo(), &t, Version::FIRST),
        Err(PortError::Forbidden { .. })
    ));
}

#[test]
fn membership_change_produces_a_version_without_the_old_evidence() {
    let scratch = Scratch::new("evidence");
    let (store, c) = seeded(&scratch);
    let auth = definer("agent:a");
    let t = tx("T-evidence");
    let v1 = manifest(&c[..2], &[]);
    let proof = Evidence {
        evidence: continuum_ports::EvidenceRef([7; 32]),
        membership: v1.membership().digest(),
    };
    let v1 = v1.with_evidence(proof).expect("evidence");
    store
        .define(&auth, &key("k1"), &t, &v1, ABSENT)
        .expect("v1");

    let grown = Membership::new(target(0x11), c[..3].to_vec(), []).expect("membership");
    let v2 = v1.clone().with_membership(grown);
    store
        .define(&auth, &key("k2"), &t, &v2, exactly(1))
        .expect("v2");

    let history = store.history(&auth, &repo(), &t).expect("history");
    assert_eq!(
        history[0].manifest.evidence().collect::<Vec<_>>(),
        vec![proof]
    );
    assert_eq!(history[1].manifest.evidence().count(), 0);

    // Relabelling v1's evidence as if it validated the new membership is refused.
    let forged = Evidence {
        evidence: proof.evidence,
        membership: v2.membership().digest(),
    };
    let v3 = v2
        .clone()
        .with_evidence(forged)
        .expect("caller-stated binding");
    assert!(matches!(
        store.define(&auth, &key("k3"), &t, &v3, exactly(2)),
        Err(PortError::Invalid(_))
    ));
    assert_eq!(store.history(&auth, &repo(), &t).expect("history").len(), 2);
}

#[test]
fn restart_rebuilds_exactly_the_same_history() {
    let scratch = Scratch::new("restart");
    let (store, c) = seeded(&scratch);
    let auth = definer("agent:a");
    let (t, u) = (tx("T-1"), tx("T-2"));
    store
        .define(&auth, &key("t1"), &t, &manifest(&c[..1], &[]), ABSENT)
        .expect("t v1");
    store
        .define(
            &auth,
            &key("u1"),
            &u,
            &manifest(&c[1..3], &[c[0].clone()]),
            ABSENT,
        )
        .expect("u v1");
    store
        .define(&auth, &key("t2"), &t, &manifest(&c[..4], &[]), exactly(1))
        .expect("t v2");
    let before = (
        store.history(&auth, &repo(), &t).expect("t"),
        store.history(&auth, &repo(), &u).expect("u"),
    );
    drop(store);

    let reopened = scratch.open();
    let after = (
        reopened.history(&auth, &repo(), &t).expect("t"),
        reopened.history(&auth, &repo(), &u).expect("u"),
    );
    assert_eq!(before, after);
    // Keys and versions survive too.
    let replay = reopened
        .define(&auth, &key("t1"), &t, &manifest(&c[..1], &[]), ABSENT)
        .expect("replay after restart");
    assert_eq!((replay.version.get(), replay.replayed), (1, true));
    assert!(matches!(
        reopened.define(&auth, &key("t3"), &t, &manifest(&c[..2], &[]), exactly(1)),
        Err(PortError::VersionConflict { .. })
    ));
}

fn foreign_event(key: &str, stream: &str, kind: &str, schema: u16, payload: &[u8]) -> Command {
    Command {
        key: CommandKey::new(key).expect("key"),
        stream: StreamId::new(stream).expect("stream"),
        expected: JournalExpected::Any,
        events: vec![NewEvent {
            kind: EventKind::new(kind).expect("kind"),
            schema,
            artifacts: vec![],
            payload: payload.to_vec(),
        }],
    }
}

#[test]
fn other_domains_share_the_journal() {
    let scratch = Scratch::new("shared");
    {
        let (mut journal, _) = Journal::open(scratch.journal()).expect("journal");
        journal
            .append(foreign_event(
                "g1",
                "group/G-1",
                "group.defined",
                1,
                b"opaque",
            ))
            .expect("foreign event");
    }
    let (store, c) = seeded(&scratch);
    let auth = definer("agent:a");
    let defined = store
        .define(&auth, &key("k"), &tx("T"), &manifest(&c[..1], &[]), ABSENT)
        .expect("define");
    assert_eq!(defined.version, Version::FIRST);
    assert_eq!(
        store.history(&auth, &repo(), &tx("T")).expect("history")[0].seq,
        2
    );
}

#[test]
fn damaged_transaction_events_refuse_to_open() {
    let cases: [(&str, u16, Vec<u8>); 4] = [
        ("garbage", EVENT_SCHEMA, b"not a manifest".to_vec()),
        ("schema", EVENT_SCHEMA + 1, vec![]),
        ("stream", EVENT_SCHEMA, Vec::new()),
        ("foreign", 1, b"opaque".to_vec()),
    ];
    for (name, schema, mut payload) in cases {
        let scratch = Scratch::new(name);
        let stream = stream_of(&repo(), &tx("T")).expect("stream");
        let mut on = stream.as_str().to_string();
        if name == "stream" {
            // A valid payload for T, recorded on another transaction's stream.
            let m = manifest(&[id_of(1)], &[]);
            payload = [b"\x00\x01T\x00\x07agent:a".as_slice(), &m.to_bytes()].concat();
            on = stream_of(&repo(), &tx("U"))
                .expect("stream")
                .as_str()
                .into();
        }
        let kind = if name == "foreign" {
            "group.defined"
        } else {
            EVENT_KIND
        };
        {
            let (mut journal, _) = Journal::open(scratch.journal()).expect("journal");
            journal
                .append(foreign_event("bad", &on, kind, schema, &payload))
                .expect("append");
        }
        let opened = Transactions::open(scratch.journal(), scratch.api());
        assert!(
            matches!(opened, Err(OpenError::Corrupt { seq: 1, .. })),
            "{name}: {:?}",
            opened.err()
        );
    }
}

#[test]
fn transactions_pass_the_transaction_port_suite() {
    let scratch = Scratch::new("port-compat");
    let (store, ids) = seeded(&scratch);
    let fixture = TransactionFixture {
        repository: repo(),
        changes: [
            ids[0].clone(),
            ids[1].clone(),
            ids[2].clone(),
            ids[3].clone(),
        ],
    };
    transaction_port(&store, &fixture).expect("compatible");
}

/// A manifest with every field set, evidence included.
fn full_manifest(ids: &[ChangeId]) -> Manifest {
    let m = manifest(&ids[..2], &ids[2..4]);
    let bound = m.membership().digest();
    [EvidenceRef([7; 32]), EvidenceRef([3; 32])]
        .into_iter()
        .try_fold(m, |m, evidence| {
            m.with_evidence(Evidence {
                evidence,
                membership: bound,
            })
        })
        .expect("evidence")
}

#[test]
fn the_port_round_trip_drops_no_manifest_field() {
    let scratch = Scratch::new("port-round-trip");
    let (store, ids) = seeded(&scratch);
    let auth = definer("agent:a");
    let full = full_manifest(&ids);
    let definition = full.definition().expect("definition");
    assert_eq!(
        Manifest::from_definition(&repo(), &definition).expect("manifest"),
        full,
        "pure conversion is lossless"
    );

    let port: &dyn TransactionPort = &store;
    let defined = port
        .define(&auth, &key("k"), &repo(), &tx("t"), &definition, ABSENT)
        .expect("define");
    assert_eq!(defined.version, Version::FIRST);
    let read = port.transaction(&auth, &repo(), &tx("t")).expect("read");
    assert_eq!(read.value, definition);
    let stored = store.latest(&auth, &repo(), &tx("t")).expect("latest");
    assert_eq!(stored.manifest, full, "the port stored the whole manifest");
    assert_eq!(stored.digest, full.digest());
}

#[test]
fn the_port_refuses_unpublished_changes_and_binds_no_key() {
    let scratch = Scratch::new("port-unpublished");
    let (store, ids) = seeded(&scratch);
    let auth = definer("agent:a");
    let port: &dyn TransactionPort = &store;
    let main = || Branch::new("refs/heads/main").expect("branch");
    let base = GitObjectId::Sha1([0x11; 20]);
    let missing = TransactionDefinition::new(main(), base.clone(), vec![id_of(9)]).expect("def");
    assert!(matches!(
        port.define(&auth, &key("k"), &repo(), &tx("t"), &missing, ABSENT),
        Err(PortError::NotFound(_))
    ));
    let present = TransactionDefinition::new(main(), base, vec![ids[0].clone()]).expect("def");
    let defined = port
        .define(&auth, &key("k"), &repo(), &tx("t"), &present, ABSENT)
        .expect("the key is still free");
    assert!(!defined.replayed);
}
