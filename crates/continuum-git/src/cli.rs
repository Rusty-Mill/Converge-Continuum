//! Read-only adapter over the `git` executable.
//!
//! Uses one long-lived `git cat-file --batch-command` process and plain
//! `rev-parse` queries. It runs no command that updates refs or writes objects,
//! and disables replace refs so an ID always names its stored bytes. Every
//! child clears the ambient repository-scoped variables, so the repository
//! read, and its config, is always the one the caller named.
use crate::{Error, ObjectFormat, ObjectKind, ObjectReader, hex};
use continuum_kernel::GitObjectId;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

pub struct GitCli {
    git_dir: PathBuf,
    format: ObjectFormat,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

/// Repository-scoped variables a hook, linked worktree or `git -c` caller may
/// export, cleared for every child so the repository read, and how it is read,
/// is exactly the one the caller named. Git's own list (`git rev-parse
/// --local-env-vars`), plus `GIT_NAMESPACE`, less `GIT_NO_REPLACE_OBJECTS`,
/// which `git()` below sets itself.
///
/// - Location: these override `-C path` discovery, and the object variables
///   even `--git-dir`.
/// - Config: `-c` settings, `GIT_CONFIG_COUNT` pairs (Git ignores the
///   `GIT_CONFIG_KEY_n`/`VALUE_n` pairs once the count is gone) and the
///   `git config` file override, any of which could add or hide settings such
///   as the partial-clone markers `open` refuses.
/// - History and refs: the graft and shallow files would cut or rewrite the
///   parent walks `resolve_commit` performs (`~`, `^`); the replace-ref base
///   and namespace are inert here but repository-scoped all the same. The
///   named repository's own `info/grafts` and `shallow` still apply, as they
///   should.
///
/// Left alone: `GIT_CONFIG_GLOBAL`, `GIT_CONFIG_SYSTEM` and
/// `GIT_CONFIG_NOSYSTEM` choose the user's own config, not the repository's;
/// `GIT_CEILING_DIRECTORIES` and `GIT_DISCOVERY_ACROSS_FILESYSTEM` can only
/// stop or extend the upward walk; the nearest repository still wins.
const AMBIENT_ENV: [&str; 15] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_PREFIX",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_INDEX_FILE",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_GRAFT_FILE",
    "GIT_SHALLOW_FILE",
    "GIT_REPLACE_REF_BASE",
    "GIT_NAMESPACE",
];

/// Clear every ambient repository-scoped Git variable on `command`, so a git
/// child reads only the repository, and config, its arguments name. The one
/// list for the workspace: every git child that names its own repository uses
/// this.
pub fn clear_ambient_env(command: &mut Command) -> &mut Command {
    for name in AMBIENT_ENV {
        command.env_remove(name);
    }
    command
}

fn git(git_dir: Option<&Path>) -> Command {
    let mut command = Command::new("git");
    clear_ambient_env(&mut command);
    // Exact bytes only: no replace refs, and no on-demand fetch (Git 2.44+) that
    // would write promisor packs. Older Git ignores the latter; `open` rejects
    // partial clones so the read-only guarantee does not depend on it.
    command.env("GIT_NO_REPLACE_OBJECTS", "1");
    command.env("GIT_NO_LAZY_FETCH", "1");
    if let Some(dir) = git_dir {
        command.arg("--git-dir").arg(dir);
    }
    command
}

