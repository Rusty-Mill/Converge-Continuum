//! Publish-once files: stage, fsync, hard-link without replacing, sync the directory.
//!
//! Same protocol as the change store's object writes (`docs/change-store-v1.md`).

use crate::log::LogError;
use std::{
    fs::{File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    process,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_STAGING_ATTEMPTS: u32 = 16;

pub(crate) enum Linked {
    Created,
    Exists,
}

/// Private staging directory whose files become targets only by hard link.
#[derive(Debug)]
pub(crate) struct Staging {
    dir: PathBuf,
    counter: AtomicU64,
}

impl Staging {
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            counter: AtomicU64::new(0),
        }
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// Durably write `bytes`, then link them to `target`. An existing target is kept.
    pub(crate) fn publish(&self, target: &Path, bytes: &[u8]) -> Result<Linked, LogError> {
        let (staged, mut file) = self.create()?;
        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(io_err("write staging file", &staged))?;
        drop(file);
        let linked = match std::fs::hard_link(&staged, target) {
            Ok(()) => Linked::Created,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Linked::Exists,
            Err(e) => {
                // The link error is the one to report; a leftover staging file is harmless.
                let _ = std::fs::remove_file(&staged);
                return Err(io_err("link record", target)(e));
            }
        };
        if let Some(parent) = target.parent() {
            sync_dir(parent)?;
        }
        std::fs::remove_file(&staged).map_err(io_err("remove staging file", &staged))?;
        Ok(linked)
    }

    fn create(&self) -> Result<(PathBuf, File), LogError> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        for _ in 0..MAX_STAGING_ATTEMPTS {
            let n = self.counter.fetch_add(1, Ordering::Relaxed);
            let path = self.dir.join(format!("{}-{nanos}-{n}.tmp", process::id()));
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => return Ok((path, file)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(io_err("create staging file", &path)(e)),
            }
        }
        Err(io_err("create staging file", &self.dir)(
            io::ErrorKind::AlreadyExists.into(),
        ))
    }
}

pub(crate) fn io_err(op: &'static str, path: &Path) -> impl FnOnce(io::Error) -> LogError {
    let path = path.to_path_buf();
    move |source| LogError::Io { op, path, source }
}

/// Persist directory entries (new links and subdirectories) across power loss.
#[cfg(unix)]
pub(crate) fn sync_dir(dir: &Path) -> Result<(), LogError> {
    File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(io_err("sync directory", dir))
}

/// Flush a directory handle (`FlushFileBuffers`); needs backup semantics and write access.
#[cfg(windows)]
pub(crate) fn sync_dir(dir: &Path) -> Result<(), LogError> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(dir)
        .and_then(|d| d.sync_all())
        .map_err(io_err("sync directory", dir))
}

/// No known directory barrier: refuse rather than claim durability.
#[cfg(not(any(unix, windows)))]
pub(crate) fn sync_dir(dir: &Path) -> Result<(), LogError> {
    Err(io_err("sync directory", dir)(
        io::ErrorKind::Unsupported.into(),
    ))
}
