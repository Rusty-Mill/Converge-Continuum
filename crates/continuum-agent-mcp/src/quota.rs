//! Per-principal call quotas: a fixed window per principal and class.

use crate::GatewayError;
use continuum_coordinator::{Clock, Millis};
use continuum_ports::{AuthContext, Principal};
use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

/// What a call is charged as. Writes are budgeted apart from reads so a reader
/// cannot starve a writer's budget and the reverse.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Class {
    Read,
    Write,
}

/// Calls allowed per principal and class in each window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub reads: u32,
    pub writes: u32,
    /// Window length in milliseconds, at least 1.
    pub window_ms: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            reads: 600,
            writes: 60,
            window_ms: 60_000,
        }
    }
}

/// Usage counters. Expired windows are dropped as new principals arrive, so
/// memory is bounded by the principals active within one window.
#[derive(Debug)]
pub struct Quota {
    limits: Limits,
    used: BTreeMap<(Principal, Class), (u64, u32)>,
}

impl Quota {
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            used: BTreeMap::new(),
        }
    }

    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// Charge one call, or refuse it with the milliseconds until the window resets.
    pub fn charge(&mut self, who: &Principal, class: Class, now: Millis) -> Result<(), u64> {
        let window = self.limits.window_ms.max(1);
        let start = now.0 - now.0 % window;
        let limit = match class {
            Class::Read => self.limits.reads,
            Class::Write => self.limits.writes,
        };
        let key = (who.clone(), class);
        if !self.used.contains_key(&key) {
            self.used.retain(|_, (s, _)| *s == start);
        }
        let slot = self.used.entry(key).or_insert((start, 0));
        if slot.0 != start {
            *slot = (start, 0);
        }
        if slot.1 >= limit {
            return Err(start + window - now.0);
        }
        slot.1 += 1;
        Ok(())
    }
}

/// A clock and a [`Quota`] shared by every tool of one server.
pub(crate) struct Meter {
    clock: Box<dyn Clock + Send + Sync>,
    quota: Mutex<Quota>,
}

impl std::fmt::Debug for Meter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Meter").finish_non_exhaustive()
    }
}

impl Meter {
    pub fn new(clock: Box<dyn Clock + Send + Sync>, limits: Limits) -> Self {
        Self {
            clock,
            quota: Mutex::new(Quota::new(limits)),
        }
    }

    pub fn limits(&self) -> Limits {
        self.lock().limits()
    }

    /// Charge one call to the caller and return the time it was charged at.
    pub fn charge(&self, auth: &AuthContext, class: Class) -> Result<Millis, GatewayError> {
        let now = self.clock.now();
        self.lock()
            .charge(auth.principal(), class, now)
            .map_err(|retry_after_ms| GatewayError::QuotaExceeded { retry_after_ms })?;
        Ok(now)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Quota> {
        // Counters stay consistent after any panic.
        self.quota.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn who(name: &str) -> Principal {
        Principal::new(name).expect("principal")
    }

    #[test]
    fn refuses_past_the_limit_until_the_window_resets() {
        let mut q = Quota::new(Limits {
            reads: 2,
            writes: 1,
            window_ms: 1000,
        });
        let a = who("a");
        assert!(q.charge(&a, Class::Read, Millis(10)).is_ok());
        assert!(q.charge(&a, Class::Read, Millis(20)).is_ok());
        assert_eq!(q.charge(&a, Class::Read, Millis(400)), Err(600));
        assert!(q.charge(&a, Class::Write, Millis(400)).is_ok());
        assert!(q.charge(&who("b"), Class::Read, Millis(400)).is_ok());
        assert!(q.charge(&a, Class::Read, Millis(1000)).is_ok());
    }

    #[test]
    fn a_zero_limit_refuses_everything() {
        let mut q = Quota::new(Limits {
            reads: 0,
            writes: 0,
            window_ms: 10,
        });
        assert_eq!(q.charge(&who("a"), Class::Write, Millis(3)), Err(7));
    }
}
