//! Project dependency evidence into `continuum-graph` observations. No I/O.
//!
//! Each observation is one source's complete statement about one subject at a
//! pinned revision. Re-observing the same subject replaces the earlier statement.
//! The source keys are therefore stable and carry no analyzer version. The
//! version stays on the [`Snapshot`] the observation came from.
use crate::Error;
use crate::attribute::{Evidence, PathClass, Side};
use crate::model::{Metadata, Package, Snapshot, Status, Workspace};
use continuum_graph::{Basis, Edge, EdgeKind, Key, NodeId, Observation, ObservedEdge};
use continuum_kernel::GitPath;
use std::collections::BTreeMap;

/// Source of component statements: membership, owned build inputs, dependencies.
pub const COMPONENT_SOURCE: &str = "continuum-deps/cargo-metadata";
/// Source of file statements: which components a changed path belongs to.
pub const OWNERSHIP_SOURCE: &str = "continuum-deps/attribution";

/// One observation per workspace member at the snapshot's revision:
/// `ComponentOf` the repository, `Owns` its manifest and every in-repository
/// target source (observed), and `UsesComponent` for each member it depends on.
/// A dependency edge is observed when some declaration of it is unconditional,
/// otherwise inferred; dependency kinds (normal, dev, build) collapse into one
/// edge.
///
/// `previous` is the snapshot the graph last received component statements
/// from, if any. Every member of it that is no longer a member gets an
/// observation with no edges at the new revision, so a removed or renamed
/// component leaves no stale statement. Absent metadata yields no observations:
/// nothing is known, so earlier statements stand.
pub fn component_observations(
    repository: &Key,
    previous: Option<&Snapshot>,
    snapshot: &Snapshot,
) -> Result<Vec<Observation>, Error> {
    let Metadata::Observed { workspace, .. } = &snapshot.metadata else {
        return Ok(Vec::new());
    };
    let uses = uses_by_dependent(workspace);
    let mut observations = workspace
        .members
        .iter()
        .map(|package| {
            let subject = component(repository, &package.name)?;
            let mut edges = vec![observed(edge(
                subject.clone(),
                EdgeKind::ComponentOf,
                NodeId::Repository(repository.clone()),
            )?)];
            for path in owned_paths(package) {
                let to = file(repository, path)?;
                edges.push(observed(edge(subject.clone(), EdgeKind::Owns, to)?));
            }
            for (dependency, status) in uses.get(&package.name).into_iter().flatten() {
                let Some(basis) = basis(*status) else {
                    continue;
                };
                let to = component(repository, dependency)?;
                let edge = edge(subject.clone(), EdgeKind::UsesComponent, to)?;
                edges.push(ObservedEdge { edge, basis });
            }
            observation(COMPONENT_SOURCE, subject, repository, snapshot, edges)
        })
        .collect::<Result<Vec<_>, Error>>()?;
    for name in retired(previous, workspace) {
        let subject = component(repository, name)?;
        observations.push(observation(
            COMPONENT_SOURCE,
            subject,
            repository,
            snapshot,
            Vec::new(),
        )?);
    }
    Ok(observations)
}

/// Members of `previous` that are not members of `current`.
fn retired<'a>(previous: Option<&'a Snapshot>, current: &Workspace) -> Vec<&'a str> {
    let Some(Snapshot {
        metadata: Metadata::Observed { workspace, .. },
        ..
    }) = previous
    else {
        return Vec::new();
    };
    workspace
        .members
        .iter()
        .map(|package| package.name.as_str())
        .filter(|name| current.member(name).is_none())
        .collect()
}

