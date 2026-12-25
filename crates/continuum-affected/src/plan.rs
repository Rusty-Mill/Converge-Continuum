//! Select the workspace members a change can affect, or fall back to all.

use crate::Inert;
use continuum_deps::{
    DepKind, Evidence, Metadata, PathClass, PathEvidence, Side, Snapshot, Source, Status, Workspace,
};
use continuum_kernel::{GitObjectId, GitPath};
use continuum_validation::Scope;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Plan encoding schema; bound into every plan digest.
pub const PLAN_SCHEMA: u16 = 2;

const DOMAIN: &[u8] = b"converge.continuum/affected-plan\0";

/// Why a plan validates every member. Each is a reason the analysis cannot
/// bound the change, not a judgment that the change is large.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Fallback {
    /// Cargo metadata is absent at this revision.
    NoMetadata(Side),
    /// The two revisions have different members (by name and directory).
    MembersChanged,
    /// A path no member owns: not proof of no effect.
    Unknown(Side, GitPath),
    /// The root manifest, lock file, toolchain file or Cargo configuration.
    WorkspaceInput(Side, GitPath),
    /// The change modifies no path, or only declared notes; a clean
    /// application alone is never sufficient validation.
    NoChange,
    /// The caller asked for the periodic full comparison.
    Periodic,
}

/// Why one member is selected. Every reason found is kept.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Why {
    /// `continuum-deps` impact at this revision, with its status.
    Impacted(Side, Status),
    /// The member has a build script, which may read any file: selected for
    /// every change.
    BuildScript,
    /// A selected build-script member (named) reaches it as a dependency.
    BuildScriptDependent(String),
    /// It declares a path dependency that is not a member (repository path,
    /// or `None` outside the repository). Its targets and build script are not
    /// analyzed, so it may read any file: selected for every change.
    UnanalyzedPath(Option<String>),
    /// A member selected for an unanalyzed path dependency (named) reaches
    /// it as a dependency.
    UnanalyzedPathDependent(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Selection {
    /// Every member.
    Full(Fallback),
    /// These members, by name, with why. Never empty.
    Affected(BTreeMap<String, BTreeSet<Why>>),
}

/// Which members to validate for one change, bound to its source revisions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    base: GitObjectId,
    result: GitObjectId,
    /// Result-side members, sorted by name; empty when result metadata is absent.
    members: Vec<String>,
    selection: Selection,
    /// Declared folders whose changed notes were left out, sorted.
    ignored: Vec<String>,
}

impl Plan {
    pub fn base(&self) -> &GitObjectId {
        &self.base
    }
    pub fn result(&self) -> &GitObjectId {
        &self.result
    }
    /// Every result-side member, sorted by name.
    pub fn members(&self) -> &[String] {
        &self.members
    }
    pub fn selection(&self) -> &Selection {
        &self.selection
    }

    /// The declared folders this plan relies on: it left out a changed note in
    /// each. Empty for a full plan, which leaves nothing out.
    pub fn ignored(&self) -> &[String] {
        &self.ignored
    }

    /// The members to validate, sorted: all of them for a full plan.
    pub fn selected(&self) -> Vec<&str> {
        match &self.selection {
            Selection::Full(_) => self.members.iter().map(String::as_str).collect(),
            Selection::Affected(chosen) => chosen.keys().map(String::as_str).collect(),
        }
    }

    /// The same revisions, validated in full: the periodic comparison.
    pub fn widen(self, why: Fallback) -> Self {
        Self {
            selection: Selection::Full(why),
            ignored: Vec::new(),
            ..self
        }
    }

    /// The validation scope to bind: `Full` for a full plan, so its evidence
    /// is the full run's; otherwise `Affected` with this plan's digest, so
    /// affected evidence can never satisfy a full requirement.
    pub fn scope(&self) -> Scope {
        match self.selection {
            Selection::Full(_) => Scope::Full,
            Selection::Affected(_) => Scope::Affected {
                plan: self.digest(),
            },
        }
    }