fn run(mut command: Command) -> Result<String, Error> {
    let output = command.stdin(Stdio::null()).output()?;
    if !output.status.success() {
        return Err(Error::Git(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    let text =
        String::from_utf8(output.stdout).map_err(|_| Error::Git("non-UTF-8 output".into()))?;
    Ok(text.trim_end_matches(['\n', '\r']).to_owned())
}

fn protocol(detail: &str) -> Error {
    Error::Git(format!("cat-file protocol: {detail}"))
}

/// A partial clone can fetch missing objects on read, which writes packs.
fn reject_partial_clone(git_dir: &Path) -> Result<(), Error> {
    let mut query = git(Some(git_dir));
    query.args([
        "config",
        "--get-regexp",
        r"^(extensions\.partialclone|remote\..*\.promisor)$",
    ]);
    let output = query.stdin(Stdio::null()).output()?;
    // Exit 1 means no matching key; any match, or any other failure, is refused.
    match output.status.code() {
        Some(1) => Ok(()),
        Some(0) => Err(Error::Git(
            "partial clones are not supported: lazy fetch writes objects".into(),
        )),
        _ => Err(Error::Git(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        )),
    }
}

impl GitCli {
    /// Open the repository containing `path` (a work tree or a Git directory).
    pub fn open(path: &Path) -> Result<Self, Error> {
        let mut locate = git(None);
        locate
            .arg("-C")
            .arg(path)
            .args(["rev-parse", "--absolute-git-dir"]);
        let git_dir = PathBuf::from(run(locate)?);
        let mut query = git(Some(&git_dir));
        query.args(["rev-parse", "--show-object-format"]);
        let format = match run(query)?.as_str() {
            "sha1" => ObjectFormat::Sha1,
            "sha256" => ObjectFormat::Sha256,
            other => return Err(Error::Git(format!("unknown object format {other}"))),
        };
        reject_partial_clone(&git_dir)?;
        let mut batch = git(Some(&git_dir));
        let mut child = batch
            .args(["cat-file", "--batch-command"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdin = child.stdin.take().ok_or_else(|| protocol("no stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| protocol("no stdout"))?;
        Ok(Self {
            git_dir,
            format,
            child,
            stdin: Some(stdin),
            stdout: BufReader::new(stdout),
        })
    }

    /// Resolve a revision expression to a commit ID. Reads refs; never moves them.
    pub fn resolve_commit(&self, revision: &str) -> Result<GitObjectId, Error> {
        let mut command = git(Some(&self.git_dir));
        command.args(["rev-parse", "--verify", "--end-of-options"]);
        command.arg(format!("{revision}^{{commit}}"));
        let text = run(command)?;
        Ok(GitObjectId::from_hex(self.format as u8, &text)?)
    }

    /// Send one command and parse its header; `None` when the object is missing.
    fn request(
        &mut self,
        verb: &str,
        id: &GitObjectId,
    ) -> Result<Option<(ObjectKind, usize)>, Error> {
        self.format.check(id)?;
        let stdin = self.stdin.as_mut().ok_or_else(|| protocol("closed"))?;
        writeln!(stdin, "{verb} {}", hex(id))?;
        stdin.flush()?;
        let mut line = Vec::new();
        self.stdout.read_until(b'\n', &mut line)?;
        let line = line
            .strip_suffix(b"\n")
            .ok_or_else(|| protocol("truncated header"))?;
        let fields: Vec<&[u8]> = line.split(|b| *b == b' ').collect();
        match fields.as_slice() {
            [oid, b"missing"] if *oid == hex(id).as_bytes() => Ok(None),
            [oid, kind, size] if *oid == hex(id).as_bytes() => {
                let kind = ObjectKind::parse(kind).ok_or_else(|| protocol("unknown kind"))?;
                let size = std::str::from_utf8(size)
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(|| protocol("bad size"))?;
                Ok(Some((kind, size)))
            }
            _ => Err(protocol("unexpected header")),
        }
    }
}

impl ObjectReader for GitCli {
    fn format(&self) -> ObjectFormat {
        self.format
    }

    fn read(&mut self, id: &GitObjectId) -> Result<Option<(ObjectKind, Vec<u8>)>, Error> {
        let Some((kind, size)) = self.request("contents", id)? else {
            return Ok(None);
        };
        let mut bytes = vec![0; size];
        self.stdout.read_exact(&mut bytes)?;
        let mut newline = [0; 1];
        self.stdout.read_exact(&mut newline)?;
        if newline != *b"\n" {
            return Err(protocol("missing terminator"));
        }
        Ok(Some((kind, bytes)))
    }

    fn kind(&mut self, id: &GitObjectId) -> Result<Option<ObjectKind>, Error> {
        Ok(self.request("info", id)?.map(|(kind, _)| kind))
    }
}

impl Drop for GitCli {
    fn drop(&mut self) {
        // Closing stdin ends the batch process. Drop cannot report errors, and a
        // failed wait leaves nothing to clean up, so the result is ignored.
        self.stdin.take();
        let _ = self.child.wait();
    }
}
