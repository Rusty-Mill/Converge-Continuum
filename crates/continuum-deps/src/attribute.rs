//! Attribute exact path transitions to workspace members and propagate impact
//! along reverse dependencies. No I/O; output order is deterministic.
use crate::model::{DepKind, Metadata, Package, Snapshot, Source, Status, Workspace};
use continuum_kernel::{GitPath, Modification};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Which pinned revision a fact is about: a path's `before` state is
/// attributed against the base, its `after` state against the result.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Side {
    Base,
    Result,
}

/// Why a path maps (or does not map) to a package.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PathClass {
    /// The member's own `Cargo.toml`.
    Manifest,
    /// Exactly the source root of the named target.
    TargetRoot(String),
    /// Exactly a `custom-build` target's source (`build.rs`).
    BuildScript,
    /// Under the member's directory but not a target root: containment only,
    /// since module inclusion is not checked without compiling.
    Contained,
    /// Under the directory of a path dependency that is not a member, such as
    /// an excluded or vendored crate: affects every member declaring it.
    PathDependency(String),
    /// Root `Cargo.toml`, `Cargo.lock`, toolchain file or `.cargo` config:
    /// conservatively affects every member.
    WorkspaceInput,
    /// Outside every member directory.
    Unowned,
    /// The revision has no usable metadata.
    NoMetadata,
}

