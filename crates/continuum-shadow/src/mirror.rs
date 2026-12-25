//! A private bare copy of the observed repository.
//!
//! The only command that names the remote is `git fetch`. The remote is not
//! configured in the copy, so nothing can be pushed by accident. Refs, commits
//! and worktrees written here exist only in the copy.

use crate::{Error, Step};
use continuum_git::clear_ambient_env;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// Commits made here carry a fixed identity and date, so equal inputs give
/// equal commits and no person's name is attached to a derived one.
const IDENTITY: [(&str, &str); 6] = [
    ("GIT_AUTHOR_NAME", "converge-shadow"),
    ("GIT_AUTHOR_EMAIL", "shadow@invalid"),
    ("GIT_AUTHOR_DATE", "@0 +0000"),
    ("GIT_COMMITTER_NAME", "converge-shadow"),
    ("GIT_COMMITTER_EMAIL", "shadow@invalid"),
    ("GIT_COMMITTER_DATE", "@0 +0000"),
];

pub struct Mirror {
    dir: PathBuf,
    remote: String,
    branch: String,
}

impl Mirror {
    /// Open the copy at `dir`, creating an empty one if there is none.
    pub fn open(dir: &Path, remote: &str, branch: &str) -> Result<Self, Error> {
        let mirror = Self {
            dir: dir.to_path_buf(),
            remote: remote.to_owned(),
            branch: branch.to_owned(),
        };
        if !dir.join("HEAD").is_file() {
            std::fs::create_dir_all(dir).step("create the mirror")?;
            mirror.git(&["init", "--quiet", "--bare", "."])?;
        }
        Ok(mirror)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Fetch the branch and return its tip as it is on the remote now.
    pub fn tip(&self) -> Result<String, Error> {
        let observed = self.observed();
        let spec = format!("+refs/heads/{}:{observed}", self.branch);
        self.git(&["fetch", "--quiet", "--no-tags", &self.remote, &spec])?;
        self.git(&["rev-parse", &observed])
    }

    /// The copy's ref holding the branch tip last fetched.
    pub fn observed(&self) -> String {
        format!("refs/observed/{}", self.branch)
    }

    /// Fetch pull request `pr`; its head on the remote must still be `head`,
    /// or `head` must be an ancestor of it.
    pub fn fetch_pull(&self, pr: u64, head: &str) -> Result<(), Error> {
        let spec = format!("+refs/pull/{pr}/head:refs/observed/pull/{pr}");
        self.git(&["fetch", "--quiet", "--no-tags", &self.remote, &spec])?;
        self.git(&["cat-file", "-e", &format!("{head}^{{commit}}")])?;
        Ok(())
    }

    /// The whole pull request as one commit on its merge base with `base`.
    pub fn squash(&self, base: &str, head: &str) -> Result<String, Error> {
        let fork = self.git(&["merge-base", base, head])?;
        self.commit(&format!("{head}^{{tree}}"), &fork)
    }

    /// The pull request as Git's own three-way merge puts it on `base`, or
    /// `None` when Git reports a conflict too.
    pub fn rebased(&self, base: &str, head: &str) -> Result<Option<String>, Error> {
        let out = self.run(&["merge-tree", "--write-tree", "--no-messages", base, head])?;
        match out.status.code() {
            Some(0) => self.commit(&stdout(&out)?, base).map(Some),
            Some(1) => Ok(None),
            _ => Err(stderr(&out)).step("git merge-tree"),
        }
    }

    /// A commit of `tree` on `parent`.
    pub fn commit(&self, tree: &str, parent: &str) -> Result<String, Error> {
        let tree = self.git(&["rev-parse", "--verify", tree])?;
        self.git(&["commit-tree", &tree, "-p", parent, "-m", "shadow"])
    }

    /// Whether `commit` has nothing in `folder` but regular Markdown files
    /// directly in it. A commit without the folder passes.
    pub fn only_notes(&self, commit: &str, folder: &str) -> Result<bool, Error> {
        let listed = self.git(&[
            "--literal-pathspecs",
            "ls-tree",
            "-r",
            "-t",
            "-z",
            commit,
            "--",
            folder,
        ])?;
        let prefix = format!("{folder}/");
        Ok(listed.split_terminator('\0').all(|entry| {
            let Some((meta, path)) = entry.split_once('\t') else {
                return false;
            };
            match meta.split(' ').next() {
                // The folder itself, or one it is in.
                Some("040000") => prefix.starts_with(&format!("{path}/")),
                Some("100644" | "100755") => path
                    .strip_prefix(&prefix)
                    .is_some_and(|name| name.ends_with(".md") && !name.contains('/')),
                _ => false,
            }
        }))
    }

    /// Point the copy's own ref `name` at `commit`.
    pub fn pin(&self, name: &str, commit: &str) -> Result<(), Error> {
        self.git(&["update-ref", name, commit]).map(drop)
    }

    /// Run `f` in a clean detached checkout of `commit`, then remove it.
    pub fn checkout<T>(
        &self,
        commit: &str,
        f: impl FnOnce(&Path) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let path = self.dir.join(format!("shadow-checkout-{commit}"));
        let text = path
            .to_str()
            .ok_or("the mirror's path is not UTF-8")
            .step("check out a commit")?;
        // One left by a run that was killed.
        if path.exists() {
            self.git(&["worktree", "remove", "--force", text])?;
        }
        self.git(&["worktree", "add", "--quiet", "--detach", text, commit])?;
        let out = f(&path);
        self.git(&["worktree", "remove", "--force", text])?;
        out
    }

    fn run(&self, args: &[&str]) -> Result<Output, Error> {
        let mut command = Command::new("git");
        clear_ambient_env(&mut command);
        command
            .arg("-C")
            .arg(&self.dir)
            .args(args)
            .envs(IDENTITY)
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .output()
            .step("run git")
    }

    pub(crate) fn git(&self, args: &[&str]) -> Result<String, Error> {
        let out = self.run(args)?;
        if !out.status.success() {
            return Err(format!("git {}: {}", args[0], stderr(&out))).step("run git");
        }
        stdout(&out)
    }
}

fn stdout(out: &Output) -> Result<String, Error> {
    let text = String::from_utf8(out.stdout.clone()).step("read git output")?;
    Ok(text.trim().to_owned())
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).trim().to_owned()
}
