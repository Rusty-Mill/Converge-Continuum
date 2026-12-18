//! Bounded, read-only copy of recently read events, for reads while the port
//! is unavailable. It holds only what some authorized read already returned,
//! is answered only to callers the gateway has checked, is marked with the
//! time it was read, and is never used for writes.

use continuum_coordinator::Millis;
use continuum_ports::{Recorded, Stream, Version};
use std::collections::{BTreeMap, VecDeque};

/// What the cache keeps and for how long.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CachePolicy {
    /// Events kept per stream (the newest).
    pub events: usize,
    /// Streams kept (the most recently read).
    pub streams: usize,
    /// Oldest copy served, in milliseconds since it was read.
    pub max_age_ms: u64,
}

impl Default for CachePolicy {
    fn default() -> Self {
        Self {
            events: 256,
            streams: 64,
            max_age_ms: 5 * 60_000,
        }
    }
}

#[derive(Debug)]
struct Window {
    /// Contiguous, oldest first.
    events: VecDeque<Recorded>,
    head: Option<Version>,
    as_of: Millis,
}

/// A cached answer: events after the cursor, the head and when it was read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cached {
    pub events: Vec<Recorded>,
    pub head: Option<Version>,
    pub as_of: Millis,
}

#[derive(Debug)]
pub struct Cache {
    policy: CachePolicy,
    windows: BTreeMap<Stream, Window>,
}

impl Cache {
    pub fn new(policy: CachePolicy) -> Self {
        Self {
            policy,
            windows: BTreeMap::new(),
        }
    }

    /// Keep a live read: `events` came contiguously after `after`.
    pub fn record(
        &mut self,
        stream: &Stream,
        after: Option<Version>,
        events: &[Recorded],
        head: Option<Version>,
        now: Millis,
    ) {
        if self.policy.events == 0 || self.policy.streams == 0 {
            return;
        }
        let window = self.windows.entry(stream.clone()).or_insert(Window {
            events: VecDeque::new(),
            head,
            as_of: now,
        });
        let last = window.events.back().map(|r| r.position);
        if !events.is_empty() && last != after {
            window.events.clear();
        }
        window.events.extend(events.iter().cloned());
        while window.events.len() > self.policy.events {
            window.events.pop_front();
        }
        window.head = head;
        window.as_of = now;
        while self.windows.len() > self.policy.streams {
            let stalest = self
                .windows
                .iter()
                .min_by_key(|(_, w)| w.as_of)
                .map(|(s, _)| s.clone());
            if let Some(s) = stalest {
                self.windows.remove(&s);
            }
        }
    }

    /// Up to `limit` cached events after `after`, if the copy is young enough and
    /// covers that cursor.
    pub fn serve(
        &self,
        stream: &Stream,
        after: Option<Version>,
        limit: usize,
        now: Millis,
    ) -> Option<Cached> {
        let window = self.windows.get(stream)?;
        if now.0.saturating_sub(window.as_of.0) > self.policy.max_age_ms {
            return None;
        }
        if after.is_some_and(|a| window.head.is_none_or(|h| a > h)) {
            return None;
        }
        // At the head the answer is empty; otherwise the next event must be cached,
        // or the caller would get an empty page it can never advance past.
        if after != window.head {
            let next = after.map_or(Some(Version::FIRST), Version::next)?;
            let first = window.events.front()?.position;
            let last = window.events.back()?.position;
            if next < first || next > last {
                return None;
            }
        }
        let events = window
            .events
            .iter()
            .filter(|r| after.is_none_or(|a| r.position > a))
            .take(limit)
            .cloned()
            .collect();
        Some(Cached {
            events,
            head: window.head,
            as_of: window.as_of,
        })
    }

    /// The cached head and its age, for a snapshot while unavailable.
    pub fn head(&self, stream: &Stream, now: Millis) -> Option<(Option<Version>, Millis)> {
        let window = self.windows.get(stream)?;
        if now.0.saturating_sub(window.as_of.0) > self.policy.max_age_ms {
            return None;
        }
        Some((window.head, window.as_of))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use continuum_ports::{Event, EventKind, RepositoryId, StreamName};

    fn v(n: u64) -> Version {
        Version::new(n).expect("nonzero")
    }
    fn stream() -> Stream {
        Stream {
            repository: RepositoryId::new("r").expect("repo"),
            name: StreamName::new("s").expect("name"),
        }
    }
    fn rec(n: u64) -> Recorded {
        let kind = EventKind::new("k").expect("kind");
        Recorded {
            position: v(n),
            event: Event::new(kind, 1, vec![n as u8]).expect("event"),
        }
    }
    fn policy(events: usize) -> CachePolicy {
        CachePolicy {
            events,
            streams: 2,
            max_age_ms: 100,
        }
    }

    #[test]
    fn serves_what_was_read_while_young() {
        let mut c = Cache::new(policy(8));
        c.record(&stream(), None, &[rec(1), rec(2)], Some(v(3)), Millis(10));
        c.record(&stream(), Some(v(2)), &[rec(3)], Some(v(3)), Millis(20));
        let got = c.serve(&stream(), Some(v(1)), 10, Millis(50)).expect("hit");
        assert_eq!(got.events, vec![rec(2), rec(3)]);
        assert_eq!((got.head, got.as_of), (Some(v(3)), Millis(20)));
        assert!(c.serve(&stream(), Some(v(1)), 10, Millis(121)).is_none());
    }

    #[test]
    fn refuses_cursors_it_does_not_cover() {
        let mut c = Cache::new(policy(2));
        c.record(
            &stream(),
            None,
            &[rec(1), rec(2), rec(3)],
            Some(v(3)),
            Millis(0),
        );
        assert!(c.serve(&stream(), None, 10, Millis(0)).is_none());
        assert!(c.serve(&stream(), Some(v(1)), 10, Millis(0)).is_some());
        assert!(c.serve(&stream(), Some(v(4)), 10, Millis(0)).is_none());
    }

    #[test]
    fn a_cursor_between_the_cached_events_and_the_head_is_a_miss() {
        let mut c = Cache::new(policy(8));
        c.record(&stream(), None, &[rec(1), rec(2)], Some(v(5)), Millis(0));
        assert!(c.serve(&stream(), Some(v(1)), 10, Millis(0)).is_some());
        assert!(c.serve(&stream(), Some(v(2)), 10, Millis(0)).is_none());
        assert!(c.serve(&stream(), Some(v(3)), 10, Millis(0)).is_none());
        let at_head = c
            .serve(&stream(), Some(v(5)), 10, Millis(0))
            .expect("caught up");
        assert!(at_head.events.is_empty());
        let other = Stream {
            repository: RepositoryId::new("r").expect("repo"),
            name: StreamName::new("empty").expect("name"),
        };
        c.record(&other, None, &[], None, Millis(0));
        let empty = c.serve(&other, None, 10, Millis(0)).expect("empty stream");
        assert!(empty.events.is_empty());
    }

    #[test]
    fn a_non_contiguous_read_restarts_the_window() {
        let mut c = Cache::new(policy(8));
        c.record(&stream(), None, &[rec(1)], Some(v(9)), Millis(0));
        c.record(&stream(), Some(v(7)), &[rec(8)], Some(v(9)), Millis(0));
        assert!(c.serve(&stream(), Some(v(1)), 10, Millis(0)).is_none());
        let got = c.serve(&stream(), Some(v(7)), 10, Millis(0)).expect("hit");
        assert_eq!(got.events, vec![rec(8)]);
    }
}