    /// SHA-256 over the revisions, the members, the selected names and the
    /// folders left out.
    /// Reasons are explanation, not identity, and are not bound.
    pub fn digest(&self) -> [u8; 32] {
        let mut out = Vec::with_capacity(256);
        out.extend_from_slice(DOMAIN);
        out.extend_from_slice(&PLAN_SCHEMA.to_be_bytes());
        object(&mut out, &self.base);
        object(&mut out, &self.result);
        names(&mut out, self.members.iter().map(String::as_str));
        match &self.selection {
            Selection::Full(_) => out.push(0),
            Selection::Affected(chosen) => {
                out.push(1);
                names(&mut out, chosen.keys().map(String::as_str));
            }
        }
        names(&mut out, self.ignored.iter().map(String::as_str));
        Sha256::digest(&out).into()
    }
}

/// Plan validation for the change `evidence` describes.
///
/// Falls back to every member, with the first reason in a fixed order, when
/// metadata is absent on either side, the member set changed, any path is
/// `Unknown` or a workspace input, or nothing changed. Otherwise it selects
/// every impacted member (owned paths plus reverse dependencies, as
/// `continuum-deps` propagates them), every member with a build script, and
/// the reverse dependencies of those.
pub fn plan(evidence: &Evidence) -> Plan {
    plan_ignoring(evidence, &Inert::default())
}

/// [`plan`], leaving out the files `inert` declares. Only a file no member
/// owns can be left out: an owned path, a target's source, a workspace input
/// or a path without metadata counts whatever is declared, and so does a
/// folder that holds a target's source. A change with nothing else in it still
/// validates every member.
pub fn plan_ignoring(evidence: &Evidence, inert: &Inert) -> Plan {
    let base = evidence.base.revision.clone();
    let result = evidence.result.revision.clone();
    let members = workspace(&evidence.result)
        .map(|w| w.members.iter().map(|p| p.name.clone()).collect())
        .unwrap_or_default();
    let inert = &unused(evidence, inert);
    let selection = match fallback(evidence, inert) {
        Some(why) => Selection::Full(why),
        None => select(evidence),
    };
    Plan {
        base,
        result,
        members,
        ignored: match selection {
            Selection::Full(_) => Vec::new(),
            Selection::Affected(_) => ignored(evidence, inert),
        },
        selection,
    }
}

/// `inert` without the folders some target's source is in, at either revision.
fn unused(evidence: &Evidence, inert: &Inert) -> Inert {
    let sources: BTreeSet<&str> = [&evidence.base, &evidence.result]
        .into_iter()
        .filter_map(workspace)
        .flat_map(|w| &w.members)
        .flat_map(|p| &p.targets)
        .filter_map(|t| Some(t.src.rsplit_once('/')?.0))
        .collect();
    inert.filtered(|folder| !sources.contains(folder))
}

/// The declared folder `path` is left out for, if it is.
fn left_out<'a>(path: &PathEvidence, inert: &'a Inert) -> Option<&'a str> {
    (path.class == PathClass::Unowned)
        .then(|| inert.covering(&path.path))
        .flatten()
}

fn ignored(evidence: &Evidence, inert: &Inert) -> Vec<String> {
    let folders: BTreeSet<&str> = evidence
        .paths
        .iter()
        .filter_map(|p| left_out(p, inert))
        .collect();
    folders.into_iter().map(str::to_owned).collect()
}

fn workspace(snapshot: &Snapshot) -> Option<&Workspace> {
    match &snapshot.metadata {
        Metadata::Observed { workspace, .. } => Some(workspace),
        Metadata::Absent { .. } => None,
    }
}

