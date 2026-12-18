//! Fixtures shared by the gateway and MCP tests: a journal-backed port that can
//! be made to fail, a manual clock and per-agent credentials.
#![allow(dead_code)]

use continuum_agent_mcp::{CachePolicy, Clock, Gateway, Limits, Millis};
use continuum_journal::{Journal, JournalEventPort};
use continuum_ports::{
    Appended, Applied, AuthContext, ContractVersion, Event, EventPage, EventPort, ExpectedVersion,
    IdempotencyKey, Permission, PortError, Principal, RepositoryId, Stream, StreamName, Version,
};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU32, AtomicU64, Ordering},
    sync::{Arc, Mutex},
};

pub const MILL: &str = "repo:mill";
pub const OTHER: &str = "repo:other";

static NEXT: AtomicU32 = AtomicU32::new(0);

pub struct Dir(pub PathBuf);

impl Dir {
    pub fn new(name: &str) -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "continuum-agent-mcp-{name}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
    pub fn journal(&self) -> Journal {
        Journal::open(self.0.join("j")).expect("open").0
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// How the faulty port misbehaves on reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    None,
    /// Every call is `Unavailable`.
    Down,
    /// Reads drop the first event of each page.
    SkipFirst,
    /// Reads repeat the first event of each page.
    Repeat,
    /// Events before this position are no longer retained.
    RetainFrom(u64),
}

/// The journal port with injectable faults.
pub struct Faulty {
    pub inner: JournalEventPort,
    pub fault: Mutex<Fault>,
}

impl Faulty {
    pub fn new(journal: Journal) -> Self {
        Self {
            inner: JournalEventPort::new(journal),
            fault: Mutex::new(Fault::None),
        }
    }
    pub fn set(&self, fault: Fault) {
        *self.fault.lock().expect("lock") = fault;
    }
    fn fault(&self) -> Fault {
        *self.fault.lock().expect("lock")
    }
}

fn down() -> PortError {
    PortError::Unavailable {
        applied: Applied::No,
        detail: "injected outage".into(),
    }
}

impl EventPort for Faulty {
    fn contract(&self) -> ContractVersion {
        self.inner.contract()
    }
    fn append(
        &self,
        auth: &AuthContext,
        key: &IdempotencyKey,
        stream: &Stream,
        event: &Event,
        expected: ExpectedVersion,
    ) -> Result<Appended, PortError> {
        if self.fault() == Fault::Down {
            return Err(down());
        }
        self.inner.append(auth, key, stream, event, expected)
    }
    fn read(
        &self,
        auth: &AuthContext,
        stream: &Stream,
        after: Option<Version>,
        limit: usize,
    ) -> Result<EventPage, PortError> {
        let fault = self.fault();
        if fault == Fault::Down {
            return Err(down());
        }
        if let Fault::RetainFrom(oldest) = fault {
            let from = after.map_or(1, |a| a.get() + 1);
            if from < oldest {
                auth.require(Permission::ReadEvents, &stream.repository)?;
                return Err(PortError::CursorExpired {
                    oldest: Version::new(oldest).expect("nonzero"),
                });
            }
        }
        let mut page = self.inner.read(auth, stream, after, limit)?;
        match fault {
            Fault::SkipFirst if !page.events.is_empty() => {
                page.events.remove(0);
            }
            Fault::Repeat if !page.events.is_empty() => {
                let first = page.events[0].clone();
                page.events.insert(0, first);
            }
            _ => {}
        }
        Ok(page)
    }
}

/// A clock the test moves by hand.
#[derive(Clone, Default)]
pub struct Manual(pub Arc<AtomicU64>);

impl Manual {
    pub fn advance(&self, ms: u64) {
        self.0.fetch_add(ms, Ordering::Relaxed);
    }
}

impl Clock for Manual {
    fn now(&self) -> Millis {
        Millis(self.0.load(Ordering::Relaxed))
    }
}

pub fn repo(name: &str) -> RepositoryId {
    RepositoryId::new(name).expect("repository")
}

pub fn stream(repository: &str, name: &str) -> Stream {
    Stream {
        repository: repo(repository),
        name: StreamName::new(name).expect("stream"),
    }
}

/// `principal` holding `permissions` on each of `repos`, and nothing else.
pub fn auth(principal: &str, permissions: &[Permission], repos: &[&str]) -> AuthContext {
    let grants = repos
        .iter()
        .flat_map(|r| permissions.iter().map(|p| (*p, repo(r))));
    AuthContext::new(Principal::new(principal).expect("principal"), grants)
}

pub fn writer(principal: &str) -> AuthContext {
    auth(
        principal,
        &[Permission::ReadEvents, Permission::AppendEvents],
        &[MILL],
    )
}

pub fn reader(principal: &str) -> AuthContext {
    auth(principal, &[Permission::ReadEvents], &[MILL])
}

pub fn event(kind: &str, text: &str) -> Event {
    Event::new(
        continuum_ports::EventKind::new(kind).expect("kind"),
        1,
        text.as_bytes().to_vec(),
    )
    .expect("event")
}

pub fn key(text: &str) -> IdempotencyKey {
    IdempotencyKey::new(text).expect("key")
}

pub fn v(n: u64) -> Version {
    Version::new(n).expect("nonzero")
}

pub fn generous() -> Limits {
    Limits {
        reads: 10_000,
        writes: 10_000,
        window_ms: 60_000,
    }
}

pub fn gateway(dir: &Dir, clock: &Manual, limits: Limits) -> Gateway<Faulty> {
    Gateway::new(
        Faulty::new(dir.journal()),
        Box::new(clock.clone()),
        limits,
        CachePolicy {
            events: 64,
            streams: 8,
            max_age_ms: 10_000,
        },
    )
}
