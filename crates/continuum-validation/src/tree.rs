//! Whether the worktree still holds a given Git tree, read without writing to
//! the repository: only a private index is written.
//!
//! The files may be the work of code nobody trusts, and Git runs here with the
//! caller's rights. So no command here may enter a repository nested in the
//! worktree: its configuration can name programs. `git add` and `git status` do.

use continuum_git::hex;
use continuum_kernel::GitObjectId;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::Error;

static NEXT: AtomicU64 = AtomicU64::new(0);

/// True if the files in `dir` (tracked and untracked, ignored ones excepted)
/// are exactly `tree`. Starting the private index from `tree` keeps its modes
/// where the file system cannot express them (`core.fileMode=false`).
pub(crate) fn holds(dir: &Path, tree: &GitObjectId, scratch: &Path) -> Result<bool, Error> {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let tmp = scratch.join(format!("tree-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&tmp).map_err(|e| Error::io("create tree scratch", &tmp, e))?;
    let result = same(dir, tree, &tmp.join("index"));
    std::fs::remove_dir_all(&tmp).map_err(|e| Error::io("remove tree scratch", &tmp, e))?;
    result
}

fn same(dir: &Path, tree: &GitObjectId, index: &Path) -> Result<bool, Error> {
    succeeded(dir, index, &["read-tree", &hex(tree)])?;
    // Names a nested repository by its directory and does not enter it.
    let others = ["ls-files", "--others", "--exclude-standard"];
    if !succeeded(dir, index, &others)?.stdout.is_empty() {
        return Ok(false);
    }
    // Compares every file's content, because the new index knows no times. Of
    // a submodule it reads only which commit is checked out.
    let refresh = ["update-index", "--really-refresh"];
    let output = git(dir, index, &refresh)?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(failure(&refresh, &output)),
    }
}

fn succeeded(dir: &Path, index: &Path, args: &[&str]) -> Result<Output, Error> {
    let output = git(dir, index, args)?;
    match output.status.success() {
        true => Ok(output),
        false => Err(failure(args, &output)),
    }
}

fn failure(args: &[&str], output: &Output) -> Error {
    Error::Git {
        args: args.join(" "),
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
    }
}

fn git(dir: &Path, index: &Path, args: &[&str]) -> Result<Output, Error> {
    let mut command = Command::new("git");
    continuum_git::clear_ambient_env(&mut command);
    command
        .arg("-C")
        .arg(dir)
        .args(["-c", "core.autocrlf=false"])
        .args(args)
        .env("GIT_INDEX_FILE", index)
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| Error::io("run git", dir, e))
}
