//! Guarded Git worktree adapter: prepare a candidate for a dependency closure.
//!
//! The candidate tree is planned in memory from the closure's pinned target
//! revision, then materialized in a fresh, detached, disposable `git worktree`
//! and checked against Git's own `write-tree`. Nothing here moves a branch or
//! any other ref, and nothing promotes: [`check_expected_base`] only reports
//! whether the authoritative ref still names the candidate's base. See
//! `docs/worktree-v1.md`.
#![forbid(unsafe_code)]

mod git;
mod plan;
mod registry;

use continuum_closure::{Closure, ClosureId};
use continuum_git::{GitCli, ObjectReader, hex};
use continuum_kernel::{ChangeId, GitObjectId, GitPath};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Immutable record of one prepared candidate: exact inputs and result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    /// Opaque repository key from the closure target.
    pub repository: String,
    /// The pinned target revision: the expected base for any later promotion.
    pub base_revision: GitObjectId,
    pub base_tree: GitObjectId,
    pub closure: ClosureId,
    /// Members in the order they were applied (the closure's order).
    pub applied: Vec<ChangeId>,
    /// The candidate tree, identical in memory and in Git.
    pub tree: GitObjectId,
    /// `git --version` of the tool that materialized the worktree.
    pub git_version: String,
}

/// A prepared candidate checked out in its own disposable worktree.
///
/// The worktree is detached at the base revision, so it holds no branch. It is
/// removed by [`CandidateWorktree::remove`], or on drop as a fallback.
#[derive(Debug)]
pub struct CandidateWorktree {
    registry: registry::Registry,
    path: PathBuf,
    candidate: Candidate,
    removed: bool,
}

/// Why a structural application failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Structural {
    /// A `before` state differs from the tree the change is applied to.
    BaseMismatch,
    /// A path would be both a file and a directory.
    PathConflict,
}

#[derive(Debug)]
pub enum Error {
    /// The repository's object format differs from the closure target's.
    FormatMismatch,
    /// A member does not apply to the tree its predecessors produced.
    Conflict {
        change: ChangeId,
        path: GitPath,
        kind: Structural,
    },
    /// A member names an object the repository does not hold.
    MissingObject {
        change: ChangeId,
        object: GitObjectId,
    },
    /// Any other failure applying a member (wrong object kind, corruption).
    Apply {
        change: ChangeId,
        source: continuum_git::Error,
    },
    /// Reading the repository failed.
    Read(continuum_git::Error),
    /// A `git` process failed.
    Command {
        args: String,
        stderr: String,
    },
    Io(std::io::Error),
    /// Git's own tree for the worktree index differs from the planned tree.
    TreeMismatch {
        planned: GitObjectId,
        written: GitObjectId,
    },
}

