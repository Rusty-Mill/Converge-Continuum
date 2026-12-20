//! Requests, budgets and policy: the scheduler's validated inputs.

use std::collections::BTreeSet;
use std::fmt;

/// Milliseconds on the caller's clock. The scheduler never reads a clock.
pub type Millis = u64;

/// Longest workstream or lock name, in bytes.
pub const MAX_NAME: usize = 128;

/// A request's identity: the 32 bytes of the coordinator `JobId` it schedules.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RequestId(pub [u8; 32]);

/// Equivalence key of a validation: the 32 bytes of its `ValidationKey`, which
/// binds every input byte for byte. Equal keys mean equivalent validations;
/// nothing else is treated as equivalent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EvidenceKey(pub [u8; 32]);

/// Which budget a request draws on. The two never borrow from each other, so
/// agent development cannot starve integration validation or the reverse.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Class {
    /// Validation of an exact integration candidate.
    Validation,
    /// An agent's development workspace or build.
    Development,
}

/// Urgency taken from the work authority (Mill Board): higher is more urgent.
/// The caller maps board priorities onto this scale.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Priority(pub u8);

/// A validated, non-empty name of at most [`MAX_NAME`] bytes.
fn name(kind: &'static str, value: &str) -> Result<String, Error> {
    if value.is_empty() || value.len() > MAX_NAME || value.chars().any(char::is_control) {
        return Err(Error::InvalidName(kind));
    }
    Ok(value.to_owned())
}

/// An independent line of work, such as a Mill Board card or project. Fairness
/// shares capacity between workstreams.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Workstream(String);

impl Workstream {
    pub fn new(value: &str) -> Result<Self, Error> {
        name("workstream", value).map(Self)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// An exclusive resource, such as a target branch or a contended path set. Two
/// requests holding the same lock never run at once.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Lock(String);

impl Lock {
    pub fn new(value: &str) -> Result<Self, Error> {
        name("lock", value).map(Self)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// An amount of CPU, memory, disk and worker slots: a demand, a budget or a
/// reservation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Resources {
    /// Thousandths of a CPU core.
    pub cpu_millis: u64,
    pub memory_mib: u64,
    pub disk_mib: u64,
    /// Worker slots.
    pub slots: u32,
}

impl Resources {
    pub const ZERO: Self = Self {
        cpu_millis: 0,
        memory_mib: 0,
        disk_mib: 0,
        slots: 0,
    };

    /// Whether `self` fits within `budget` in every dimension.
    pub fn fits(&self, budget: &Self) -> bool {
        self.cpu_millis <= budget.cpu_millis
            && self.memory_mib <= budget.memory_mib
            && self.disk_mib <= budget.disk_mib
            && self.slots <= budget.slots
    }

    pub fn saturating_add(&self, other: &Self) -> Self {
        Self {
            cpu_millis: self.cpu_millis.saturating_add(other.cpu_millis),
            memory_mib: self.memory_mib.saturating_add(other.memory_mib),
            disk_mib: self.disk_mib.saturating_add(other.disk_mib),
            slots: self.slots.saturating_add(other.slots),
        }
    }

    pub fn saturating_sub(&self, other: &Self) -> Self {
        Self {
            cpu_millis: self.cpu_millis.saturating_sub(other.cpu_millis),
            memory_mib: self.memory_mib.saturating_sub(other.memory_mib),
            disk_mib: self.disk_mib.saturating_sub(other.disk_mib),
            slots: self.slots.saturating_sub(other.slots),
        }
    }
}

/// One unit of work to admit: a validation or development job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub id: RequestId,
    pub workstream: Workstream,
    pub class: Class,
    pub priority: Priority,
    /// Reserved in full before admission and released when it ends. At least
    /// one slot.
    pub demand: Resources,
    /// Requests that must pass (or reuse passing evidence) first. Each must
    /// already be submitted, so prerequisites form a DAG by construction.
    pub needs: BTreeSet<RequestId>,
    /// Exclusive resources held while running.
    pub locks: BTreeSet<Lock>,
    /// The validation's equivalence key, if it produces reusable evidence.
    pub evidence: Option<EvidenceKey>,
}

/// The scheduler's fixed rules. Nothing in the scheduler changes them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Policy {
    pub validation: Resources,
    pub development: Resources,
    /// Waiting this long raises a request's effective priority by one step.
    pub aging_step_ms: Millis,
    /// A request waiting at least this long is starving: it ranks first, and if
    /// it does not fit, the capacity it needs is held back from lower-ranked
    /// requests until it does.
    pub starvation_ms: Millis,
    /// Most slots of one class a workstream may hold while another workstream
    /// has ready work in that class. A workstream holding none may always
    /// start one request, however large.
    pub workstream_slots: u32,
    /// Most requests waiting (queued or following) at once; more is refused.
    pub max_waiting: usize,
}

impl Policy {
    /// Checks the policy is usable.
    pub fn validate(&self) -> Result<(), Error> {
        if self.aging_step_ms == 0 {
            return Err(Error::InvalidPolicy("aging_step_ms must be at least 1"));
        }
        if self.workstream_slots == 0 {
            return Err(Error::InvalidPolicy("workstream_slots must be at least 1"));
        }
        if self.max_waiting == 0 {
            return Err(Error::InvalidPolicy("max_waiting must be at least 1"));
        }
        Ok(())
    }

