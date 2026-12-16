//! The journal as an `EventPort`: the shared compatibility suite plus what it
//! cannot see (restart, principal key scoping, repository isolation, envelopes).

use continuum_journal::{Journal, JournalEventPort};
use continuum_ports::{
    AuthContext, Event, EventKind, EventPort, ExpectedVersion, IdempotencyKey, Permission,
    PortError, Principal, RepositoryId, Stream, StreamName, Version, compat,
};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU32, Ordering},
};

static NEXT: AtomicU32 = AtomicU32::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "continuum-journal-port-{name}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn port(&self) -> JournalEventPort {
        JournalEventPort::new(Journal::open(self.0.join("j")).expect("open").0)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn repo(name: &str) -> RepositoryId {
    RepositoryId::new(name).expect("repository")
}

fn auth(principal: &str, repos: &[&str]) -> AuthContext {
    let grants = repos
        .iter()
        .flat_map(|r| [Permission::AppendEvents, Permission::ReadEvents].map(|p| (p, repo(r))));
    AuthContext::new(Principal::new(principal).expect("principal"), grants)
}

fn stream(repository: &str, name: &str) -> Stream {
    Stream {
        repository: repo(repository),
        name: StreamName::new(name).expect("stream"),
    }
}

fn event(kind: &str, payload: &[u8]) -> Event {
    Event::new(EventKind::new(kind).expect("kind"), 2, payload.to_vec()).expect("event")
}

fn key(k: &str) -> IdempotencyKey {
    IdempotencyKey::new(k).expect("key")
}

fn v(n: u64) -> Version {
    Version::new(n).expect("version")
}

#[test]
fn journal_port_passes_the_compatibility_suite() {
    let dir = Dir::new("compat");
    compat::event_port(&dir.port(), &repo("repo:compat")).expect("compatible");
}

#[test]
fn events_survive_restart_and_keys_still_replay() {
    let dir = Dir::new("restart");
    let (a, s) = (auth("alice", &["r"]), stream("r", "tx/1"));
    {
        let port = dir.port();
        port.append(
            &a,
            &key("k1"),
            &s,
            &event("tx.opened", b"one"),
            ExpectedVersion::Absent,
        )
        .expect("first");
        port.append(
            &a,
            &key("k2"),
            &s,
            &event("tx.revised", b"two"),
            ExpectedVersion::Exactly(v(1)),
        )
        .expect("second");
    }
    let port = dir.port();
    let page = port.read(&a, &s, None, 10).expect("read");
    assert_eq!(page.head, Some(v(2)));
    assert_eq!(page.events.len(), 2);
    assert_eq!(page.events[1].event, event("tx.revised", b"two"));
    let replay = port
        .append(
            &a,
            &key("k1"),
            &s,
            &event("tx.opened", b"one"),
            ExpectedVersion::Absent,
        )
        .expect("replay after restart");
    assert_eq!((replay.position, replay.replayed), (v(1), true));
}

#[test]
fn keys_are_scoped_per_principal() {
    let dir = Dir::new("principals");
    let port = dir.port();
    let s = stream("r", "shared");
    let (alice, bob) = (auth("alice", &["r"]), auth("bob", &["r"]));
    port.append(
        &alice,
        &key("same"),
        &s,
        &event("e", b"a"),
        ExpectedVersion::Absent,
    )
    .expect("alice");
    let b = port
        .append(
            &bob,
            &key("same"),
            &s,
            &event("e", b"b"),
            ExpectedVersion::Exactly(v(1)),
        )
        .expect("bob's key is his own");
    assert_eq!((b.position, b.replayed), (v(2), false));
}

#[test]
fn repositories_and_streams_are_isolated() {
    let dir = Dir::new("isolation");
    let port = dir.port();
    let writer = auth("w", &["a", "b"]);
    port.append(
        &writer,
        &key("1"),
        &stream("a", "s"),
        &event("e", b"a"),
        ExpectedVersion::Absent,
    )
    .expect("a");
    // Same stream name in another repository is another stream.
    let other = port
        .append(
            &writer,
            &key("2"),
            &stream("b", "s"),
            &event("e", b"b"),
            ExpectedVersion::Absent,
        )
        .expect("b");
    assert_eq!(other.position, v(1));
    let only_b = auth("reader", &["b"]);
    assert!(matches!(
        port.read(&only_b, &stream("a", "s"), None, 1),
        Err(PortError::Forbidden { .. })
    ));
    let page = port.read(&only_b, &stream("b", "s"), None, 10).expect("b");
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].event.payload(), b"b");
}

#[test]
fn names_outside_the_journal_alphabet_round_trip() {
    let dir = Dir::new("unicode");
    let port = dir.port();
    let a = auth("ünïcode principal", &["répo/ü"]);
    let s = stream("répo/ü", "stream with spaces ✓");
    let e = event("état.changé", &[0, 255, 7]);
    port.append(&a, &key("k"), &s, &e, ExpectedVersion::Absent)
        .expect("append");
    let page = port.read(&a, &s, None, 1).expect("read");
    assert_eq!(page.events[0].event, e);
    assert_eq!(page.events[0].event.schema(), 2);
}

#[test]
fn long_streams_page_from_any_cursor() {
    let dir = Dir::new("paging");
    let port = dir.port();
    let (a, s, noise) = (auth("p", &["r"]), stream("r", "s"), stream("r", "noise"));
    for i in 1..=30u64 {
        let expected = if i == 1 {
            ExpectedVersion::Absent
        } else {
            ExpectedVersion::Exactly(v(i - 1))
        };
        port.append(
            &a,
            &key(&format!("s{i}")),
            &s,
            &event("e", &i.to_be_bytes()),
            expected,
        )
        .expect("append");
        let noise_expected = if i == 1 {
            ExpectedVersion::Absent
        } else {
            ExpectedVersion::Exactly(v(i - 1))
        };
        port.append(
            &a,
            &key(&format!("n{i}")),
            &noise,
            &event("n", b""),
            noise_expected,
        )
        .expect("noise");
    }
    let mut after = None;
    let mut seen = Vec::new();
    loop {
        let page = port.read(&a, &s, after, 7).expect("page");
        if page.events.is_empty() {
            assert_eq!(page.head, Some(v(30)));
            break;
        }
        after = page.events.last().map(|r| r.position);
        seen.extend(page.events.iter().map(|r| r.position.get()));
    }
    assert_eq!(seen, (1..=30).collect::<Vec<_>>());
}
