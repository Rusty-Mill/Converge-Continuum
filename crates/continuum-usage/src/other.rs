//! No measurement: the child runs, and its usage says it is unsupported.

use std::io;
use std::process::{Child, ExitStatus};

use crate::{Unmeasured, Usage};

#[derive(Debug)]
pub struct Meter;

impl Meter {
    pub fn attach(_child: &Child) -> Self {
        Self
    }

    pub fn wait(&self, child: &mut Child, block: bool) -> io::Result<Option<(ExitStatus, Usage)>> {
        let status = match block {
            true => Some(child.wait()?),
            false => child.try_wait()?,
        };
        Ok(status.map(|status| (status, Usage::unmeasured(Unmeasured::Unsupported))))
    }
}
