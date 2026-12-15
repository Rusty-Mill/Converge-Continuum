//! Evidence domain types. No I/O.
use continuum_kernel::GitObjectId;
use std::collections::BTreeMap;

/// How far a fact is established. Ordered weakest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Status {
    /// Nothing links the fact to a package; it is not proof of no effect.
    Unknown,
    /// A conservative hint, such as directory containment or an edge that only
    /// holds under a feature or platform.
    Inferred,
    /// Stated directly by the analyzer's output for the pinned revision.
    Observed,
}

/// The tool that produced metadata, with the exact arguments it ran with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Analyzer {
    pub tool: String,
    pub version: String,
    pub args: Vec<String>,
}

/// Cargo metadata for one pinned source revision, or why there is none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub revision: GitObjectId,
    pub metadata: Metadata,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Metadata {
    Observed {
        analyzer: Analyzer,
        workspace: Workspace,
    },
    /// No usable metadata at this revision; every path there is `Unknown`.
    /// `analyzer` is set when Cargo ran and its output was not usable.
    Absent {
        reason: String,
        analyzer: Option<Analyzer>,
    },
}

/// A Cargo workspace whose root is the repository root. Paths are
/// repository-relative with `/` separators; the root directory is `""`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workspace {
    /// Members sorted by name; Cargo requires member names to be unique.
    pub members: Vec<Package>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Package {
    pub name: String,
    pub version: String,
    /// Directory holding the package's `Cargo.toml`.
    pub dir: String,
    /// Sorted by source path, then name.
    pub targets: Vec<Target>,
    pub features: BTreeMap<String, Vec<String>>,
    /// Declarations in manifest order, as Cargo reports them.
    pub dependencies: Vec<Declared>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub name: String,
    /// Cargo target kinds such as `lib`, `bin`, `test` or `custom-build`.
    pub kinds: Vec<String>,
    pub src: String,
}

impl Target {
    pub fn is_build_script(&self) -> bool {
        self.kinds.iter().any(|kind| kind == "custom-build")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DepKind {
    Normal,
    Dev,
    Build,
}

/// An explicit dependency declaration from a manifest, unresolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Declared {
    /// Package name of the dependency (not the `package =` rename).
    pub name: String,
    pub req: String,
    pub kind: DepKind,
    pub optional: bool,
    /// `cfg(...)` or target triple the declaration is limited to.
    pub platform: Option<String>,
    pub features: Vec<String>,
    pub default_features: bool,
    pub source: Source,
}

impl Declared {
    /// Unconditional declarations are observed edges; feature- or
    /// platform-gated ones only hold in some builds.
    pub fn status(&self) -> Status {
        if self.optional || self.platform.is_some() {
            return Status::Inferred;
        }
        Status::Observed
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// A path dependency on this workspace member (by name).
    Member(String),
    /// A path dependency inside the repository that is not a member.
    Path(String),
    /// A registry or Git declaration with a member's name. `[patch]` or
    /// `[replace]` may redirect it to that member, so it is an inferred edge.
    NamedLikeMember(String),
    /// A path dependency outside the repository; not analyzed.
    OutsideRepository,
    /// Registry, Git or other source; versions are not resolved here.
    External,
}

/// A dependency edge between two workspace members.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Edge {
    pub dependent: String,
    pub dependency: String,
    pub kind: DepKind,
    pub status: Status,
}

impl Workspace {
    pub fn member(&self, name: &str) -> Option<&Package> {
        self.members.iter().find(|package| package.name == name)
    }

    /// Every member-to-member edge, sorted and deduplicated. When one pair has
    /// several declarations of a kind, the strongest status wins.
    pub fn edges(&self) -> Vec<Edge> {
        let mut strongest: BTreeMap<(String, String, DepKind), Status> = BTreeMap::new();
        for package in &self.members {
            for declared in &package.dependencies {
                let (dependency, status) = match &declared.source {
                    Source::Member(name) => (name, declared.status()),
                    Source::NamedLikeMember(name) => (name, Status::Inferred),
                    _ => continue,
                };
                let key = (package.name.clone(), dependency.clone(), declared.kind);
                let entry = strongest.entry(key).or_insert(Status::Unknown);
                *entry = (*entry).max(status);
            }
        }
        strongest
            .into_iter()
            .map(|((dependent, dependency, kind), status)| Edge {
                dependent,
                dependency,
                kind,
                status,
            })
            .collect()
    }
}
