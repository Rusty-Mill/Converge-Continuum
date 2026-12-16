//! The planner: gather exact versions, block what cannot integrate, group what
//! must integrate together, and pin each proposal's candidate.

use continuum_closure::{ClosureError, ClosureId, Target};
use continuum_git::GitCli;
use continuum_graph::{Graph, NodeId, TraversalLimits};
use continuum_group::{Combination, Group, GroupError, GroupId};
use continuum_impact::{CandidateOrder, QueryError, Reason, Unknown};
use continuum_kernel::{ChangeId, GitObjectId, GitPath, PublishedChange};
use continuum_ports::{
    AuthContext, ChangePort, Permission, PortError, RepositoryId, TransactionId, Version,
};
use continuum_store::ChangeStore;
use continuum_transaction::{Branch, TransactionVersion, Transactions};
use continuum_worktree::Candidate;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;

/// How far graph evidence is followed between proposals. Related-change
/// reasons are at most four edges long.
const RELATED: TraversalLimits = TraversalLimits {
    max_depth: 4,
    max_nodes: 256,
};

/// A reviewable integration plan for one branch at its current revision.
///
/// A recommendation only: nothing in it authorizes integration. Every proposal
/// shares the base, so once one is promoted the others must be planned again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub repository: RepositoryId,
    pub branch: Branch,
    /// The branch's revision when planning started: every proposal's base.
    pub base: GitObjectId,
    /// Proposals in recommended order: by their lowest transaction ID.
    pub proposals: Vec<Proposal>,
    /// Transactions that cannot integrate now, by transaction ID.
    pub blocked: Vec<Blocked>,
    /// Pairs of proposals that interact: integrating one makes the other need
    /// re-evaluation, beyond the base move every promotion causes.
    pub contention: Vec<Contention>,
    /// What the plan could not assess, sorted.
    pub unknowns: Vec<Unknown>,
    /// A graph limit hid further related changes.
    pub truncated: bool,
}

/// One integration group, ready for combined validation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proposal {
    /// Exact transaction versions; its checks are the combined validation required.
    pub group: Group,
    pub closure: ClosureId,
    /// The candidate order, each position explained by its dependencies.
    pub order: CandidateOrder,
    /// The candidate the group produces, planned without a worktree.
    pub candidate: Candidate,
}

/// A transaction version left out of every proposal, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blocked {
    pub transaction: TransactionId,
    pub version: Version,
    pub block: Block,
}

/// Why a transaction version cannot integrate now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
    /// A newer version exists; plan that one instead.
    Superseded { latest: Version },
    /// Defined for another repository or branch.
    OtherTarget,
    /// Defined against another base than the branch's current revision.
    StaleBase { defined: GitObjectId },
    /// Carries `change`, which an eligible transaction with a lower ID carries too.
    SharedChange {
        change: ChangeId,
        with: TransactionId,
    },
    /// Needs `change`, which no eligible transaction carries (or the store lacks).
    Missing(ChangeId),
    /// Needs a change carried by a transaction that is itself blocked.
    Upstream(TransactionId),
    /// Its changes cannot be ordered: they depend on a cycle.
    ChangeCycle(Vec<ChangeId>),
    /// A change is based in another repository or Git object format.
    Incompatible(ChangeId),
    /// The transactions it must integrate with need each other, and also touch
    /// the same paths, so no member order exists. Regroup the changes.
    TransactionCycle,
    /// Its group was refused (see [`GroupError`]).
    Group(GroupError),
    /// Its group's candidate does not apply on the base.
    Conflict { change: ChangeId, path: GitPath },
    /// A change names an object the repository does not hold.
    MissingObject {
        change: ChangeId,
        object: GitObjectId,
    },
}

/// How two proposals interact. `first` comes earlier in the plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Contention {
    /// Both candidates change these exact paths.
    Paths {
        first: GroupId,
        second: GroupId,
        paths: Vec<GitPath>,
    },
    /// Graph evidence relates a change of each, with the edges that explain it.
    Related {
        first: GroupId,
        second: GroupId,
        change: ChangeId,
        other: ChangeId,
        reasons: Vec<Reason>,
    },
}

