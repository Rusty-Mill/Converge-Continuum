//! Shared fixture: real Git repositories built with plumbing, so modes,
//! symlinks and path bytes do not depend on the host filesystem.
#![allow(dead_code)]

use continuum_closure::Target;
use continuum_git::{GitCli, import_commit};
use continuum_kernel::{ChangeId, Dependency, DependencyKind, GitObjectId, PublishedChange};
use continuum_store::{ChangeStore, Publication, StoreError};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

pub const KEY: &str = "repo:worktree-fixture";
static NEXT: AtomicUsize = AtomicUsize::new(0);

/// One fixture path: mode, path and bytes; `None` bytes deletes it.
pub type File<'a> = (&'static str, &'a str, Option<&'a [u8]>);

pub fn put<'a>(mode: &'static str, path: &'a str, bytes: &'a [u8]) -> File<'a> {
    (mode, path, Some(bytes))
}

pub fn del(path: &str) -> File<'_> {
    ("100644", path, None)
}

/// A non-bare repository whose `main` is built with plumbing through a private
/// index, plus a scratch directory for candidates. Both are removed on drop.
pub struct Repo {
    pub root: PathBuf,
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Repo {
    pub fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "cc-worktree-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("repo")).expect("repo dir");
        std::fs::create_dir_all(root.join("scratch")).expect("scratch dir");
        let repo = Self { root };
        repo.git(
            &["init", "--quiet", "--object-format=sha1", "-b", "main", "."],
            b"",
        );
        repo
    }

    pub fn dir(&self) -> PathBuf {
        self.root.join("repo")
    }

    pub fn scratch(&self) -> PathBuf {
        self.root.join("scratch")
    }

    /// Git in the main repository, building commits through a private index.
    pub fn git(&self, args: &[&str], input: &[u8]) -> String {
        let index = self.root.join("fixture.index");
        run(&self.dir(), args, input, Some(&index)).unwrap_or_else(|e| panic!("git {args:?}: {e}"))
    }

    pub fn blob(&self, bytes: &[u8]) -> String {
        self.git(&["hash-object", "-w", "--no-filters", "--stdin"], bytes)
    }

    /// Commit `files` (mode, path, bytes; `None` bytes deletes) on `parent`.
    pub fn commit(&self, parent: Option<&str>, files: &[File]) -> String {
        match parent {
            Some(parent) => self.git(&["read-tree", parent], b""),
            None => self.git(&["read-tree", "--empty"], b""),
        };
        let mut info = Vec::new();
        for (_, path, _) in files.iter().filter(|f| f.2.is_none()) {
            info.extend_from_slice(b"0 0000000000000000000000000000000000000000\t");
            info.extend_from_slice(path.as_bytes());
            info.push(0);
        }
        for (mode, path, bytes) in files {
            if let Some(bytes) = bytes {
                let blob = self.blob(bytes);
                info.extend_from_slice(format!("{mode} {blob}\t{path}").as_bytes());
                info.push(0);
            }
        }
        self.git(&["update-index", "-z", "--index-info"], &info);
        let tree = self.git(&["write-tree"], b"");
        let mut args = vec!["commit-tree", tree.as_str(), "-m", "fixture"];
        if let Some(parent) = parent {
            args.extend(["-p", parent]);
        }
        self.git(&args, b"")
    }

    pub fn set_main(&self, commit: &str) {
        self.git(&["update-ref", "refs/heads/main", commit], b"");
    }

    pub fn tree(&self, commit: &str) -> String {
        self.git(&["rev-parse", &format!("{commit}^{{tree}}")], b"")
    }

    /// Refs, `HEAD`, the main index and work tree status: everything a
    /// candidate must leave alone.
    pub fn authority(&self) -> (String, String, String) {
        let status = run(
            &self.dir(),
            &["status", "--porcelain=v1", "--untracked-files=all"],
            b"",
            None,
        )
        .expect("status");
        (
            self.git(&["for-each-ref", "--format=%(refname) %(objectname)"], b""),
            self.git(&["symbolic-ref", "HEAD"], b""),
            status,
        )
    }

    pub fn worktrees(&self) -> usize {
        self.git(&["worktree", "list", "--porcelain"], b"")
            .lines()
            .filter(|line| line.starts_with("worktree "))
            .count()
    }

    pub fn oid(&self, hex: &str) -> GitObjectId {
        GitObjectId::from_hex(1, hex).expect("oid")
    }

    /// Import `commit` (against its first parent) as a published change.
    pub fn change(&self, commit: &str, deps: &[&PublishedChange]) -> PublishedChange {
        let mut reader = GitCli::open(&self.dir()).expect("open");
        let mut imported = import_commit(&mut reader, KEY, &self.oid(commit), &[]).expect("import");
        imported.change.dependencies = deps
            .iter()
            .map(|d| Dependency {
                change: d.id().clone(),
                kind: DependencyKind::Required,
            })
            .collect();
        imported.change.publish().expect("publish")
    }

    pub fn target(&self, revision: &str) -> Target {
        Target {
            repository: KEY.to_owned(),
            revision: self.oid(revision),
        }
    }
}

#[derive(Default)]
pub struct Memory(pub Mutex<BTreeMap<ChangeId, PublishedChange>>);

impl Memory {
    pub fn with(changes: &[&PublishedChange]) -> Self {
        let memory = Self::default();
        for change in changes {
            memory
                .0
                .lock()
                .expect("lock")
                .insert(change.id().clone(), (*change).clone());
        }
        memory
    }
}

impl ChangeStore for Memory {
    fn publish(&self, change: &PublishedChange) -> Result<Publication, StoreError> {
        self.0
            .lock()
            .expect("lock")
            .insert(change.id().clone(), change.clone());
        Ok(Publication::Created)
    }
    fn get(&self, id: &ChangeId) -> Result<Option<PublishedChange>, StoreError> {
        Ok(self.0.lock().expect("lock").get(id).cloned())
    }
}

/// `git` in `dir` with a cleared environment and fixed identity; `index` builds
/// commits without touching the repository's own index.
pub fn run(
    dir: &Path,
    args: &[&str],
    input: &[u8],
    index: Option<&Path>,
) -> Result<String, String> {
    let mut command = Command::new("git");
    continuum_git::clear_ambient_env(&mut command);
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    let mut child = command
        .current_dir(dir)
        .args(["-c", "core.autocrlf=false"])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", dir.join(".no-global-config"))
        .env("GIT_AUTHOR_NAME", "Ada Agent")
        .env("GIT_AUTHOR_EMAIL", "ada@example.invalid")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_NAME", "Ada Agent")
        .env("GIT_COMMITTER_EMAIL", "ada@example.invalid")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn git");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(input)
        .expect("stdin");
    let output = child.wait_with_output().expect("git output");
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned());
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_owned())
}

pub fn read(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}
