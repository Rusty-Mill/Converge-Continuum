//! A job object: the child and every descendant, waited for or not.

use std::io;
use std::mem::size_of;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::process::{Child, ExitStatus};
use std::ptr::{null, null_mut};

use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOBOBJECTINFOCLASS, JobObjectBasicAccountingInformation,
    JobObjectExtendedLimitInformation, QueryInformationJobObject,
};

use crate::{PeakKind, Reading, Unmeasured, Usage, reading};

/// Accounting only: the job sets no limit and does not end its processes.
#[derive(Debug)]
pub struct Meter {
    /// `None` when the child could not be put in a job.
    job: Option<OwnedHandle>,
}

impl Meter {
    pub fn attach(child: &Child) -> Self {
        Self {
            job: job_of(child).ok(),
        }
    }

    pub fn wait(&self, child: &mut Child, block: bool) -> io::Result<Option<(ExitStatus, Usage)>> {
        let status = match block {
            true => Some(child.wait()?),
            false => child.try_wait()?,
        };
        Ok(status.map(|status| (status, self.usage())))
    }

    fn usage(&self) -> Usage {
        Usage {
            cpu_us: self.cpu(),
            peak_bytes: self.peak(),
            peak_kind: Some(PeakKind::JobCommitted),
        }
    }

    fn cpu(&self) -> Reading {
        let used: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION =
            self.query(JobObjectBasicAccountingInformation)?;
        let part = |ticks: i64| u64::try_from(ticks).unwrap_or(0);
        // Ticks of 100 ns.
        let ticks = part(used.TotalUserTime).saturating_add(part(used.TotalKernelTime));
        reading(ticks.div_ceil(10))
    }

    fn peak(&self) -> Reading {
        let used: JOBOBJECT_EXTENDED_LIMIT_INFORMATION =
            self.query(JobObjectExtendedLimitInformation)?;
        reading(used.PeakJobMemoryUsed as u64)
    }

    /// `T` must be the plain C structure that `class` fills.
    fn query<T: Default>(&self, class: JOBOBJECTINFOCLASS) -> Result<T, Unmeasured> {
        let job = self.job.as_ref().ok_or(Unmeasured::Refused)?;
        let mut info = T::default();
        // SAFETY: the handle is an open job, and the buffer is a live, writable
        // `T` whose exact size is passed.
        let ok = unsafe {
            QueryInformationJobObject(
                job.as_raw_handle(),
                class,
                (&raw mut info).cast(),
                size_of::<T>() as u32,
                null_mut(),
            )
        };
        match ok {
            0 => Err(Unmeasured::Refused),
            _ => Ok(info),
        }
    }
}

fn job_of(child: &Child) -> io::Result<OwnedHandle> {
    // SAFETY: both arguments may be null: default security and no name.
    let job = unsafe { CreateJobObjectW(null(), null()) };
    if job.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call returned a new handle that nothing else owns.
    let job = unsafe { OwnedHandle::from_raw_handle(job) };
    // SAFETY: both handles are open for the length of the call.
    match unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) } {
        0 => Err(io::Error::last_os_error()),
        _ => Ok(job),
    }
}
