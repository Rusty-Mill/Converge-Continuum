//! Project dependency evidence into `continuum-graph` observations. No I/O.
//!
//! Each observation is one source's complete statement about one subject at a
//! pinned revision. Re-observing the same subject replaces the earlier statement.
//! The source keys are therefore stable and carry no analyzer version. The
//! version stays on the [`Snapshot`] the observation came from.
use crate::Error;
use crate::attribute::{Evidence, Side};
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
/// edge. Absent metadata yields no observations, so earlier statements about
/// those components stand until a later snapshot replaces them.
pub fn component_observations(
    repository: &Key,
    snapshot: &Snapshot,
) -> Result<Vec<Observation>, Error> {
    let Metadata::Observed { workspace, .. } = &snapshot.metadata else {
        return Ok(Vec::new());
    };
    let uses = uses_by_dependent(workspace);
    workspace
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
                let to = component(repository, dependency)?;
                let edge = edge(subject.clone(), EdgeKind::UsesComponent, to)?;
                edges.push(ObservedEdge {
                    edge,
                    basis: basis(*status),
                });
            }
            observation(COMPONENT_SOURCE, subject, repository, snapshot, edges)
        })
        .collect()
}

/// One observation per changed path on `side`, stating which components own it:
/// observed for a manifest or target source, inferred for containment. A path
/// with no owning component (unowned, a workspace input, a non-member path
/// dependency, or no metadata) gets an observation with no edges. That records
/// that the attribution found no owner and replaces any earlier owner.
pub fn ownership_observations(
    repository: &Key,
    evidence: &Evidence,
    side: Side,
) -> Result<Vec<Observation>, Error> {
    let snapshot = match side {
        Side::Base => &evidence.base,
        Side::Result => &evidence.result,
    };
    let mut owners: BTreeMap<&GitPath, Vec<(&str, Status)>> = BTreeMap::new();
    for path in evidence.paths.iter().filter(|p| p.side == side) {
        let entry = owners.entry(&path.path).or_default();
        if let Some(package) = &path.package {
            entry.push((package.as_str(), path.status));
        }
    }
    owners
        .into_iter()
        .map(|(path, packages)| {
            let subject = NodeId::File {
                repository: repository.clone(),
                path: path.clone(),
            };
            let edges = packages
                .into_iter()
                .map(|(package, status)| {
                    let from = component(repository, package)?;
                    Ok(ObservedEdge {
                        edge: edge(from, EdgeKind::Owns, subject.clone())?,
                        basis: basis(status),
                    })
                })
                .collect::<Result<Vec<_>, Error>>()?;
            observation(OWNERSHIP_SOURCE, subject, repository, snapshot, edges)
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

/// Unknown never reaches here: only owned paths and member edges are projected.
fn basis(status: Status) -> Basis {
    match status {
        Status::Observed => Basis::Observed,
        Status::Inferred | Status::Unknown => Basis::Inferred,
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