    pub fn capacity(&self, class: Class) -> &Resources {
        match class {
            Class::Validation => &self.validation,
            Class::Development => &self.development,
        }
    }
}

/// Why a call was refused. A refused call changes nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidPolicy(&'static str),
    InvalidName(&'static str),
    /// A request needs at least one worker slot.
    NoSlots(RequestId),
    /// The id was submitted before.
    Duplicate(RequestId),
    /// A prerequisite was never submitted.
    UnknownPrerequisite {
        request: RequestId,
        needs: RequestId,
    },
    /// The demand exceeds the class's whole budget: it could never run.
    Unserved {
        request: RequestId,
        class: Class,
    },
    /// Backpressure: too many requests are waiting. Submit again later.
    Saturated {
        waiting: usize,
        limit: usize,
    },
    /// No such request.
    Unknown(RequestId),
    /// The request is not running, so it cannot finish.
    NotRunning(RequestId),
    /// The request already settled.
    Settled(RequestId),
}

impl fmt::Display for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPolicy(why) => write!(f, "invalid policy: {why}"),
            Self::InvalidName(kind) => write!(f, "invalid {kind} name"),
            Self::NoSlots(r) => write!(f, "request {r} demands no worker slot"),
            Self::Duplicate(r) => write!(f, "request {r} already submitted"),
            Self::UnknownPrerequisite { request, needs } => {
                write!(f, "request {request} needs unknown request {needs}")
            }
            Self::Unserved { request, class } => {
                write!(f, "request {request} exceeds the whole {class:?} budget")
            }
            Self::Saturated { waiting, limit } => {
                write!(f, "{waiting} requests waiting, limit {limit}: submit later")
            }
            Self::Unknown(r) => write!(f, "unknown request {r}"),
            Self::NotRunning(r) => write!(f, "request {r} is not running"),
            Self::Settled(r) => write!(f, "request {r} already settled"),
        }
    }
}

impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(cpu: u64, mem: u64, disk: u64, slots: u32) -> Resources {
        Resources {
            cpu_millis: cpu,
            memory_mib: mem,
            disk_mib: disk,
            slots,
        }
    }

    #[test]
    fn fits_needs_every_dimension() {
        let budget = r(4000, 8192, 1024, 2);
        assert!(r(4000, 8192, 1024, 2).fits(&budget));
        assert!(!r(4001, 0, 0, 0).fits(&budget));
        assert!(!r(0, 8193, 0, 0).fits(&budget));
        assert!(!r(0, 0, 1025, 0).fits(&budget));
        assert!(!r(0, 0, 0, 3).fits(&budget));
    }

    #[test]
    fn arithmetic_saturates() {
        let max = r(u64::MAX, u64::MAX, u64::MAX, u32::MAX);
        assert_eq!(max.saturating_add(&r(1, 1, 1, 1)), max);
        assert_eq!(
            Resources::ZERO.saturating_sub(&r(1, 1, 1, 1)),
            Resources::ZERO
        );
    }

    #[test]
    fn names_are_bounded() {
        assert!(Workstream::new("card-920").is_ok());
        assert_eq!(Workstream::new(""), Err(Error::InvalidName("workstream")));
        assert!(Lock::new(&"x".repeat(MAX_NAME)).is_ok());
        assert_eq!(
            Lock::new(&"x".repeat(MAX_NAME + 1)),
            Err(Error::InvalidName("lock"))
        );
        assert_eq!(Lock::new("a\nb"), Err(Error::InvalidName("lock")));
    }
}
