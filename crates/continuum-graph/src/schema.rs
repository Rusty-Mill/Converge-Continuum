//! Typed nodes and edges. Every edge kind fixes which node kinds it may connect.

use continuum_kernel::{ChangeId, DependencyKind, GitObjectId, GitPath, MAX_FIELD_BYTES};
use std::fmt;

/// Invalid graph input. Malformed external input never requires a panic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SchemaError {
    /// A key is empty, contains NUL or exceeds the kernel field limit.
    InvalidKey,
    /// The edge kind does not connect these node kinds.
    InvalidEndpoints {
        kind: EdgeKind,
        from: NodeKind,
        to: NodeKind,
    },
    /// An observation asserts more than `MAX_ITEMS` edges.
    LimitExceeded,
    /// An observation states the same edge twice.
    Duplicate,
    /// An observation claims `Basis::Declared`, which only immutable identities carry.
    DeclaredObservation,
}
impl fmt::Display for SchemaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "graph schema: {self:?}")
    }
}
impl std::error::Error for SchemaError {}

/// Opaque, stable text key. Same rule as kernel text fields: non-empty, no NUL, bounded.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Key(String);
impl Key {
    pub fn new(text: impl Into<String>) -> Result<Self, SchemaError> {
        let text = text.into();
        if text.is_empty() || text.len() > MAX_FIELD_BYTES || text.contains('\0') {
            return Err(SchemaError::InvalidKey);
        }
        Ok(Self(text))
    }
    /// Wrap text the kernel already validated with the same rule.
    pub(crate) fn kernel(text: &str) -> Self {
        Self(text.to_owned())
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A node's identity. Equal identities are the same node, whichever fact asserted it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum NodeId {
    Repository(Key),
    Revision {
        repository: Key,
        commit: GitObjectId,
    },
    Change(ChangeId),
    /// Opaque reference to an authoritative transaction version (M3); never minted here.
    TransactionVersion(Key),
    /// Opaque reference to an authoritative integration group (M3); never minted here.
    IntegrationGroup(Key),
    Component {
        repository: Key,
        name: Key,
    },
    File {
        repository: Key,
        path: GitPath,
    },
    Symbol(Key),
    Test(Key),
    Agent(Key),
    WorkItem(Key),
    Evidence(Key),
    Metric(Key),
}

/// The kind of a node, without its identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum NodeKind {
    Repository,
    Revision,
    Change,
    TransactionVersion,
    IntegrationGroup,
    Component,
    File,
    Symbol,
    Test,
    Agent,
    WorkItem,
    Evidence,
    Metric,
}

impl NodeId {
    pub fn kind(&self) -> NodeKind {
        match self {
            Self::Repository(_) => NodeKind::Repository,
            Self::Revision { .. } => NodeKind::Revision,
            Self::Change(_) => NodeKind::Change,
            Self::TransactionVersion(_) => NodeKind::TransactionVersion,
            Self::IntegrationGroup(_) => NodeKind::IntegrationGroup,
            Self::Component { .. } => NodeKind::Component,
            Self::File { .. } => NodeKind::File,
            Self::Symbol(_) => NodeKind::Symbol,
            Self::Test(_) => NodeKind::Test,
            Self::Agent(_) => NodeKind::Agent,
            Self::WorkItem(_) => NodeKind::WorkItem,
            Self::Evidence(_) => NodeKind::Evidence,
            Self::Metric(_) => NodeKind::Metric,
        }
    }
}

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Repository(k) => write!(f, "repository:{}", k.0.escape_debug()),
            Self::Revision { repository, commit } => {
                write!(f, "revision:{}@", repository.0.escape_debug())?;
                write_hex(f, commit.as_bytes())
            }
            Self::Change(id) => write!(f, "change:{id}"),
            Self::TransactionVersion(k) => write!(f, "transaction:{}", k.0.escape_debug()),
            Self::IntegrationGroup(k) => write!(f, "group:{}", k.0.escape_debug()),
            Self::Component { repository, name } => write!(
                f,
                "component:{}:{}",
                repository.0.escape_debug(),
                name.0.escape_debug()
            ),
            Self::File { repository, path } => write!(
                f,
                "file:{}:{}",
                repository.0.escape_debug(),
                path.as_bytes().escape_ascii()
            ),
            Self::Symbol(k) => write!(f, "symbol:{}", k.0.escape_debug()),
            Self::Test(k) => write!(f, "test:{}", k.0.escape_debug()),
            Self::Agent(k) => write!(f, "agent:{}", k.0.escape_debug()),
            Self::WorkItem(k) => write!(f, "work-item:{}", k.0.escape_debug()),
            Self::Evidence(k) => write!(f, "evidence:{}", k.0.escape_debug()),
            Self::Metric(k) => write!(f, "metric:{}", k.0.escape_debug()),
        }
    }
}

pub(crate) fn write_hex(f: &mut fmt::Formatter<'_>, bytes: &[u8]) -> fmt::Result {
    bytes.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
}

