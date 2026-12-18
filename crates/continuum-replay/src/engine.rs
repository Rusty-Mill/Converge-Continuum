//! Publishes historical changes once and replays closures of them, exactly,
//! against pinned mainline revisions. Reads Git; writes only the scratch
//! change store. Never creates a worktree and never touches a ref.

use crate::repo::Repo;
use continuum_application::{Attempt, Conflict, Outcome, Report, Strategy};
use continuum_closure::{ClosureError, Target, resolve};
use continuum_git::{GitCli, ObjectReader, diff_trees, hex, read_commit};
use continuum_kernel::{
    Annotations, ChangeId, Dependency, DependencyKind, GitBase, GitObjectId, Provenance,
    PublishedChange, WorkingChange,
};
use continuum_ports::Principal;
use continuum_store::{ChangeStore, LocalChangeStore, Publication, StoreError};
use continuum_worktree::{Error as ApplyError, Structural, plan_candidate};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Instant;

/// Name of the application strategy recorded on every attempt.
pub const STRATEGY: &str = "exact-path";

/// A change published for replay, with the paths it touches.
#[derive(Clone, Debug)]
pub struct Published {
    pub change: PublishedChange,
    pub paths: BTreeSet<String>,
}

/// The result of one trial.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Every member applied; the candidate tree.
    Applied { tree: String },
    /// A member's `before` state or path kind differs from the tree it meets.
    Conflicted {
        change: ChangeId,
        path: String,
        kind: &'static str,
    },
    /// The closure refused: `change` requires `missing`, which is not available.
    MissingDependency { change: ChangeId, missing: ChangeId },
    /// Anything else, with the reason.
    Failed(String),
}

/// Identities and outcome of one trial, plus its stage timings.
#[derive(Clone, Debug)]
pub struct Trial {
    pub result: Verdict,
    pub closure: Option<String>,
    pub application: Option<String>,
    pub members: Vec<ChangeId>,
    /// Stage wall times in microseconds: closure resolution and exact application.
    pub resolve_us: u64,
    pub apply_us: u64,
}

/// A store view that hides some changes, as if they were never published to it.
pub struct Without<'a, S: ChangeStore> {
    pub store: &'a S,
    pub hidden: &'a [ChangeId],
}

impl<S: ChangeStore> ChangeStore for Without<'_, S> {
    fn publish(&self, change: &PublishedChange) -> Result<Publication, StoreError> {
        self.store.publish(change)
    }

    fn get(&self, id: &ChangeId) -> Result<Option<PublishedChange>, StoreError> {
        if self.hidden.contains(id) {
            return Ok(None);
        }
        self.store.get(id)
    }
}

/// Replay engine over one repository and one scratch store.
pub struct Engine {
    repo: Repo,
    reader: GitCli,
    store: LocalChangeStore,
    repository: String,
    format: u8,
    strategy: Strategy,
    actor: Principal,
}

impl Engine {
    /// Opens the clone read-only and a fresh change store under `scratch`.
    pub fn open(repo: Repo, scratch: &Path, repository: &str) -> Result<Self, String> {
        let reader = GitCli::open(repo.dir()).map_err(|e| e.to_string())?;
        let format = reader.format() as u8;
        std::fs::create_dir_all(scratch).map_err(|e| format!("{}: {e}", scratch.display()))?;
        let store = LocalChangeStore::open(scratch.join("store")).map_err(|e| e.to_string())?;
        let tool = repo.git_version()?;
        let strategy = Strategy::new(STRATEGY, tool).map_err(|e| e.to_string())?;
        let actor = Principal::new("agent:replay").map_err(|e| e.to_string())?;
        Ok(Engine {
            repo,
            reader,
            store,
            repository: repository.to_owned(),
            format,
            strategy,
            actor,
        })
    }

    pub fn repo(&self) -> &Repo {
        &self.repo
    }

    pub fn store(&self) -> &LocalChangeStore {
        &self.store
    }

    pub fn id(&self, hex_id: &str) -> Result<GitObjectId, String> {
        GitObjectId::from_hex(self.format, hex_id).map_err(|e| format!("{hex_id}: {e}"))
    }