fn fallback(evidence: &Evidence, inert: &Inert) -> Option<Fallback> {
    let (Some(base), Some(result)) = (workspace(&evidence.base), workspace(&evidence.result))
    else {
        let side = match workspace(&evidence.base) {
            None => Side::Base,
            Some(_) => Side::Result,
        };
        return Some(Fallback::NoMetadata(side));
    };
    let layout = |w: &Workspace| -> Vec<(String, String)> {
        w.members
            .iter()
            .map(|p| (p.name.clone(), p.dir.clone()))
            .collect()
    };
    if layout(base) != layout(result) {
        return Some(Fallback::MembersChanged);
    }
    let mut counted = evidence
        .paths
        .iter()
        .filter(|p| left_out(p, inert).is_none())
        .peekable();
    if counted.peek().is_none() {
        return Some(Fallback::NoChange);
    }
    for path in counted {
        if path.status == Status::Unknown {
            return Some(Fallback::Unknown(path.side, path.path.clone()));
        }
        if path.class == PathClass::WorkspaceInput {
            return Some(Fallback::WorkspaceInput(path.side, path.path.clone()));
        }
    }
    None
}

/// Called only when both sides have the same members.
fn select(evidence: &Evidence) -> Selection {
    let mut chosen: BTreeMap<String, BTreeSet<Why>> = BTreeMap::new();
    for impact in &evidence.impacts {
        chosen
            .entry(impact.package.clone())
            .or_default()
            .insert(Why::Impacted(impact.side, impact.status));
    }
    let Some(result) = workspace(&evidence.result) else {
        return Selection::Full(Fallback::NoMetadata(Side::Result));
    };
    for package in &result.members {
        let mut seeds: Vec<Why> = package
            .dependencies
            .iter()
            .filter_map(|d| match &d.source {
                Source::Path(path) => Some(Why::UnanalyzedPath(Some(path.clone()))),
                Source::OutsideRepository => Some(Why::UnanalyzedPath(None)),
                _ => None,
            })
            .collect();
        if package.targets.iter().any(|t| t.is_build_script()) {
            seeds.push(Why::BuildScript);
        }
        if seeds.is_empty() {
            continue;
        }
        let unanalyzed = seeds.iter().any(|w| matches!(w, Why::UnanalyzedPath(_)));
        let built = seeds.contains(&Why::BuildScript);
        chosen
            .entry(package.name.clone())
            .or_default()
            .extend(seeds);
        for dependent in dependents(result, &package.name) {
            let reasons = chosen.entry(dependent).or_default();
            if built {
                reasons.insert(Why::BuildScriptDependent(package.name.clone()));
            }
            if unanalyzed {
                reasons.insert(Why::UnanalyzedPathDependent(package.name.clone()));
            }
        }
    }
    if chosen.is_empty() {
        return Selection::Full(Fallback::NoChange);
    }
    Selection::Affected(chosen)
}

/// Members reached from `root` along reverse dependencies, as
/// `continuum-deps` propagates impact: normal and build edges transitively, a
/// dev edge to the dependent only. Excludes `root`.
fn dependents(workspace: &Workspace, root: &str) -> BTreeSet<String> {
    let mut by_dependency: BTreeMap<&str, Vec<(&str, DepKind)>> = BTreeMap::new();
    let edges = workspace.edges();
    for edge in &edges {
        by_dependency
            .entry(edge.dependency.as_str())
            .or_default()
            .push((edge.dependent.as_str(), edge.kind));
    }
    let mut found = BTreeSet::new();
    let mut expanded = BTreeSet::from([root]);
    let mut queue = VecDeque::from([root]);
    while let Some(current) = queue.pop_front() {
        for &(dependent, kind) in by_dependency.get(current).into_iter().flatten() {
            if dependent != root {
                found.insert(dependent.to_owned());
            }
            if kind != DepKind::Dev && expanded.insert(dependent) {
                queue.push_back(dependent);
            }
        }
    }
    found
}

fn object(out: &mut Vec<u8>, id: &GitObjectId) {
    out.push(id.format());
    count(out, id.as_bytes().len());
    out.extend_from_slice(id.as_bytes());
}

fn names<'a>(out: &mut Vec<u8>, names: impl ExactSizeIterator<Item = &'a str>) {
    count(out, names.len());
    for name in names {
        count(out, name.len());
        out.extend_from_slice(name.as_bytes());
    }
}

fn count(out: &mut Vec<u8>, n: usize) {
    out.extend_from_slice(&(n as u64).to_be_bytes());
}
