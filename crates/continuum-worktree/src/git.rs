//! The `git` processes this adapter runs, each with the ambient repository
//! environment cleared and replace refs off, so every read and write names
//! exactly the repository and objects the caller pinned.
use crate::Error;
use continuum_git::hex;
use continuum_kernel::{FileMode, FileState, GitObjectId, GitPath};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// `git -C <dir> <args>`, with `input` on stdin; trimmed stdout on success.
pub(crate) fn run(dir: &Path, args: &[&str], input: &[u8]) -> Result<String, Error> {
    let mut command = Command::new("git");
    continuum_git::clear_ambient_env(&mut command);
    let mut child = command
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input)?;
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(Error::Command {
            args: args.join(" "),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }
    let text = String::from_utf8(output.stdout).map_err(|_| Error::Command {
        args: args.join(" "),
        stderr: "non-UTF-8 output".to_owned(),
    })?;
    Ok(text.trim_end_matches(['\n', '\r']).to_owned())
}

fn mode(mode: FileMode) -> &'static str {
    match mode {
        FileMode::Regular => "100644",
        FileMode::Executable => "100755",
        FileMode::Symlink => "120000",
        FileMode::Gitlink => "160000",
    }
}

/// `update-index -z --index-info` input: removals first, so a path may turn from
/// a file into a directory or back, then additions.
pub(crate) fn index_info(entries: &BTreeMap<GitPath, Option<FileState>>, zero: &str) -> Vec<u8> {
    let line = |out: &mut Vec<u8>, mode: &str, object: &str, path: &GitPath| {
        out.extend_from_slice(format!("{mode} {object}\t").as_bytes());
        out.extend_from_slice(path.as_bytes());
        out.push(0);
    };
    let mut out = Vec::new();
    for (path, _) in entries.iter().filter(|(_, state)| state.is_none()) {
        line(&mut out, "0", zero, path);
    }
    for (path, state) in entries {
        if let Some(state) = state {
            line(&mut out, mode(state.mode), &hex(&state.object), path);
        }
    }
    out
}

/// The all-zero object name of `id`'s format, which `--index-info` reads as removal.
pub(crate) fn zero_like(id: &GitObjectId) -> String {
    "0".repeat(id.as_bytes().len() * 2)
}