    /// Publishes `base..head` once, with required dependencies on `deps`.
    /// Identical inputs give the identical change: publication is idempotent.
    pub fn publish(
        &mut self,
        pr: u64,
        base: &str,
        head: &str,
        deps: &[ChangeId],
    ) -> Result<Published, String> {
        let (base_id, head_id) = (self.id(base)?, self.id(head)?);
        let base_tree = self.tree(&base_id)?;
        let head_tree = self.tree(&head_id)?;
        let modifications =
            diff_trees(&mut self.reader, &base_tree, &head_tree).map_err(|e| e.to_string())?;
        let paths = modifications
            .iter()
            .map(|m| String::from_utf8_lossy(m.path.as_bytes()).into_owned())
            .collect();
        let working = WorkingChange {
            base: GitBase {
                repository: self.repository.clone(),
                revision: base_id,
                tree: base_tree,
            },
            modifications,
            parents: Vec::new(),
            dependencies: deps
                .iter()
                .map(|d| Dependency {
                    change: d.clone(),
                    kind: DependencyKind::Required,
                })
                .collect(),
            provenance: Provenance {
                actor: "replay".into(),
                work_items: vec![format!("pr:{pr}")],
            },
            annotations: Annotations::default(),
        };
        let change = working.publish().map_err(|e| format!("PR #{pr}: {e}"))?;
        self.store
            .publish(&change)
            .map_err(|e| format!("PR #{pr}: {e}"))?;
        Ok(Published { change, paths })
    }

    /// Paths the mainline changed between two revisions.
    pub fn moved_paths(&mut self, from: &str, to: &str) -> Result<BTreeSet<String>, String> {
        let (from, to) = (self.id(from)?, self.id(to)?);
        let (from, to) = (self.tree(&from)?, self.tree(&to)?);
        let mods = diff_trees(&mut self.reader, &from, &to).map_err(|e| e.to_string())?;
        Ok(mods
            .iter()
            .map(|m| String::from_utf8_lossy(m.path.as_bytes()).into_owned())
            .collect())
    }

    /// The tree of commit `hex_id`.
    pub fn tree_of(&mut self, hex_id: &str) -> Result<String, String> {
        let id = self.id(hex_id)?;
        Ok(hex(&self.tree(&id)?))
    }

    fn tree(&mut self, commit: &GitObjectId) -> Result<GitObjectId, String> {
        Ok(read_commit(&mut self.reader, commit)
            .map_err(|e| e.to_string())?
            .tree)
    }

    /// Resolves `roots` in `store` against `revision`, applies the closure
    /// exactly and records the application attempt.
    pub fn trial(
        &self,
        store: &dyn ChangeStore,
        roots: &[ChangeId],
        revision: &str,
    ) -> Result<Trial, String> {
        let target = Target {
            repository: self.repository.clone(),
            revision: self.id(revision)?,
        };
        let started = Instant::now();
        let resolved = resolve(store, &target, roots);
        let resolve_us = micros(started);
        let closure = match resolved {
            Ok(closure) => closure,
            Err(ClosureError::MissingRequired { change, missing }) => {
                return Ok(refused(
                    Verdict::MissingDependency { change, missing },
                    resolve_us,
                ));
            }
            Err(e) => return Ok(refused(Verdict::Failed(e.to_string()), resolve_us)),
        };
        let members = closure.members().iter().map(|c| c.id().clone()).collect();
        let attempt = Attempt::begin(&closure, self.strategy.clone(), self.actor.clone());
        let started = Instant::now();
        let planned = plan_candidate(self.repo.dir(), &closure);
        let apply_us = micros(started);
        let (report, result) = match planned {
            Ok(candidate) => {
                let tree = hex(&candidate.tree);
                (
                    Report::Applied {
                        tree: candidate.tree,
                        evidence: Vec::new(),
                    },
                    Verdict::Applied { tree },
                )
            }
            Err(ApplyError::Conflict { change, path, kind }) => {
                let text = String::from_utf8_lossy(path.as_bytes()).into_owned();
                let kind = match kind {
                    Structural::BaseMismatch => "base_mismatch",
                    Structural::PathConflict => "path_conflict",
                };
                let conflict = Conflict {
                    change: change.clone(),
                    path,
                };
                (
                    Report::Conflicted(vec![conflict]),
                    Verdict::Conflicted {
                        change,
                        path: text,
                        kind,
                    },
                )
            }
            Err(e) => (
                Report::Failed(e.to_string()),
                Verdict::Failed(e.to_string()),
            ),
        };
        // The replay pins the revision itself, so the observed base is the expected one.
        let application = attempt
            .finish(&target.revision, report)
            .map_err(|e| e.to_string())?;
        if matches!(application.outcome(), Outcome::StaleBase { .. }) {
            return Err("unexpected stale base for a pinned revision".into());
        }
        Ok(Trial {
            result,
            closure: Some(closure.id().to_string()),
            application: Some(application.id().to_string()),
            members,
            resolve_us,
            apply_us,
        })
    }
}

fn refused(result: Verdict, resolve_us: u64) -> Trial {
    Trial {
        result,
        closure: None,
        application: None,
        members: Vec::new(),
        resolve_us,
        apply_us: 0,
    }
}

fn micros(since: Instant) -> u64 {
    u64::try_from(since.elapsed().as_micros()).unwrap_or(u64::MAX)
}

/// Maps change ids to the PR they were published from.
pub type Owners = BTreeMap<ChangeId, u64>;