/// Containment ownership of every path the change touched, stated at the
/// result revision: one observation per path, so base and result never compete
/// for one key. Its owners are the members whose directory holds the path on
/// the result side, inferred, since module inclusion is not checked.
///
/// Manifests, target sources and build scripts are left to
/// [`component_observations`], which restates them whenever metadata is
/// observed: a manifest edit that drops a target then also drops its ownership,
/// though the target's source was not touched. Such a path, and every path with
/// no containing member on the result side (deleted, unowned, a workspace
/// input, a non-member path dependency) gets an observation with no edges,
/// which replaces this source's earlier owner. Absent result metadata yields no
/// observations: nothing is known, so earlier ownership stands.
pub fn ownership_observations(
    repository: &Key,
    evidence: &Evidence,
) -> Result<Vec<Observation>, Error> {
    if matches!(evidence.result.metadata, Metadata::Absent { .. }) {
        return Ok(Vec::new());
    }
    let mut owners: BTreeMap<&GitPath, BTreeMap<&str, Status>> = BTreeMap::new();
    for path in &evidence.paths {
        let entry = owners.entry(&path.path).or_default();
        let (Side::Result, PathClass::Contained, Some(package)) =
            (path.side, &path.class, &path.package)
        else {
            continue;
        };
        let status = entry.entry(package.as_str()).or_insert(Status::Unknown);
        *status = (*status).max(path.status);
    }
    owners
        .into_iter()
        .map(|(path, packages)| {
            let subject = NodeId::File {
                repository: repository.clone(),
                path: path.clone(),
            };
            let mut edges = Vec::new();
            for (package, status) in packages {
                let Some(basis) = basis(status) else {
                    continue;
                };
                let from = component(repository, package)?;
                edges.push(ObservedEdge {
                    edge: edge(from, EdgeKind::Owns, subject.clone())?,
                    basis,
                });
            }
            observation(
                OWNERSHIP_SOURCE,
                subject,
                repository,
                &evidence.result,
                edges,
            )
        })
        .collect()
}

/// Member-to-member dependencies with the strongest status over all kinds.
fn uses_by_dependent(workspace: &Workspace) -> BTreeMap<String, BTreeMap<String, Status>> {
    let mut uses: BTreeMap<String, BTreeMap<String, Status>> = BTreeMap::new();
    for edge in workspace.edges() {
        let status = uses
            .entry(edge.dependent)
            .or_default()
            .entry(edge.dependency)
            .or_insert(Status::Unknown);
        *status = (*status).max(edge.status);
    }
    uses
}

/// The manifest and every in-repository target source, deduplicated.
fn owned_paths(package: &Package) -> Vec<String> {
    let manifest = if package.dir.is_empty() {
        "Cargo.toml".to_owned()
    } else {
        format!("{}/Cargo.toml", package.dir)
    };
    let mut paths: Vec<String> = package
        .targets
        .iter()
        .map(|target| target.src.clone())
        .filter(|src| !src.is_empty())
        .collect();
    paths.push(manifest);
    paths.sort();
    paths.dedup();
    paths
}

/// `Unknown` asserts nothing, so it projects no edge.
fn basis(status: Status) -> Option<Basis> {
    match status {
        Status::Observed => Some(Basis::Observed),
        Status::Inferred => Some(Basis::Inferred),
        Status::Unknown => None,
    }
}

fn observed(edge: Edge) -> ObservedEdge {
    ObservedEdge {
        edge,
        basis: Basis::Observed,
    }
}

fn observation(
    source: &str,
    subject: NodeId,
    repository: &Key,
    snapshot: &Snapshot,
    edges: Vec<ObservedEdge>,
) -> Result<Observation, Error> {
    let source = Key::new(source)?;
    Ok(Observation::new(
        source,
        subject,
        repository.clone(),
        snapshot.revision.clone(),
        edges,
    )?)
}

fn component(repository: &Key, name: &str) -> Result<NodeId, Error> {
    Ok(NodeId::Component {
        repository: repository.clone(),
        name: Key::new(name)?,
    })
}

fn file(repository: &Key, path: String) -> Result<NodeId, Error> {
    Ok(NodeId::File {
        repository: repository.clone(),
        path: GitPath::new(path.into_bytes()).map_err(Error::Path)?,
    })
}

fn edge(from: NodeId, kind: EdgeKind, to: NodeId) -> Result<Edge, Error> {
    Ok(Edge::new(from, kind, to)?)
}