/// Why planning failed as a whole. Per-transaction problems are [`Blocked`] instead.
#[derive(Debug)]
pub enum Error {
    /// The same transaction was listed twice.
    DuplicateTransaction(TransactionId),
    /// Authorization or a transaction read failed.
    Port(PortError),
    Git(continuum_git::Error),
    /// A change read failed while resolving a closure.
    Closure(ClosureError),
    /// The repository or transactions moved during planning; plan again.
    Group(continuum_group::Error),
    Worktree(continuum_worktree::Error),
    Query(QueryError),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateTransaction(t) => write!(f, "transaction {t} listed twice"),
            Self::Port(e) => write!(f, "port: {e}"),
            Self::Git(e) => write!(f, "git: {e}"),
            Self::Closure(e) => write!(f, "closure: {e}"),
            Self::Group(e) => write!(f, "group: {e}"),
            Self::Worktree(e) => write!(f, "worktree: {e}"),
            Self::Query(e) => write!(f, "graph: {e}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::DuplicateTransaction(_) => None,
            Self::Port(e) => Some(e),
            Self::Git(e) => Some(e),
            Self::Closure(e) => Some(e),
            Self::Group(e) => Some(e),
            Self::Worktree(e) => Some(e),
            Self::Query(e) => Some(e),
        }
    }
}

impl From<PortError> for Error {
    fn from(e: PortError) -> Self {
        Self::Port(e)
    }
}
impl From<continuum_git::Error> for Error {
    fn from(e: continuum_git::Error) -> Self {
        Self::Git(e)
    }
}
impl From<QueryError> for Error {
    fn from(e: QueryError) -> Self {
        Self::Query(e)
    }
}

/// Where the plan is going, and its read handles.
struct Context<'a, C, S: ?Sized> {
    auth: &'a AuthContext,
    transactions: &'a Transactions<C>,
    store: &'a S,
    repo: &'a Path,
    target: Target,
}

/// One live transaction: its record, its own closure and the transactions it needs.
struct Live {
    record: TransactionVersion,
    /// Members of its own closure it carries itself.
    carried: Vec<PublishedChange>,
    needs: BTreeSet<TransactionId>,
}

/// Plan `eligible` transaction versions for `branch` of `repository` at its
/// current revision in `repo`. Reads only.
///
/// Needs `AssessIntegration` and `ReadChanges` on the repository. Transactions
/// that need each other's changes are grouped together; independent ones get
/// groups of their own. A group whose members touch no common path is
/// `Compatible`; otherwise it is `Ordered`, dependencies first. With `graph`,
/// proposals are related by graph evidence; without, their interaction beyond
/// shared paths is reported as unassessed.
#[allow(clippy::too_many_arguments)]
pub fn plan<C: ChangePort, S: ChangeStore + ?Sized>(
    auth: &AuthContext,
    transactions: &Transactions<C>,
    store: &S,
    repo: &Path,
    repository: &RepositoryId,
    branch: &Branch,
    eligible: &[(TransactionId, Version)],
    graph: Option<&Graph>,
) -> Result<Plan, Error> {
    auth.require(Permission::AssessIntegration, repository)?;
    let base = GitCli::open(repo)?.resolve_commit(branch.as_str())?;
    let mut pins: Vec<&(TransactionId, Version)> = eligible.iter().collect();
    pins.sort();
    if let Some(pair) = pins.windows(2).find(|p| p[0].0 == p[1].0) {
        return Err(Error::DuplicateTransaction(pair[0].0.clone()));
    }
    let context = Context {
        auth,
        transactions,
        store,
        repo,
        target: Target {
            repository: repository.as_str().to_owned(),
            revision: base.clone(),
        },
    };
    let mut blocked = Vec::new();
    let records = current(&context, repository, branch, &base, &pins, &mut blocked)?;
    let live = needs(&context, records, &mut blocked)?;
    let mut proposals = Vec::new();
    let mut touched = Vec::new();
    for component in components(&live) {
        let members: Vec<&Live> = component.iter().map(|t| &live[t]).collect();
        match propose(&context, &members)? {
            Ok((proposal, paths)) => {
                proposals.push(proposal);
                touched.push(paths);
            }
            Err(block) => {
                blocked.extend(members.iter().map(|m| blocked_as(&m.record, block.clone())))
            }
        }
    }
    blocked.sort_by(|a, b| a.transaction.cmp(&b.transaction));
    let mut plan = Plan {
        repository: repository.clone(),
        branch: branch.clone(),
        base,
        proposals,
        blocked,
        contention: vec![],
        unknowns: vec![],
        truncated: false,
    };
    contend(&mut plan, &touched, &context.target, graph)?;
    Ok(plan)
}