impl PathClass {
    pub fn status(&self) -> Status {
        match self {
            Self::Manifest | Self::TargetRoot(_) | Self::BuildScript => Status::Observed,
            Self::Contained | Self::PathDependency(_) | Self::WorkspaceInput => Status::Inferred,
            Self::Unowned | Self::NoMetadata => Status::Unknown,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathEvidence {
    pub side: Side,
    pub path: GitPath,
    pub class: PathClass,
    /// Owning member, when one directory contains the path.
    pub package: Option<String>,
    pub status: Status,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reason {
    Path {
        path: GitPath,
        class: PathClass,
    },
    /// The package declares `dependency`, which is impacted.
    ReverseDependency {
        dependency: String,
        kind: DepKind,
        edge: Status,
    },
}

impl Reason {
    fn status(&self) -> Status {
        match self {
            Self::Path { class, .. } => class.status(),
            Self::ReverseDependency { .. } => Status::Inferred,
        }
    }
}

/// One possibly affected member at one revision, with every reason found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Impact {
    pub side: Side,
    pub package: String,
    /// The strongest status among `reasons`.
    pub status: Status,
    pub reasons: Vec<Reason>,
}

/// Dependency evidence for one change, carrying the snapshots (revision and
/// analyzer) it was derived from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Evidence {
    pub base: Snapshot,
    pub result: Snapshot,
    /// One entry per owning member of a path; sorted by side, path bytes,
    /// then package.
    pub paths: Vec<PathEvidence>,
    /// Sorted by side, then package name.
    pub impacts: Vec<Impact>,
}

impl Evidence {
    /// True when some path could not be linked to any package. Such a path is
    /// not proof of no effect: a consumer must treat it as possibly affecting
    /// anything, for example by falling back to full validation.
    pub fn has_unknown(&self) -> bool {
        self.paths.iter().any(|path| path.status == Status::Unknown)
    }
}

const WORKSPACE_INPUTS: [&[u8]; 6] = [
    b"Cargo.toml",
    b"Cargo.lock",
    b"rust-toolchain",
    b"rust-toolchain.toml",
    b".cargo/config",
    b".cargo/config.toml",
];

/// Attribute `modifications` against the base and result snapshots.
///
/// The caller pins `base` to the change's base revision and `result` to the
/// revision holding its result tree. Path contents are never read, so binary
/// files, symlinks and gitlinks are attributed by path alone, and a rename
/// (delete + add) is attributed at both of its paths.
pub fn attribute(base: Snapshot, result: Snapshot, modifications: &[Modification]) -> Evidence {
    let mut paths = Vec::new();
    for modification in modifications {
        if modification.before.is_some() {
            paths.extend(classify(Side::Base, &base, &modification.path));
        }
        if modification.after.is_some() {
            paths.extend(classify(Side::Result, &result, &modification.path));
        }
    }
    paths.sort_by(|a, b| (a.side, &a.path, &a.package).cmp(&(b.side, &b.path, &b.package)));
    paths.dedup();
    let mut impacts = impacts_for(Side::Base, &base, &paths);
    impacts.extend(impacts_for(Side::Result, &result, &paths));
    Evidence {
        base,
        result,
        paths,
        impacts,
    }
}

/// One entry per member the path belongs to; a path that no member claims
/// gets a single entry without a package.
fn classify(side: Side, snapshot: &Snapshot, path: &GitPath) -> Vec<PathEvidence> {
    let found = match &snapshot.metadata {
        Metadata::Absent { .. } => vec![(PathClass::NoMetadata, None)],
        Metadata::Observed { workspace, .. } => classify_in(workspace, path.as_bytes()),
    };
    found
        .into_iter()
        .map(|(class, package)| PathEvidence {
            side,
            path: path.clone(),
            status: class.status(),
            class,
            package,
        })
        .collect()
}

fn classify_in(workspace: &Workspace, path: &[u8]) -> Vec<(PathClass, Option<String>)> {
    if WORKSPACE_INPUTS.contains(&path) {
        return vec![(PathClass::WorkspaceInput, None)];
    }
    // Cargo names a target's source exactly, even outside the member's
    // directory, and two members may share one source: every one counts.
    let mut found: Vec<(PathClass, Option<String>)> = Vec::new();
    for package in &workspace.members {
        if let Some(target) = package.targets.iter().find(|t| t.src.as_bytes() == path) {
            let class = if target.is_build_script() {
                PathClass::BuildScript
            } else {
                PathClass::TargetRoot(target.name.clone())
            };
            found.push((class, Some(package.name.clone())));
        }
    }
    let (class, package) = classify_by_directory(workspace, path);
    let claimed = found.iter().any(|(_, owner)| *owner == package);
    if found.is_empty() || (package.is_some() && !claimed) {
        found.push((class, package));
    }
    found
}

/// Containment: the longest member or non-member path dependency directory.
fn classify_by_directory(workspace: &Workspace, path: &[u8]) -> (PathClass, Option<String>) {
    let owner = workspace
        .members
        .iter()
        .filter(|package| inside(path, package.dir.as_bytes()))
        .max_by_key(|package| package.dir.len());
    let owner_len = owner.map(|package| package.dir.len());
    let vendored = path_dependency_dirs(workspace)
        .filter(|dir| inside(path, dir.as_bytes()))
        .filter(|dir| owner_len.is_none_or(|len| dir.len() > len))
        .max_by_key(|dir| dir.len());
    if let Some(dir) = vendored {
        return (PathClass::PathDependency(dir.to_owned()), None);
    }
    let Some(owner) = owner else {
        return (PathClass::Unowned, None);
    };
    let class = if path == join(&owner.dir, "Cargo.toml").as_bytes() {
        PathClass::Manifest
    } else {
        PathClass::Contained
    };
    (class, Some(owner.name.clone()))
}

/// Directories of path dependencies that are not members.
fn path_dependency_dirs(workspace: &Workspace) -> impl Iterator<Item = &str> {
    workspace
        .members
        .iter()
        .flat_map(|package| &package.dependencies)
        .filter_map(|declared| match &declared.source {
            Source::Path(dir) => Some(dir.as_str()),
            _ => None,
        })
}

fn declares_path(package: &Package, dir: &str) -> bool {
    package
        .dependencies
        .iter()
        .any(|declared| declared.source == Source::Path(dir.to_owned()))
}

fn inside(path: &[u8], dir: &[u8]) -> bool {
    dir.is_empty() || (path.starts_with(dir) && path.get(dir.len()) == Some(&b'/'))
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        return name.to_owned();
    }
    format!("{dir}/{name}")
}

type Found = BTreeMap<String, BTreeSet<Reason>>;

fn impacts_for(side: Side, snapshot: &Snapshot, paths: &[PathEvidence]) -> Vec<Impact> {
    let Metadata::Observed { workspace, .. } = &snapshot.metadata else {
        return Vec::new();
    };
    let mut found = Found::new();
    for evidence in paths.iter().filter(|e| e.side == side) {
        let reason = Reason::Path {
            path: evidence.path.clone(),
            class: evidence.class.clone(),
        };
        let owners: Vec<&str> = match (&evidence.class, &evidence.package) {
            (PathClass::WorkspaceInput, _) => {
                workspace.members.iter().map(|p| p.name.as_str()).collect()
            }
            (PathClass::PathDependency(dir), _) => workspace
                .members
                .iter()
                .filter(|p| declares_path(p, dir))
                .map(|p| p.name.as_str())
                .collect(),
            (_, Some(package)) => vec![package.as_str()],
            (_, None) => Vec::new(),
        };
        for owner in owners {
            add(&mut found, owner, reason.clone());
        }
    }
    propagate(workspace, &mut found);
    found
        .into_iter()
        .map(|(package, reasons)| Impact {
            side,
            status: reasons
                .iter()
                .map(Reason::status)
                .max()
                .unwrap_or(Status::Unknown),
            package,
            reasons: reasons.into_iter().collect(),
        })
        .collect()
}

fn add(found: &mut Found, package: &str, reason: Reason) {
    found.entry(package.to_owned()).or_default().insert(reason);
}

/// Normal and build edges propagate transitively. A dev edge reaches the
/// dependent's tests and examples only, so it does not propagate further.
fn propagate(workspace: &Workspace, found: &mut Found) {
    let mut dependents: BTreeMap<String, Vec<(String, DepKind, Status)>> = BTreeMap::new();
    for edge in workspace.edges() {
        dependents.entry(edge.dependency).or_default().push((
            edge.dependent,
            edge.kind,
            edge.status,
        ));
    }
    let mut queue: VecDeque<String> = found.keys().cloned().collect();
    let mut spread: BTreeSet<String> = queue.iter().cloned().collect();
    while let Some(dependency) = queue.pop_front() {
        for (dependent, kind, edge) in dependents.get(&dependency).into_iter().flatten() {
            let reason = Reason::ReverseDependency {
                dependency: dependency.clone(),
                kind: *kind,
                edge: *edge,
            };
            add(found, dependent, reason);
            if *kind != DepKind::Dev && spread.insert(dependent.clone()) {
                queue.push_back(dependent.clone());
            }
        }
    }
}
