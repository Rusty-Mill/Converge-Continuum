//! A local worker whose Cargo target directory starts from a dependency cache.

use continuum_coordinator::Name;
use continuum_validation::Evidence;
use continuum_worker::{Assignment, Capabilities, LocalWorker, Worker, WorkerError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

/// The environment entry naming the candidate's own target directory.
pub const TARGET: &str = "CARGO_TARGET_DIR";

/// Runs [`LocalWorker`] with the candidate's target directory filled from
/// `seed` first and deleted afterwards. The copy is inside the attempt, so
/// its time counts as validation time.
///
/// `seed` must hold no artifact of a workspace member: a member's cached build
/// can look fresh for another candidate. `cargo clean --workspace` removes them.
pub struct Warm {
    pub inner: LocalWorker,
    pub seed: Option<PathBuf>,
}

impl Worker for Warm {
    fn name(&self) -> &Name {
        self.inner.name()
    }

    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    fn execute(
        &self,
        assignment: &Assignment,
        cancel: &AtomicBool,
    ) -> Result<Evidence, WorkerError> {
        let environment = assignment.task.inputs.environment();
        let Some(target) = environment.iter().find(|(k, _)| k == TARGET) else {
            return self.inner.execute(assignment, cancel);
        };
        let target = Path::new(&target.1);
        let io = |op, source| WorkerError::Io {
            op,
            path: target.to_path_buf(),
            source,
        };
        clear(target).map_err(|e| io("clear", e))?;
        if let Some(seed) = &self.seed {
            copy(seed, target).map_err(|e| io("seed", e))?;
        }
        let ran = self.inner.execute(assignment, cancel);
        clear(target).map_err(|e| io("clear", e))?;
        ran
    }
}

fn clear(dir: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Copy a tree of files and directories, keeping modification times: Cargo
/// compares them to decide what is fresh.
fn copy(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let to = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy(&entry.path(), &to)?;
            continue;
        }
        std::fs::copy(entry.path(), &to)?;
        let modified = entry.metadata()?.modified()?;
        std::fs::File::options()
            .write(true)
            .open(&to)?
            .set_modified(modified)?;
    }
    Ok(())
}