fn blocked_as(record: &TransactionVersion, block: Block) -> Blocked {
    Blocked {
        transaction: record.id.clone(),
        version: record.version,
        block,
    }
}

/// Read each pinned version; keep those that are latest and target `branch` at `base`.
fn current<C: ChangePort, S: ?Sized>(
    context: &Context<'_, C, S>,
    repository: &RepositoryId,
    branch: &Branch,
    base: &GitObjectId,
    pins: &[&(TransactionId, Version)],
    blocked: &mut Vec<Blocked>,
) -> Result<Vec<TransactionVersion>, Error> {
    let mut records = Vec::new();
    for (id, version) in pins {
        let txs = context.transactions;
        let record = txs.version(context.auth, repository, id, *version)?;
        let latest = txs.latest(context.auth, repository, id)?.version;
        let target = record.manifest.target();
        let block = if latest != *version {
            Some(Block::Superseded { latest })
        } else if &target.repository != repository || &target.branch != branch {
            Some(Block::OtherTarget)
        } else if &target.base != base {
            Some(Block::StaleBase {
                defined: target.base.clone(),
            })
        } else {
            None
        };
        match block {
            Some(block) => blocked.push(blocked_as(&record, block)),
            None => records.push(record),
        }
    }
    Ok(records)
}

/// Resolve each transaction's own closure and find the transactions it needs.
/// Blocks shared changes, missing changes and, transitively, their dependents.
fn needs<C, S: ChangeStore + ?Sized>(
    context: &Context<'_, C, S>,
    records: Vec<TransactionVersion>,
    blocked: &mut Vec<Blocked>,
) -> Result<BTreeMap<TransactionId, Live>, Error> {
    let mut carriers: BTreeMap<ChangeId, TransactionId> = BTreeMap::new();
    let mut owned = Vec::new();
    for record in records {
        let changes = record.manifest.membership().changes();
        if let Some(change) = changes.iter().find(|c| carriers.contains_key(*c)) {
            let with = carriers[change].clone();
            let block = Block::SharedChange {
                change: change.clone(),
                with,
            };
            blocked.push(blocked_as(&record, block));
            continue;
        }
        carriers.extend(changes.iter().map(|c| (c.clone(), record.id.clone())));
        owned.push(record);
    }
    let mut live = BTreeMap::new();
    for record in owned {
        match own_closure(context, &record, &carriers)? {
            Ok(entry) => {
                live.insert(record.id.clone(), entry);
            }
            Err(block) => blocked.push(blocked_as(&record, block)),
        }
    }
    // A transaction needing a blocked one is blocked too, until nothing changes.
    loop {
        let upstream = live.iter().find_map(|(id, entry)| {
            let missing = entry.needs.iter().find(|n| !live.contains_key(*n))?;
            Some((id.clone(), missing.clone()))
        });
        let Some((id, missing)) = upstream else {
            return Ok(live);
        };
        if let Some(entry) = live.remove(&id) {
            blocked.push(blocked_as(&entry.record, Block::Upstream(missing)));
        }
    }
}

fn own_closure<C, S: ChangeStore + ?Sized>(
    context: &Context<'_, C, S>,
    record: &TransactionVersion,
    carriers: &BTreeMap<ChangeId, TransactionId>,
) -> Result<Result<Live, Block>, Error> {
    let membership = record.manifest.membership();
    let closure =
        match continuum_closure::resolve(context.store, &context.target, membership.changes()) {
            Ok(closure) => closure,
            Err(e) => return closure_block(e).map(Err),
        };
    let own: BTreeSet<&ChangeId> = membership.changes().iter().collect();
    let mut needs = BTreeSet::new();
    let foreign = closure
        .members()
        .iter()
        .map(|m| m.id())
        .filter(|c| !own.contains(c));
    for change in foreign.chain(membership.requires()) {
        match carriers.get(change) {
            Some(carrier) => needs.insert(carrier.clone()),
            None => return Ok(Err(Block::Missing(change.clone()))),
        };
    }
    let carried = closure
        .members()
        .iter()
        .filter(|m| own.contains(m.id()))
        .cloned()
        .collect();
    Ok(Ok(Live {
        record: record.clone(),
        carried,
        needs,
    }))
}

