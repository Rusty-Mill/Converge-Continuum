//! Read-only Git queries the replay needs beyond object reads: first-parent
//! history, merge bases, ancestry and file contents at a revision.
//!
//! Every command clears the ambient Git environment and only reads.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// A first-parent mainline commit and its committer time (Unix seconds).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Revision {
    pub commit: String,
    pub committed_at: i64,
}

/// Read-only access to a local clone.
#[derive(Clone, Debug)]
pub struct Repo {
    dir: PathBuf,
}

impl Repo {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Repo { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// First-parent history of `reference`, oldest first.
    pub fn first_parent(&self, reference: &str) -> Result<Vec<Revision>, String> {
        let out = self.git(&[
            "log",
            "--first-parent",
            "--reverse",
            "--format=%H %ct",
            reference,
        ])?;
        out.lines()
            .map(|line| {
                let (commit, at) = line.split_once(' ').ok_or("bad log line")?;
                let committed_at = at.parse().map_err(|_| format!("bad time in `{line}`"))?;
                Ok(Revision {
                    commit: commit.to_owned(),
                    committed_at,
                })
            })
            .collect()
    }

    /// The best common ancestor, or `None` when there is none in the local history.
    pub fn merge_base(&self, a: &str, b: &str) -> Result<Option<String>, String> {
        match self.status(&["merge-base", a, b])? {
            (true, out) => Ok(Some(out)),
            (false, _) => Ok(None),
        }
    }

    pub fn is_ancestor(&self, ancestor: &str, of: &str) -> Result<bool, String> {
        Ok(self
            .status(&["merge-base", "--is-ancestor", ancestor, of])?
            .0)
    }

    /// The `index`-th parent (1-based) of `commit`, if it has one.
    pub fn parent(&self, commit: &str, index: u32) -> Result<Option<String>, String> {
        let spec = format!("{commit}^{index}");
        match self.status(&["rev-parse", "--verify", "--quiet", &spec])? {
            (true, out) => Ok(Some(out)),
            (false, _) => Ok(None),
        }
    }

    /// The committer time of `commit`, in Unix seconds.
    pub fn commit_time(&self, commit: &str) -> Result<i64, String> {
        let out = self.git(&["log", "-1", "--format=%ct", commit])?;
        out.trim()
            .parse()
            .map_err(|_| format!("bad commit time for {commit}: `{out}`"))
    }

    /// The bytes of `path` at `revision`, or `None` when absent.
    pub fn file(&self, revision: &str, path: &str) -> Result<Option<String>, String> {
        let spec = format!("{revision}:{path}");
        match self.status(&["cat-file", "-p", &spec])? {
            (true, out) => Ok(Some(out)),
            (false, _) => Ok(None),
        }
    }

    /// `git --version`, for the environment fingerprint.
    pub fn git_version(&self) -> Result<String, String> {
        self.git(&["--version"])
    }

    fn git(&self, args: &[&str]) -> Result<String, String> {
        match self.status(args)? {
            (true, out) => Ok(out),
            (false, err) => Err(format!("git {}: {err}", args.join(" "))),
        }
    }

    /// Runs git; `(success, stdout or stderr)`, trimmed.
    fn status(&self, args: &[&str]) -> Result<(bool, String), String> {
        let mut command = Command::new("git");
        continuum_git::clear_ambient_env(&mut command);
        let out = command
            .arg("-C")
            .arg(&self.dir)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("could not run git: {e}"))?;
        let text = if out.status.success() {
            &out.stdout
        } else {
            &out.stderr
        };
        Ok((
            out.status.success(),
            String::from_utf8_lossy(text).trim().to_owned(),
        ))
    }
}
