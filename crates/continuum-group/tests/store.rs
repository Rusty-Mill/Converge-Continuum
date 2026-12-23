//! Groups in a real journal: once per identity, rebuilt equally, forgeries refused.

use continuum_group::{Combination, EVENT_KIND, Group, Groups};
use continuum_journal::{
    Command, CommandKey, Cursor, EventKind, ExpectedVersion, Journal, NewEvent, RecordedEvent,
    StreamId,
};
use continuum_kernel::{ChangeId, GitObjectId, HASH_SHA256, SCHEMA_VERSION};
use continuum_ports::{EvidenceRef, Principal, RepositoryId, TransactionId, Version};
use continuum_transaction::{
    Branch, CheckName, Evidence, Manifest, Membership, PolicyRef, Target, TransactionVersion,
};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

static NEXT: AtomicU32 = AtomicU32::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("continuum-group-{}-{n}", std::process::id());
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

fn change(seed: u8) -> ChangeId {
    ChangeId::from_parts(SCHEMA_VERSION, HASH_SHA256, [seed; 32]).expect("id")
}

/// `name` at `version`, carrying `change(seed)` and its own check and policy.
fn transaction(name: &str, version: u64, seed: u8, requires: &[u8]) -> TransactionVersion {
    let repository = RepositoryId::new("repo:g").expect("repository");
    let target = Target {
        repository: repository.clone(),
        branch: Branch::new("refs/heads/main").expect("branch"),
        base: GitObjectId::Sha1([0x11; 20]),
    };
    let requires = requires.iter().copied().map(change);
    let membership = Membership::new(target, vec![change(seed)], requires).expect("membership");
    let evidence = Evidence {
        evidence: EvidenceRef([seed; 32]),
        membership: membership.digest(),
    };
    let check = CheckName::new(format!("check-{name}")).expect("check");
    let policy = PolicyRef::new(format!("policy:{name}@1")).expect("policy");
    let manifest = Manifest::new(membership, [check], [policy])
        .and_then(|m| m.with_evidence(evidence))
        .expect("manifest");
    TransactionVersion {
        repository,
        id: TransactionId::new(name).expect("transaction"),
        version: Version::new(version).expect("version"),
        digest: manifest.digest(),
        manifest,
        actor: Principal::new("agent:g").expect("principal"),
        seq: 1,
    }
}

fn groups() -> Vec<Group> {
    let (a, b) = (
        transaction("T-a", 1, 1, &[]),
        transaction("T-b", 3, 2, &[1]),
    );
    let of = |combination, members: &[&TransactionVersion]| {
        let members: Vec<_> = members.iter().map(|m| (*m).clone()).collect();
        Group::assemble(combination, &members).expect("group")
    };
    vec![
        of(Combination::Ordered, &[&a, &b]),
        of(Combination::Ordered, &[&b, &a]),
        of(Combination::Compatible, &[&b, &a]),
        of(Combination::Ordered, &[&a]),
    ]
}

fn events(journal: &Journal) -> Vec<RecordedEvent> {
    let mut all = Vec::new();
    journal
        .replay(Cursor::START, |e| {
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
fn groups_are_recorded_once_and_rebuilt_equally() {
    let dir = Dir::new();
    let mut journal = dir.journal("j");
    let mut store = Groups::load(&journal).expect("load");
    let all = groups();
    for (n, group) in (1u64..).zip(&all) {
        assert_eq!(store.record(&mut journal, group).expect("record"), n);
        assert_eq!(store.record(&mut journal, group).expect("repeat"), n);
    }
    drop(journal);
    let mut journal = dir.journal("j");
    let mut rebuilt = Groups::load(&journal).expect("reload");
    assert_eq!(rebuilt, store);
    assert!(rebuilt.rejected().is_empty());
    for (n, group) in (1u64..).zip(&all) {
        let recorded = rebuilt.get(&group.id()).expect("recorded");
        assert_eq!((&recorded.group, recorded.seq), (group, n));
        assert_eq!(rebuilt.record(&mut journal, group).expect("repeat"), n);
    }
    assert_eq!(rebuilt.iter().count(), all.len());
    assert_eq!(journal.head().seq, all.len() as u64);
}

#[test]
fn forged_events_are_refused_and_do_not_block_the_real_record() {
    let dir = Dir::new();
    let all = groups();
    let mut honest = dir.journal("honest");
    let mut store = Groups::load(&honest).expect("load");
    for group in &all {
        store.record(&mut honest, group).expect("record");
    }
    let genuine = events(&honest);
    let stream = |n: usize| genuine[n].stream.as_str();
    let payload = |n: usize| genuine[n].payload.clone();

    let mut journal = dir.journal("forged");
    // The last byte is the last manifest's evidence: another manifest, another group.
    let mut altered = payload(0);
    *altered.last_mut().expect("bytes") ^= 1;
    let mut trailing = payload(0);
    trailing.push(0);
    // The members of a Compatible group in an order its encoding never uses.
    let mut unsorted = payload(1);
    unsorted[0] = Combination::Compatible as u8;
    // T-b alone needs a change that nothing carries.
    let uncarried = {
        let mut bytes = vec![Combination::Ordered as u8, 0, 0, 0, 1];
        let alone = payload(3).len() - 5;
        bytes.extend_from_slice(&payload(1)[5..payload(1).len() - alone]);
        bytes
    };
    let mut forged = vec![
        append(&mut journal, stream(0), 1, altered),
        append(&mut journal, stream(0), 1, trailing),
        append(&mut journal, stream(2), 1, unsorted),
        append(&mut journal, stream(3), 1, uncarried),
        append(&mut journal, stream(0), 2, payload(0)),
        append(&mut journal, stream(1), 1, payload(0)),
        append(&mut journal, "promotion/op", 1, payload(0)),
    ];
    for cut in 0..payload(0).len() {
        let bytes = payload(0)[..cut].to_vec();
        forged.push(append(&mut journal, stream(0), 1, bytes));
    }
    let mut store = Groups::load(&journal).expect("load");
    assert_eq!(store.rejected(), forged);
    assert_eq!(store.iter().count(), 0);

    for group in &all {
        store.record(&mut journal, group).expect("record");
    }
    let twice = append(&mut journal, stream(0), 1, payload(0));
    let store = Groups::load(&journal).expect("load");
    assert_eq!(store.iter().count(), all.len());
    assert_eq!(store.rejected().last(), Some(&twice));
}