/// Closure failures that block one transaction; read failures fail the plan.
fn closure_block(error: ClosureError) -> Result<Block, Error> {
    match error {
        ClosureError::MissingRequired { missing, .. } => Ok(Block::Missing(missing)),
        ClosureError::UnknownRoot(change) => Ok(Block::Missing(change)),
        ClosureError::Cycle(changes) => Ok(Block::ChangeCycle(changes)),
        ClosureError::Incompatible { change, .. } => Ok(Block::Incompatible(change)),
        other => Err(Error::Closure(other)),
    }
}

/// Transactions connected by needs, each component sorted, components by lowest ID.
fn components(live: &BTreeMap<TransactionId, Live>) -> Vec<Vec<TransactionId>> {
    let mut adjacent: BTreeMap<&TransactionId, BTreeSet<&TransactionId>> =
        live.keys().map(|id| (id, BTreeSet::new())).collect();
    for (id, entry) in live {
        for need in &entry.needs {
            adjacent.entry(id).or_default().insert(need);
            adjacent.entry(need).or_default().insert(id);
        }
    }
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for start in live.keys() {
        if !seen.insert(start) {
            continue;
        }
        let mut component = BTreeSet::from([start.clone()]);
        let mut pending = vec![start];
        while let Some(next) = pending.pop() {
            for other in adjacent.get(next).into_iter().flatten() {
                if seen.insert(*other) {
                    component.insert((*other).clone());
                    pending.push(*other);
                }
            }
        }
        out.push(component.into_iter().collect());
    }
    out
}

/// Build, check and plan the group for one component.
fn propose<C: ChangePort, S: ChangeStore + ?Sized>(
    context: &Context<'_, C, S>,
    members: &[&Live],
) -> Result<Result<(Proposal, BTreeSet<GitPath>), Block>, Error> {
    let Some((combination, ordered)) = combine(members) else {
        return Ok(Err(Block::TransactionCycle));
    };
    let records: Vec<TransactionVersion> = ordered.iter().map(|m| m.record.clone()).collect();
    let group = match Group::assemble(combination, &records) {
        Ok(group) => group,
        Err(e) => return Ok(Err(Block::Group(e))),
    };
    let closure = match continuum_group::resolve(
        context.auth,
        context.transactions,
        context.store,
        context.repo,
        &group,
    ) {
        Ok(closure) => closure,
        Err(continuum_group::Error::Group(e)) => return Ok(Err(Block::Group(e))),
        Err(e) => return Err(Error::Group(e)),
    };
    let candidate = match continuum_worktree::plan_candidate(context.repo, &closure) {
        Ok(candidate) => candidate,
        Err(e) => return worktree_block(e).map(Err),
    };
    let touched = paths(closure.members()).into_iter().cloned().collect();
    let proposal = Proposal {
        order: continuum_impact::order(&closure),
        closure: closure.id().clone(),
        group,
        candidate,
    };
    Ok(Ok((proposal, touched)))
}

fn worktree_block(error: continuum_worktree::Error) -> Result<Block, Error> {
    match error {
        continuum_worktree::Error::Conflict { change, path, .. } => {
            Ok(Block::Conflict { change, path })
        }
        continuum_worktree::Error::MissingObject { change, object } => {
            Ok(Block::MissingObject { change, object })
        }
        other => Err(Error::Worktree(other)),
    }
}

