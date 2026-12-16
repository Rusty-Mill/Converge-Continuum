//! Materialize a group's complete candidate through the isolated worktree adapter.

use crate::{Group, GroupError, Provenance};
use continuum_closure::{Closure, ClosureError, Target};
use continuum_git::GitCli;
use continuum_kernel::GitObjectId;
use continuum_ports::{AuthContext, ChangePort, Permission, PortError, TransactionId, Version};
use continuum_store::ChangeStore;
use continuum_transaction::Transactions;
use continuum_worktree::{Candidate, CandidateWorktree};
use std::fmt;
use std::path::Path;

/// Why a group could not be resolved or materialized.
#[derive(Debug)]
pub enum Error {
    /// The group does not fit its closure (see [`GroupError`]).
    Group(GroupError),
    /// A pinned version is no longer the transaction's latest.
    StaleTransaction {
        transaction: TransactionId,
        pinned: Version,
        latest: Version,
    },
    /// The recorded versions no longer assemble into this group.
    PinMismatch,
    /// The authoritative branch no longer names the group's base.
    StaleBase {
        actual: GitObjectId,
    },
    /// Authorization or a transaction read failed.
    Port(PortError),
    Closure(ClosureError),
    Git(continuum_git::Error),
    Worktree(continuum_worktree::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Group(e) => write!(f, "group: {e}"),
            Self::StaleTransaction {
                transaction,
                pinned,
                latest,
            } => write!(
                f,
                "transaction {transaction} pinned at version {} but latest is {}",
                pinned.get(),
                latest.get()
            ),
            Self::PinMismatch => write!(f, "recorded transaction versions do not match the group"),
            Self::StaleBase { actual } => write!(f, "base moved to {actual:?}"),
            Self::Port(e) => write!(f, "port: {e}"),
            Self::Closure(e) => write!(f, "closure: {e}"),
            Self::Git(e) => write!(f, "git: {e}"),
            Self::Worktree(e) => write!(f, "worktree: {e}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Group(e) => Some(e),
            Self::Port(e) => Some(e),
            Self::Closure(e) => Some(e),
            Self::Git(e) => Some(e),
            Self::Worktree(e) => Some(e),
            _ => None,
        }
    }
}

impl From<GroupError> for Error {
    fn from(e: GroupError) -> Self {
        Self::Group(e)
    }
}
impl From<PortError> for Error {
    fn from(e: PortError) -> Self {
        Self::Port(e)
    }
}
impl From<ClosureError> for Error {
    fn from(e: ClosureError) -> Self {
        Self::Closure(e)
    }
}
impl From<continuum_git::Error> for Error {
    fn from(e: continuum_git::Error) -> Self {
        Self::Git(e)
    }
}
impl From<continuum_worktree::Error> for Error {
    fn from(e: continuum_worktree::Error) -> Self {
        Self::Worktree(e)
    }
}

/// Check that `group` is still current and resolve its closure. Reads only.
///
/// Needs `AssessIntegration` on the group's repository, and `ReadChanges` for
/// the transaction reads. In order: every pin must still be its transaction's
/// latest version (`StaleTransaction`) and the recorded versions must assemble
/// into a group equal to this one in every field (`PinMismatch`); the authoritative branch in `repo`
/// must still name the base (`StaleBase`); the closure of the carried changes
/// is resolved at the base and checked with [`Group::check_closure`].
pub fn resolve<C: ChangePort, S: ChangeStore + ?Sized>(
    auth: &AuthContext,
    transactions: &Transactions<C>,
    store: &S,
    repo: &Path,
    group: &Group,
) -> Result<Closure, Error> {
    auth.require(Permission::AssessIntegration, group.repository())?;
    let mut latest = Vec::with_capacity(group.pins().len());
    for pin in group.pins() {
        let record = transactions.latest(auth, group.repository(), &pin.transaction)?;
        if record.version != pin.version {
            return Err(Error::StaleTransaction {
                transaction: pin.transaction.clone(),
                pinned: pin.version,
                latest: record.version,
            });
        }
        latest.push(record);
    }
    if Group::assemble(group.combination(), &latest)? != *group {
        return Err(Error::PinMismatch);
    }
    let actual = GitCli::open(repo)?.resolve_commit(group.branch().as_str())?;
    if &actual != group.base() {
        return Err(Error::StaleBase { actual });
    }
    let target = Target {
        repository: group.repository().as_str().to_owned(),
        revision: group.base().clone(),
    };
    let roots: Vec<_> = group.changes().cloned().collect();
    let closure = continuum_closure::resolve(store, &target, &roots)?;
    group.check_closure(&closure)?;
    Ok(closure)
}

/// Resolve `group` and prepare its complete candidate in a new worktree under `scratch`.
///
/// The candidate is built by `continuum_worktree::prepare` from the closure,
/// so source changes are only read, and no ref is written. Nothing is
/// materialized unless every member is current and the whole closure applies.
pub fn materialize<C: ChangePort, S: ChangeStore + ?Sized>(
    auth: &AuthContext,
    transactions: &Transactions<C>,
    store: &S,
    repo: &Path,
    scratch: &Path,
    group: &Group,
) -> Result<GroupCandidate, Error> {
    let closure = resolve(auth, transactions, store, repo, group)?;
    let worktree = continuum_worktree::prepare(repo, scratch, &closure)?;
    let applied = worktree
        .candidate()
        .applied
        .iter()
        .map(|change| {
            group
                .carrier(change)
                .map(|pin| (change.clone(), pin.clone()))
                .ok_or_else(|| Error::Group(GroupError::Uncarried(change.clone())))
        })
        .collect::<Result<_, _>>()?;
    Ok(GroupCandidate {
        provenance: Provenance {
            group: group.id(),
            closure: closure.id().clone(),
            applied,
        },
        worktree,
    })
}

/// A group's complete candidate, checked out in its own disposable worktree.
#[derive(Debug)]
pub struct GroupCandidate {
    provenance: Provenance,
    worktree: CandidateWorktree,
}

impl GroupCandidate {
    /// Group, closure and the pin of each applied change.
    pub fn provenance(&self) -> &Provenance {
        &self.provenance
    }
    /// The worktree adapter's record: base, applied order, candidate tree.
    pub fn candidate(&self) -> &Candidate {
        self.worktree.candidate()
    }
    /// Directory holding the candidate's files.
    pub fn path(&self) -> &Path {
        self.worktree.path()
    }
    /// Unregister the worktree and delete its directory.
    pub fn remove(self) -> Result<(), Error> {
        Ok(self.worktree.remove()?)
    }
}
