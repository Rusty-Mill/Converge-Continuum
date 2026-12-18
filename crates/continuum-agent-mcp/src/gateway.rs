//! The gateway: event reads, snapshots and fenced publication over an
//! [`EventPort`], with quotas, gap checks and cached reads while unavailable.

use crate::{Cache, CachePolicy, Class, Follower, Jobs, Limits, follow::FollowError, quota::Meter};
use continuum_coordinator::{Clock, Millis};
use continuum_ports::{
    Appended, AuthContext, Event, EventPort, ExecutionPort, ExpectedVersion, IdempotencyKey,
    Permission, PortError, Recorded, Stream, Version,
};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// How current an answer is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Freshness {
    /// Read from the port by this call.
    Live,
    /// The port was unavailable: a copy read at `as_of`.
    Cached { as_of: Millis },
}

/// Events after a cursor, the stream head and how current they are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Feed {
    pub events: Vec<Recorded>,
    pub head: Option<Version>,
    pub freshness: Freshness,
}

/// Where a stream stands: resume reading after `head`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub head: Option<Version>,
    pub freshness: Freshness,
}

/// Why a gateway call failed. Every variant is a distinct case a caller can act on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GatewayError {
    /// The caller spent its budget; nothing was done.
    QuotaExceeded { retry_after_ms: u64 },
    /// The cursor is past the head: it belongs to other history. Take a snapshot.
    StaleCursor {
        cursor: Version,
        head: Option<Version>,
    },
    /// The stream moved since the caller looked: nothing was written. Re-read and decide again.
    StaleRevision {
        expected: Option<Version>,
        head: Option<Version>,
    },
    /// Events after the cursor are no longer retained. Take a snapshot.
    CursorExpired { oldest: Version },
    /// The port returned a non-contiguous page (a port fault).
    Gap { expected: Version, found: Version },
    /// Any other port refusal or failure, unchanged.
    Port(PortError),
}

