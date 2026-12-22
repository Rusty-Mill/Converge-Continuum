//! `wait4`: the child and every descendant that was waited for.

use std::io;
use std::mem::MaybeUninit;
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, ExitStatus};

use crate::{PeakKind, Reading, Unmeasured, Usage, reading};

#[derive(Debug)]
pub struct Meter {
    /// This process's own peak resident bytes, read just after the spawn.
    ///
    /// Until it execs, a child runs on (a copy of) this process's memory, and
    /// the kernel keeps that peak in the child's `ru_maxrss`. A peak at or
    /// below this one therefore says nothing about the child, nor does one
    /// barely above it: the kernel's resident counters are approximate.
    floor: Option<u64>,
}

impl Meter {
    pub fn attach(_child: &Child) -> Self {
        Self { floor: own_peak() }
    }

    pub fn wait(&self, child: &mut Child, block: bool) -> io::Result<Option<(ExitStatus, Usage)>> {
        let pid =
            libc::pid_t::try_from(child.id()).map_err(|_| io::Error::other("pid out of range"))?;
        let flags = if block { 0 } else { libc::WNOHANG };
        let mut status = 0;
        let mut used = MaybeUninit::<libc::rusage>::zeroed();
        let reaped = loop {
            // SAFETY: both pointers are to live, writable values of the types
            // wait4 fills, and it keeps neither.
            let reaped = unsafe { libc::wait4(pid, &mut status, flags, used.as_mut_ptr()) };
            if reaped >= 0 {
                break reaped;
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        };
        if reaped == 0 {
            return Ok(None);
        }
        // SAFETY: rusage is plain integers, for which all zeroes is valid, and
        // wait4 filled it when it reaped the child.
        let used = unsafe { used.assume_init() };
        let status = ExitStatus::from_raw(status);
        Ok(Some((status, self.usage(status, &used))))
    }

    fn usage(&self, status: ExitStatus, used: &libc::rusage) -> Usage {
        let kind = Some(PeakKind::ProcessResident);
        if status.signal().is_some() {
            return Usage {
                peak_kind: kind,
                ..Usage::unmeasured(Unmeasured::Killed)
            };
        }
        Usage {
            cpu_us: reading(micros(used.ru_utime).saturating_add(micros(used.ru_stime))),
            peak_bytes: self.peak(used.ru_maxrss),
            peak_kind: kind,
        }
    }

    fn peak(&self, max_rss_kib: libc::c_long) -> Reading {
        let peak = u64::try_from(max_rss_kib).unwrap_or(0).saturating_mul(1024);
        match self.floor {
            None => Err(Unmeasured::Refused),
            Some(floor) if peak <= floor.saturating_add(floor / 8) => Err(Unmeasured::BelowRunner),
            Some(_) => reading(peak),
        }
    }
}

fn micros(t: libc::timeval) -> u64 {
    let seconds = u64::try_from(t.tv_sec).unwrap_or(0);
    let rest = u64::try_from(t.tv_usec).unwrap_or(0);
    seconds.saturating_mul(1_000_000).saturating_add(rest)
}

/// `VmHWM` of this process, in bytes.
fn own_peak() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find_map(|l| l.strip_prefix("VmHWM:"))?;
    let kib: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    kib.checked_mul(1024)
}
