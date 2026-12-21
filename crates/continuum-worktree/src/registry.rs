//! One repository's worktree registrations, changed one at a time.
//!
//! `git worktree add` and `remove` read the administrative files of every
//! registered worktree and take no lock, so either fails when it meets another
//! worktree whose files are half written or half deleted.
use crate::{Error, git};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

const LOCK_FILE: &str = "continuum-worktree.lock";

/// Runs `git worktree` commands on one repository under an exclusive lock on a
/// file in its common Git directory, so they exclude each other across threads
/// and processes.
///
/// This process holds the lock, not the `git` child. If it dies mid-command the
/// operating system releases the lock while that child may still be running, so
/// exclusion is not guaranteed across a crash.
#[derive(Debug)]
pub(crate) struct Registry {
    repo: PathBuf,
    lock: PathBuf,
}

impl Registry {
    pub(crate) fn open(repo: &Path) -> Result<Self, Error> {
        let common = git::run(
            repo,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            b"",
        )?;
        Ok(Self {
            repo: repo.to_path_buf(),
            lock: Path::new(&common).join(LOCK_FILE),
        })
    }

    /// `git worktree <args>`, waiting for any other holder of the lock first.
    pub(crate) fn run(&self, args: &[&str]) -> Result<(), Error> {
        let _held = self.hold()?;
        git::run(&self.repo, &[&["worktree"], args].concat(), b"")?;
        Ok(())
    }

    /// The lock, held until the file is dropped. The file is never deleted: a
    /// waiter could hold the lock of the deleted one.
    fn hold(&self) -> Result<File, Error> {
        // Not `append`: Windows denies locking a handle opened only to append.
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&self.lock)?;
        file.lock()?;
        Ok(file)
    }
}
