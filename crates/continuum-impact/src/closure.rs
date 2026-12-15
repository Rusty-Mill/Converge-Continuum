//! Queries answered from a resolved closure alone: dependencies and candidate order.

use crate::{QueryError, Unknown};
use continuum_closure::{Closure, ClosureId, Deferred, Target};
use continuum_kernel::{ChangeId, DependencyKind, GitPath, PublishedChange};
use std::collections::{BTreeMap, BTreeSet};

/// What a member depends on inside its closure, and what was left out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dependencies {
    pub closure: ClosureId,
    pub target: Target,
    pub change: ChangeId,
    /// Members `change` transitively depends on (required or present optional),
    /// in closure order. Excludes `change`.
    pub upstream: Vec<ChangeId>,
    /// Deferred optional dependencies of `change` or of its upstream: explicit unknowns.
    pub deferred: Vec<Deferred>,
}

/// One member of a candidate order and the members it must follow.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrderStep {
    pub change: ChangeId,
    /// Direct dependencies that are members, sorted: the reason for this position.
    pub after: Vec<(ChangeId, DependencyKind)>,
}

/// Two members that modify the same exact paths. A hint, not a conflict verdict.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Overlap {
    /// Earlier in the candidate order.
    pub first: ChangeId,
    pub second: ChangeId,
    pub paths: Vec<GitPath>,
}

/// A candidate integration order. A recommendation only: it authorizes nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CandidateOrder {
    pub closure: ClosureId,
    pub target: Target,
    pub steps: Vec<OrderStep>,
    pub deferred: Vec<Deferred>,
    pub overlaps: Vec<Overlap>,
    pub unknowns: Vec<Unknown>,
}

/// Dependencies of one member, from the closure only (never from the graph).
pub fn dependencies(closure: &Closure, change: &ChangeId) -> Result<Dependencies, QueryError> {
    let members = member_index(closure);
    if !members.contains_key(change) {
        return Err(QueryError::NotAMember(change.clone()));
    }
    let mut seen = BTreeSet::new();
    let mut pending = vec![change];
    while let Some(next) = pending.pop() {
        for dependency in members
            .get(next)
            .into_iter()
            .flat_map(|m| member_deps(m, &members))
        {
            if seen.insert(dependency.0.clone()) {
                pending.push(dependency.0);
            }
        }
    }
    let upstream = closure
        .members()
        .iter()
        .map(PublishedChange::id)
        .filter(|id| seen.contains(*id))
        .cloned()
        .collect();
    let deferred = closure
        .deferred()
        .iter()
        .filter(|d| &d.change == change || seen.contains(&d.change))
        .cloned()
        .collect();
    Ok(Dependencies {
        closure: closure.id().clone(),
        target: closure.target().clone(),
        change: change.clone(),
        upstream,
        deferred,
    })
}

/// The closure's dependency order as a candidate, with reasons and path overlaps.
pub fn order(closure: &Closure) -> CandidateOrder {
    let members = member_index(closure);
    let steps = closure
        .members()
        .iter()
        .map(|m| OrderStep {
            change: m.id().clone(),
            after: member_deps(m, &members)
                .map(|(id, kind)| (id.clone(), kind))
                .collect(),
        })
        .collect();
    let unknowns = match closure.members().len() > 1 {
        true => vec![Unknown::InteractionUnassessed],
        false => vec![],
    };
    CandidateOrder {
        closure: closure.id().clone(),
        target: closure.target().clone(),
        steps,
        deferred: closure.deferred().to_vec(),
        overlaps: overlaps(closure.members()),
        unknowns,
    }
}

fn member_index(closure: &Closure) -> BTreeMap<&ChangeId, &PublishedChange> {
    closure.members().iter().map(|m| (m.id(), m)).collect()
}

/// Direct dependencies of `member` that are closure members, sorted by ID.
fn member_deps<'a>(
    member: &'a PublishedChange,
    members: &'a BTreeMap<&ChangeId, &PublishedChange>,
) -> impl Iterator<Item = (&'a ChangeId, DependencyKind)> {
    member
        .manifest()
        .dependencies()
        .iter()
        .filter(|d| members.contains_key(&d.change))
        .map(|d| (&d.change, d.kind))
}

/// Pairs of members touching the same exact paths, in order position.
fn overlaps(members: &[PublishedChange]) -> Vec<Overlap> {
    let paths: Vec<BTreeSet<&GitPath>> = members
        .iter()
        .map(|m| {
            m.manifest()
                .modifications()
                .iter()
                .map(|x| &x.path)
                .collect()
        })
        .collect();
    let mut found = Vec::new();
    for (i, first) in members.iter().enumerate() {
        for (j, second) in members.iter().enumerate().skip(i + 1) {
            let shared: Vec<GitPath> = paths[i]
                .intersection(&paths[j])
                .map(|p| (*p).clone())
                .collect();
            if !shared.is_empty() {
                found.push(Overlap {
                    first: first.id().clone(),
                    second: second.id().clone(),
                    paths: shared,
                });
            }
        }
    }
    found
}