/// `Compatible` when no path is touched by two members; else `Ordered`, each
/// member after those it needs, ties by ID. `None` when no such order exists.
fn combine<'a>(members: &[&'a Live]) -> Option<(Combination, Vec<&'a Live>)> {
    let mut touched: BTreeMap<&GitPath, &TransactionId> = BTreeMap::new();
    let overlapping = members.iter().any(|m| {
        paths(&m.carried)
            .into_iter()
            .any(|p| *touched.entry(p).or_insert(&m.record.id) != &m.record.id)
    });
    if !overlapping {
        return Some((Combination::Compatible, members.to_vec()));
    }
    let after = ordering_needs(members);
    let mut placed: BTreeSet<&TransactionId> = BTreeSet::new();
    let mut ordered = Vec::with_capacity(members.len());
    while ordered.len() < members.len() {
        let next = members.iter().find(|m| {
            !placed.contains(&m.record.id)
                && after
                    .get(&m.record.id)
                    .into_iter()
                    .flatten()
                    .all(|n| placed.contains(n))
        })?;
        placed.insert(&next.record.id);
        ordered.push(*next);
    }
    Some((Combination::Ordered, ordered))
}

/// What each member must follow in an `Ordered` group: its needs, plus every
/// member carrying a change one of its own changes depends on, optionally or
/// not. An optional dependency only orders changes already in the group, but
/// in the combined closure it does order them, so the member order must agree.
fn ordering_needs<'a>(
    members: &[&'a Live],
) -> BTreeMap<&'a TransactionId, BTreeSet<&'a TransactionId>> {
    let carrier: BTreeMap<&ChangeId, &TransactionId> = members
        .iter()
        .flat_map(|m| m.carried.iter().map(move |c| (c.id(), &m.record.id)))
        .collect();
    members
        .iter()
        .map(|m| {
            let own = &m.record.id;
            let declared = m
                .carried
                .iter()
                .flat_map(|c| c.manifest().dependencies())
                .filter_map(|d| carrier.get(&d.change).copied())
                .filter(|t| *t != own);
            (own, m.needs.iter().chain(declared).collect())
        })
        .collect()
}

fn paths(changes: &[PublishedChange]) -> BTreeSet<&GitPath> {
    changes
        .iter()
        .flat_map(|c| c.manifest().modifications())
        .map(|m| &m.path)
        .collect()
}

/// Shared paths between proposals and, with a graph, explained relations.
/// `touched[i]` holds the paths proposal `i`'s closure changes.
fn contend(
    plan: &mut Plan,
    touched: &[BTreeSet<GitPath>],
    target: &Target,
    graph: Option<&Graph>,
) -> Result<(), Error> {
    let mut contention = Vec::new();
    for (i, first) in plan.proposals.iter().enumerate() {
        for (j, second) in plan.proposals.iter().enumerate().skip(i + 1) {
            let paths: Vec<GitPath> = touched[i].intersection(&touched[j]).cloned().collect();
            if !paths.is_empty() {
                contention.push(Contention::Paths {
                    first: first.group.id(),
                    second: second.group.id(),
                    paths,
                });
            }
        }
    }
    let Some(graph) = graph else {
        if plan.proposals.len() > 1 {
            plan.unknowns.push(Unknown::InteractionUnassessed);
        }
        plan.contention = contention;
        return Ok(());
    };
    let carrier: BTreeMap<&ChangeId, usize> = plan
        .proposals
        .iter()
        .enumerate()
        .flat_map(|(i, p)| p.group.changes().map(move |c| (c, i)))
        .collect();
    let mut unknowns = BTreeSet::new();
    for (i, proposal) in plan.proposals.iter().enumerate() {
        for change in proposal.group.changes() {
            let related = continuum_impact::related(graph, target, change, RELATED)?;
            plan.truncated |= related.truncated;
            unknowns.extend(related.unknowns);
            for found in related.related {
                let NodeId::Change(other) = &found.change else {
                    continue;
                };
                let Some(&j) = carrier.get(other) else {
                    continue;
                };
                if j > i {
                    contention.push(Contention::Related {
                        first: proposal.group.id(),
                        second: plan.proposals[j].group.id(),
                        change: change.clone(),
                        other: other.clone(),
                        reasons: found.reasons,
                    });
                }
            }
        }
    }
    plan.unknowns = unknowns.into_iter().collect();
    plan.contention = contention;
    Ok(())
}
