//! What the worktree holds now, as a Git tree, computed without writing to the
//! repository: a private index and object directory, with the repository's
//! objects as a read-only alternate.

use continuum_git::hex;
use continuum_kernel::GitObjectId;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::Error;

static NEXT: AtomicU64 = AtomicU64::new(0);

/// True if the files in `dir` (tracked and untracked, ignored ones excepted)
/// are exactly `tree`. Starting the private index from `tree` keeps its modes
/// where the file system cannot express them (`core.fileMode=false`).
pub(crate) fn holds(dir: &Path, tree: &GitObjectId, scratch: &Path) -> Result<bool, Error> {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let tmp = scratch.join(format!("tree-{}-{n}", std::process::id()));
    let objects = tmp.join("objects");
    std::fs::create_dir_all(&objects).map_err(|e| Error::io("create tree scratch", &objects, e))?;
    let result = written_tree(dir, tree, &tmp, &objects);
    std::fs::remove_dir_all(&tmp).map_err(|e| Error::io("remove tree scratch", &tmp, e))?;
    Ok(result? == hex(tree))
}

fn written_tree(
    dir: &Path,
    tree: &GitObjectId,
    tmp: &Path,
    objects: &Path,
) -> Result<String, Error> {
    let common = git(
        dir,
        &[],
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let alternate = PathBuf::from(common).join("objects");
    let index = tmp.join("index");
    let env = [
        ("GIT_INDEX_FILE", index.as_os_str()),
        ("GIT_OBJECT_DIRECTORY", objects.as_os_str()),
        ("GIT_ALTERNATE_OBJECT_DIRECTORIES", alternate.as_os_str()),
    ];
    git(dir, &env, &["read-tree", &hex(tree)])?;
    git(dir, &env, &["add", "--all", "--", "."])?;
    git(dir, &env, &["write-tree"])
}

fn git(dir: &Path, env: &[(&str, &std::ffi::OsStr)], args: &[&str]) -> Result<String, Error> {
    let mut command = Command::new("git");
    continuum_git::clear_ambient_env(&mut command);
    let output = command
        .arg("-C")
        .arg(dir)
        .args(["-c", "core.autocrlf=false"])
        .args(args)
        .envs(env.iter().copied())
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| Error::io("run git", dir, e))?;
    if !output.status.success() {
        return Err(Error::Git {
            args: args.join(" "),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}