/// Relationship kinds. The direction reads "from <kind> to".
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum EdgeKind {
    /// Revision -> Repository.
    RevisionOf,
    /// Change -> Revision: the change's exact Git base.
    BasedOn,
    /// Change -> Change: identity-bound ancestry (a parent).
    DerivedFrom,
    /// Change -> Change: a declared dependency. Resolution is #984, not the graph.
    DependsOn(DependencyKind),
    /// Change -> Change: a supersession record replaces `from` by `to`.
    ReplacedBy,
    /// Change -> Agent: a supersession record by that actor withdraws `from`.
    WithdrawnBy,
    /// Change -> File: the change modifies that exact path.
    Touches,
    /// Change -> Agent: asserted origin actor (not authentication).
    AuthoredBy,
    /// Change -> WorkItem: asserted work item (Mill Board stays work authority).
    ForWorkItem,
    /// File -> Repository.
    FileOf,
    /// Component -> Repository.
    ComponentOf,
    /// Component -> File: the component owns that path.
    Owns,
    /// Component -> Component: a build-level dependency.
    UsesComponent,
    /// File -> Symbol: optional semantic enrichment.
    Defines,
    /// Test -> File | Symbol | Component.
    Covers,
    /// TransactionVersion -> Change.
    Includes,
    /// IntegrationGroup -> TransactionVersion.
    Groups,
    /// Evidence -> Change | TransactionVersion | IntegrationGroup | Test | WorkItem.
    Supports,
    /// Metric -> any node except Metric.
    Measures,
}

impl EdgeKind {
    /// Whether this kind may connect `from` to `to`.
    pub fn allows(self, from: NodeKind, to: NodeKind) -> bool {
        use NodeKind as N;
        match self {
            Self::RevisionOf => (from, to) == (N::Revision, N::Repository),
            Self::BasedOn => (from, to) == (N::Change, N::Revision),
            Self::DerivedFrom | Self::DependsOn(_) | Self::ReplacedBy => {
                (from, to) == (N::Change, N::Change)
            }
            Self::WithdrawnBy | Self::AuthoredBy => (from, to) == (N::Change, N::Agent),
            Self::Touches => (from, to) == (N::Change, N::File),
            Self::ForWorkItem => (from, to) == (N::Change, N::WorkItem),
            Self::FileOf => (from, to) == (N::File, N::Repository),
            Self::ComponentOf => (from, to) == (N::Component, N::Repository),
            Self::Owns => (from, to) == (N::Component, N::File),
            Self::UsesComponent => (from, to) == (N::Component, N::Component),
            Self::Defines => (from, to) == (N::File, N::Symbol),
            Self::Covers => from == N::Test && matches!(to, N::File | N::Symbol | N::Component),
            Self::Includes => (from, to) == (N::TransactionVersion, N::Change),
            Self::Groups => (from, to) == (N::IntegrationGroup, N::TransactionVersion),
            Self::Supports => {
                from == N::Evidence
                    && matches!(
                        to,
                        N::Change
                            | N::TransactionVersion
                            | N::IntegrationGroup
                            | N::Test
                            | N::WorkItem
                    )
            }
            Self::Measures => from == N::Metric && to != N::Metric,
        }
    }
}

impl fmt::Display for EdgeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DependsOn(DependencyKind::Required) => f.write_str("depends-on(required)"),
            Self::DependsOn(DependencyKind::Optional) => f.write_str("depends-on(optional)"),
            other => write!(f, "{other:?}"),
        }
    }
}

/// A typed, directed edge. Construct with [`Edge::new`], which checks the endpoints.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Edge {
    from: NodeId,
    kind: EdgeKind,
    to: NodeId,
}
impl Edge {
    pub fn new(from: NodeId, kind: EdgeKind, to: NodeId) -> Result<Self, SchemaError> {
        if !kind.allows(from.kind(), to.kind()) {
            return Err(SchemaError::InvalidEndpoints {
                kind,
                from: from.kind(),
                to: to.kind(),
            });
        }
        Ok(Self { from, kind, to })
    }
    /// For edges whose endpoint kinds the caller fixes by construction.
    pub(crate) fn trusted(from: NodeId, kind: EdgeKind, to: NodeId) -> Self {
        debug_assert!(kind.allows(from.kind(), to.kind()));
        Self { from, kind, to }
    }
    pub fn from(&self) -> &NodeId {
        &self.from
    }
    pub fn kind(&self) -> EdgeKind {
        self.kind
    }
    pub fn to(&self) -> &NodeId {
        &self.to
    }
}

/// How firmly an origin asserts an edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Basis {
    /// Bound into an immutable published identity (change or supersession record).
    Declared,
    /// Seen directly by an analyzer at a revision (for example a Cargo manifest).
    Observed,
    /// A hint derived by heuristics; never treat as verified.
    Inferred,
}