impl fmt::Display for GatewayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::QuotaExceeded { retry_after_ms } => {
                write!(f, "quota exceeded; retry in {retry_after_ms} ms")
            }
            Self::StaleCursor { cursor, head } => {
                write!(f, "cursor {cursor} is past the head {head:?}")
            }
            Self::StaleRevision { expected, head } => {
                write!(f, "expected head {expected:?}, stream is at {head:?}")
            }
            Self::CursorExpired { oldest } => write!(f, "cursor expired; oldest is {oldest}"),
            Self::Gap { expected, found } => write!(f, "gap: expected {expected}, got {found}"),
            Self::Port(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for GatewayError {}

impl From<PortError> for GatewayError {
    fn from(e: PortError) -> Self {
        Self::Port(e)
    }
}

/// Agent access to one [`EventPort`]. The port authorizes every live call; the
/// gateway adds quotas, cursor checks and the cached read path, which it
/// authorizes itself because the port is not reachable then.
pub struct Gateway<P> {
    port: P,
    meter: Arc<Meter>,
    cache: Mutex<Cache>,
}

impl<P: fmt::Debug> fmt::Debug for Gateway<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Gateway")
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // The cache is consistent after any panic: it only holds checked copies.
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<P: EventPort> Gateway<P> {
    pub fn new(
        port: P,
        clock: Box<dyn Clock + Send + Sync>,
        limits: Limits,
        cache: CachePolicy,
    ) -> Self {
        Self {
            port,
            meter: Arc::new(Meter::new(clock, limits)),
            cache: Mutex::new(Cache::new(cache)),
        }
    }

    pub fn port(&self) -> &P {
        &self.port
    }

    pub fn limits(&self) -> Limits {
        self.meter.limits()
    }

    /// Job tools over `port`, charged to this gateway's meter: one principal has
    /// one read and one write budget across every tool. The only way to build
    /// [`Jobs`].
    pub fn jobs(&self, port: Box<dyn ExecutionPort + Send + Sync>) -> Jobs {
        Jobs::new(port, Arc::clone(&self.meter))
    }

    fn charge(&self, auth: &AuthContext, class: Class) -> Result<Millis, GatewayError> {
        self.meter.charge(auth, class)
    }

    /// Up to `limit` events after `after`. Needs `ReadEvents`.
    pub fn read(
        &self,
        auth: &AuthContext,
        stream: &Stream,
        after: Option<Version>,
        limit: usize,
    ) -> Result<Feed, GatewayError> {
        let now = self.charge(auth, Class::Read)?;
        match self.port.read(auth, stream, after, limit) {
            Ok(page) => {
                let mut follower = Follower::new(after);
                follower.check_head(page.head).map_err(stale)?;
                for recorded in &page.events {
                    match follower.admit(recorded.position) {
                        Ok(true) => {}
                        Ok(false) => {
                            return Err(GatewayError::Gap {
                                expected: follower.expected().unwrap_or(recorded.position),
                                found: recorded.position,
                            });
                        }
                        Err(e) => return Err(stale(e)),
                    }
                }
                lock(&self.cache).record(stream, after, &page.events, page.head, now);
                Ok(Feed {
                    events: page.events,
                    head: page.head,
                    freshness: Freshness::Live,
                })
            }
            Err(PortError::CursorExpired { oldest }) => Err(GatewayError::CursorExpired { oldest }),
            Err(PortError::Invalid(why)) => Err(self.invalid_cursor(auth, stream, after, why)),
            Err(e @ PortError::Unavailable { .. }) => {
                if !auth.allows(Permission::ReadEvents, &stream.repository) {
                    return Err(e.into());
                }
                let cached = lock(&self.cache).serve(stream, after, limit, now);
                cached.map_or(Err(e.into()), |c| {
                    Ok(Feed {
                        events: c.events,
                        head: c.head,
                        freshness: Freshness::Cached { as_of: c.as_of },
                    })
                })
            }
            Err(e) => Err(e.into()),
        }
    }

    /// A cursor the port called invalid is stale when it is past the head.
    fn invalid_cursor(
        &self,
        auth: &AuthContext,
        stream: &Stream,
        after: Option<Version>,
        why: String,
    ) -> GatewayError {
        let invalid = GatewayError::Port(PortError::Invalid(why));
        let Some(cursor) = after else {
            return invalid;
        };
        match self.head(auth, stream) {
            Ok(head) if head.is_none_or(|h| h < cursor) => {
                GatewayError::StaleCursor { cursor, head }
            }
            _ => invalid,
        }
    }

    /// The stream head. The port has no head call, so read one event from the
    /// oldest retained position.
    fn head(&self, auth: &AuthContext, stream: &Stream) -> Result<Option<Version>, PortError> {
        match self.port.read(auth, stream, None, 1) {
            Err(PortError::CursorExpired { oldest }) => {
                let before = Version::new(oldest.get() - 1);
                self.port.read(auth, stream, before, 1).map(|p| p.head)
            }
            other => other.map(|p| p.head),
        }
    }

    /// Where `stream` stands: the position to resume after once the reader has
    /// rebuilt its state from the source of truth. Needs `ReadEvents`.
    pub fn snapshot(&self, auth: &AuthContext, stream: &Stream) -> Result<Snapshot, GatewayError> {
        let now = self.charge(auth, Class::Read)?;
        match self.head(auth, stream) {
            Ok(head) => Ok(Snapshot {
                head,
                freshness: Freshness::Live,
            }),
            Err(e @ PortError::Unavailable { .. }) => {
                if !auth.allows(Permission::ReadEvents, &stream.repository) {
                    return Err(e.into());
                }
                let cached = lock(&self.cache).head(stream, now);
                cached.map_or(Err(e.into()), |(head, as_of)| {
                    Ok(Snapshot {
                        head,
                        freshness: Freshness::Cached { as_of },
                    })
                })
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Append `event` if the stream is still at `expected`. Needs `AppendEvents`.
    /// A retry under the same key returns the first outcome. Never served while
    /// the port is unavailable.
    pub fn publish(
        &self,
        auth: &AuthContext,
        key: &IdempotencyKey,
        stream: &Stream,
        event: &Event,
        expected: ExpectedVersion,
    ) -> Result<Appended, GatewayError> {
        self.charge(auth, Class::Write)?;
        self.port
            .append(auth, key, stream, event, expected)
            .map_err(|e| match e {
                PortError::VersionConflict { expected, actual } => GatewayError::StaleRevision {
                    expected: match expected {
                        ExpectedVersion::Absent => None,
                        ExpectedVersion::Exactly(v) => Some(v),
                    },
                    head: actual,
                },
                e => GatewayError::Port(e),
            })
    }
}

fn stale(e: FollowError) -> GatewayError {
    match e {
        FollowError::Rewound { cursor, head } => GatewayError::StaleCursor { cursor, head },
        FollowError::Gap { expected, found } => GatewayError::Gap { expected, found },
    }
}
