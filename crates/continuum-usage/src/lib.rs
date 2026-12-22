//! CPU time and peak memory of one child process and its descendants.
//!
//! [`Metered`] wraps a spawned [`Child`] and returns its [`Usage`] with its exit
//! status. What the operating system cannot attribute to the child is
//! [`Unmeasured`] with a reason, never zero: a [`Reading`] cannot hold zero.
//! This crate exists to keep the platform calls, and their `unsafe`, out of
//! `continuum-validation`. See `docs/resource-usage-v1.md`.

use std::io;
use std::num::NonZeroU64;
use std::process::{Child, Command, ExitStatus};

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod sys;
#[cfg(windows)]
#[path = "windows.rs"]
mod sys;
#[cfg(not(any(target_os = "linux", windows)))]
#[path = "other.rs"]
mod sys;

/// Why a value was not measured.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Unmeasured {
    /// The process was never started.
    NotRun,
    /// The record predates usage measurement.
    NotRecorded,
    /// No measurement is implemented for this platform.
    Unsupported,
    /// Linux: a signal ended the process, so descendants it had not waited for
    /// are uncounted and the total would be too low.
    Killed,
    /// Linux: the peak is not clearly above the runner's own, which the kernel carries
    /// into every child it starts, so the child's own peak is unknown.
    BelowRunner,
    /// The operating system reported zero: too little for its accounting to see.
    BelowResolution,
    /// The operating system refused to account for the process.
    Refused,
}

/// A measured value above zero, or why there is none.
pub type Reading = Result<NonZeroU64, Unmeasured>;

/// What a peak memory reading counts. The two are not comparable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeakKind {
    /// Linux: the largest resident set of any single process.
    ProcessResident,
    /// Windows: the most memory all processes had committed at one time.
    JobCommitted,
}

/// Resources used by a process and the descendants its platform accounts for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Usage {
    /// User and kernel time together, in microseconds.
    pub cpu_us: Reading,
    pub peak_bytes: Reading,
    /// `None` when nothing was measured on any known platform.
    pub peak_kind: Option<PeakKind>,
}

impl Usage {
    /// Nothing measured, for one reason.
    pub const fn unmeasured(why: Unmeasured) -> Self {
        Self {
            cpu_us: Err(why),
            peak_bytes: Err(why),
            peak_kind: None,
        }
    }
}

/// A running child whose usage is read as it is reaped.
#[derive(Debug)]
pub struct Metered {
    child: Child,
    meter: sys::Meter,
    done: Option<(ExitStatus, Usage)>,
}

impl Metered {
    /// Spawn `command` and start accounting for it. A platform that refuses to
    /// account does not fail the spawn: the usage says so instead.
    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        let child = command.spawn()?;
        let meter = sys::Meter::attach(&child);
        Ok(Self {
            child,
            meter,
            done: None,
        })
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// The exit status and usage if the child has ended, without blocking.
    pub fn try_wait(&mut self) -> io::Result<Option<(ExitStatus, Usage)>> {
        self.reap(false)
    }

    /// Kill the child itself, not its descendants, reap it and return its usage.
    /// A child that has already ended keeps its own exit status.
    pub fn kill(&mut self) -> io::Result<Usage> {
        // Once reaped, the process id may belong to another process.
        if let Some((_, usage)) = self.done {
            return Ok(usage);
        }
        match self.child.kill() {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::InvalidInput => {} // already exited
            Err(e) => return Err(e),
        }
        match self.reap(true)? {
            Some((_, usage)) => Ok(usage),
            None => Err(io::Error::other("a blocking wait returned no status")),
        }
    }

    fn reap(&mut self, block: bool) -> io::Result<Option<(ExitStatus, Usage)>> {
        if self.done.is_none() {
            self.done = self.meter.wait(&mut self.child, block)?;
        }
        Ok(self.done)
    }
}

#[cfg(any(target_os = "linux", windows))]
fn reading(value: u64) -> Reading {
    NonZeroU64::new(value).ok_or(Unmeasured::BelowResolution)
}