impl Error {
    fn apply(change: &ChangeId, source: continuum_git::Error) -> Self {
        let change = change.clone();
        match source {
            continuum_git::Error::BaseMismatch(path) => Self::Conflict {
                change,
                path,
                kind: Structural::BaseMismatch,
            },
            continuum_git::Error::PathConflict(path) => Self::Conflict {
                change,
                path,
                kind: Structural::PathConflict,
            },
            continuum_git::Error::MissingObject(object) => Self::MissingObject { change, object },
            source => Self::Apply { change, source },
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FormatMismatch => write!(f, "worktree: object format differs from target"),
            Self::Conflict { change, path, kind } => write!(
                f,
                "worktree: {change} does not apply at {} ({kind:?})",
                String::from_utf8_lossy(path.as_bytes())
            ),
            Self::MissingObject { change, object } => {
                write!(f, "worktree: {change} needs missing object {}", hex(object))
            }
            Self::Apply { change, source } => write!(f, "worktree: applying {change}: {source}"),
            Self::Read(source) => write!(f, "worktree: {source}"),
            Self::Command { args, stderr } => write!(f, "worktree: git {args}: {stderr}"),
            Self::Io(source) => write!(f, "worktree: io: {source}"),
            Self::TreeMismatch { planned, written } => write!(
                f,
                "worktree: git wrote tree {} but {} was planned",
                hex(written),
                hex(planned)
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Apply { source, .. } | Self::Read(source) => Some(source),
            Self::Io(source) => Some(source),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<continuum_git::Error> for Error {
    fn from(error: continuum_git::Error) -> Self {
        Self::Read(error)
    }
}

static NEXT: AtomicUsize = AtomicUsize::new(0);

/// Prepare `closure` as a candidate in a new worktree under `scratch`.
///
/// `repo` is the authoritative repository (work tree or Git directory);
/// `scratch` must exist and be writable. Planning reads only; the worktree is
/// created only once the whole closure applies, and is removed again if any
/// later step fails. Refs, the main work tree and its index are never touched.
/// Safe to call concurrently on one repository, as is removal: both wait for a
/// lock shared by every process using this crate on it.
pub fn prepare(repo: &Path, scratch: &Path, closure: &Closure) -> Result<CandidateWorktree, Error> {
    let scratch = &std::path::absolute(scratch)?;
    let (repo, candidate, plan) = planned(repo, closure)?;
    let path = scratch.join(format!(
        "candidate-{}-{}-{}",
        &hex(&candidate.tree)[..12],
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let worktree = add(&repo, &path, candidate)?;
    worktree.materialize(&plan)?;
    Ok(worktree)
}

/// The candidate `prepare` would produce for `closure`, without a worktree.
///
/// Reads only: planning runs in memory against the repository's objects, and
/// nothing is written to the repository, not even tree objects. Fails exactly
/// as `prepare` does before its worktree exists.
pub fn plan_candidate(repo: &Path, closure: &Closure) -> Result<Candidate, Error> {
    Ok(planned(repo, closure)?.1)
}

/// Pin the base and plan every member in memory: the read-only half of `prepare`.
fn planned(repo: &Path, closure: &Closure) -> Result<(PathBuf, Candidate, plan::Plan), Error> {
    // Git runs with `-C repo`, so a relative path would resolve against the
    // repository, not the caller: fix it before any command.
    let repo = std::path::absolute(repo)?;
    let target = closure.target();
    let mut reader = GitCli::open(&repo)?;
    if reader.format() as u8 != target.revision.format() {
        return Err(Error::FormatMismatch);
    }
    let base_revision = reader.resolve_commit(&hex(&target.revision))?;
    let base_tree = tree_of(&repo, &base_revision, reader.format() as u8)?;
    let plan = plan::plan(&mut reader, &base_tree, closure.members())?;
    drop(reader);

    let candidate = Candidate {
        repository: target.repository.clone(),
        base_revision,
        base_tree,
        closure: closure.id().clone(),
        applied: closure.members().iter().map(|m| m.id().clone()).collect(),
        tree: plan.tree.clone(),
        git_version: git::run(&repo, &["--version"], b"")?,
    };
    Ok((repo, candidate, plan))
}

fn tree_of(repo: &Path, revision: &GitObjectId, format: u8) -> Result<GitObjectId, Error> {
    let spec = format!("{}^{{tree}}", hex(revision));
    let text = git::run(
        repo,
        &["rev-parse", "--verify", "--end-of-options", &spec],
        b"",
    )?;
    GitObjectId::from_hex(format, &text).map_err(|e| Error::Read(e.into()))
}

/// Register a detached, unpopulated worktree at `path`. Git refuses a path that
/// exists and is not empty, so an earlier candidate is never reused.
fn add(repo: &Path, path: &Path, candidate: Candidate) -> Result<CandidateWorktree, Error> {
    let target = path.to_str().ok_or_else(|| Error::Command {
        args: "worktree add".to_owned(),
        stderr: "scratch path is not UTF-8".to_owned(),
    })?;
    let base = hex(&candidate.base_revision);
    let registry = registry::Registry::open(repo)?;
    registry.run(&["add", "--detach", "--no-checkout", target, &base])?;
    Ok(CandidateWorktree {
        registry,
        path: path.to_path_buf(),
        candidate,
        removed: false,
    })
}

impl CandidateWorktree {
    /// Directory holding the candidate's files.
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn candidate(&self) -> &Candidate {
        &self.candidate
    }

    /// Unregister the worktree and delete its directory.
    pub fn remove(mut self) -> Result<(), Error> {
        self.removed = true;
        self.unregister()
    }

    fn unregister(&self) -> Result<(), Error> {
        let path = self.path.to_string_lossy().into_owned();
        self.registry.run(&["remove", "--force", &path])
    }

    /// Index := base tree plus the planned entries; prove Git agrees on the
    /// tree; then write every file. Line-ending conversion is off so the files
    /// are the blobs' exact bytes.
    fn materialize(&self, plan: &plan::Plan) -> Result<(), Error> {
        let dir = &self.path;
        let base_tree = hex(&self.candidate.base_tree);
        git::run(dir, &["read-tree", &base_tree], b"")?;
        let info = git::index_info(&plan.entries, &git::zero_like(&plan.tree));
        git::run(dir, &["update-index", "-z", "--index-info"], &info)?;
        let written = git::run(dir, &["write-tree"], b"")?;
        let written = GitObjectId::from_hex(plan.tree.format(), &written)
            .map_err(|e| Error::Read(e.into()))?;
        if written != plan.tree {
            return Err(Error::TreeMismatch {
                planned: plan.tree.clone(),
                written,
            });
        }
        git::run(
            dir,
            &[
                "-c",
                "core.autocrlf=false",
                "checkout-index",
                "--all",
                "--force",
            ],
            b"",
        )?;
        Ok(())
    }
}

impl Drop for CandidateWorktree {
    fn drop(&mut self) {
        if self.removed {
            return;
        }
        // Drop cannot report a failure; `remove` is the checked path. A leftover
        // registration whose directory is gone is cleared by `git worktree prune`.
        let _ = self.unregister();
    }
}

/// Whether the authoritative ref still names a candidate's base.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BaseCheck {
    Current,
    /// The ref moved; the candidate must be prepared again on the new revision.
    Moved {
        actual: GitObjectId,
    },
}

/// Read `reference` (for example `refs/heads/main`) and compare it with the
/// candidate's base revision. Reads only: this is the precondition a promotion
/// must re-check atomically, not the promotion itself.
pub fn check_expected_base(
    repo: &Path,
    reference: &str,
    candidate: &Candidate,
) -> Result<BaseCheck, Error> {
    let actual = GitCli::open(repo)?.resolve_commit(reference)?;
    if actual == candidate.base_revision {
        return Ok(BaseCheck::Current);
    }
    Ok(BaseCheck::Moved { actual })
}
