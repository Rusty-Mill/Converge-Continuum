//! Inputs to the projection and how each expands to typed, attributed edges.

use crate::schema::{Basis, Edge, EdgeKind, Key, NodeId, SchemaError};
use continuum_kernel::{
    ChangeId, Disposition, GitObjectId, MAX_ITEMS, PublishedChange, SupersessionId,
    SupersessionRecord,
};
use std::fmt;

/// One input the graph is a function of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fact {
    /// An immutable published change: base, ancestry, dependencies, paths, provenance.
    Change(PublishedChange),
    /// An immutable replacement or withdrawal record.
    Supersession(SupersessionRecord),
    /// A replaceable analyzer or system observation (components, symbols, tests,
    /// transactions, groups, evidence, metrics). Optional: the core never needs one.
    Observation(Observation),
}

/// Identity of a fact in the index. Applying a fact under an existing key replaces it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum FactKey {
    Change(ChangeId),
    Supersession(SupersessionId),
    /// One `source` (analyzer or system) states everything it knows about `subject`.
    Observation {
        source: Key,
        subject: NodeId,
    },
}

/// An edge an observation asserts, with how firmly.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ObservedEdge {
    pub edge: Edge,
    pub basis: Basis,
}

/// A source's complete current statement about one subject, observed at a revision.
/// Re-observing the same `(source, subject)` replaces the previous statement, which is
/// how enrichment is invalidated without touching declared facts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Observation {
    source: Key,
    subject: NodeId,
    at: NodeId,
    edges: Vec<ObservedEdge>,
}
impl Observation {
    /// Validate and canonicalize (sort) the edges. `Declared` is reserved for
    /// identity-bound facts, and each edge may be stated once.
    pub fn new(
        source: Key,
        subject: NodeId,
        repository: Key,
        commit: GitObjectId,
        mut edges: Vec<ObservedEdge>,
    ) -> Result<Self, SchemaError> {
        if edges.len() > MAX_ITEMS {
            return Err(SchemaError::LimitExceeded);
        }
        if edges.iter().any(|e| e.basis == Basis::Declared) {
            return Err(SchemaError::DeclaredObservation);
        }
        if let Some(e) = edges.iter().find(|e| e.edge.kind().is_identity_bound()) {
            return Err(SchemaError::ReservedKind(e.edge.kind()));
        }
        if subject.repository().is_some_and(|r| *r != repository) {
            return Err(SchemaError::CrossRepository);
        }
        edges.sort();
        if edges.windows(2).any(|w| w[0].edge == w[1].edge) {
            return Err(SchemaError::Duplicate);
        }
        Ok(Self {
            source,
            subject,
            at: NodeId::Revision { repository, commit },
            edges,
        })
    }
    pub fn source(&self) -> &Key {
        &self.source
    }
    pub fn subject(&self) -> &NodeId {
        &self.subject
    }
    /// The revision node this observation was made at.
    pub fn at(&self) -> &NodeId {
        &self.at
    }
    pub fn edges(&self) -> &[ObservedEdge] {
        &self.edges
    }
}

/// What one fact contributes: the nodes it names and its attributed edges.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Assertion {
    pub(crate) at: Option<NodeId>,
    pub(crate) nodes: Vec<NodeId>,
    pub(crate) edges: Vec<(Edge, Basis)>,
}

impl Fact {
    pub fn key(&self) -> FactKey {
        match self {
            Self::Change(change) => FactKey::Change(change.id().clone()),
            Self::Supersession(record) => FactKey::Supersession(record.id().clone()),
            Self::Observation(o) => FactKey::Observation {
                source: o.source.clone(),
                subject: o.subject.clone(),
            },
        }
    }

    pub(crate) fn expand(&self) -> Assertion {
        match self {
            Self::Change(change) => expand_change(change),
            Self::Supersession(record) => expand_record(record),
            Self::Observation(o) => Assertion {
                at: Some(o.at.clone()),
                nodes: vec![o.subject.clone()],
                edges: o.edges.iter().map(|e| (e.edge.clone(), e.basis)).collect(),
            },
        }
    }
}

fn expand_change(change: &PublishedChange) -> Assertion {
    let manifest = change.manifest();
    let base = manifest.base();
    let repository = Key::kernel(&base.repository);
    let repo_node = NodeId::Repository(repository.clone());
    let revision = NodeId::Revision {
        repository: repository.clone(),
        commit: base.revision.clone(),
    };
    let node = NodeId::Change(change.id().clone());
    let declared =
        |from: &NodeId, kind, to: NodeId| (Edge::trusted(from.clone(), kind, to), Basis::Declared);

    let mut edges = vec![
        declared(&node, EdgeKind::BasedOn, revision.clone()),
        declared(&revision, EdgeKind::RevisionOf, repo_node.clone()),
        declared(
            &node,
            EdgeKind::AuthoredBy,
            NodeId::Agent(Key::kernel(&manifest.provenance().actor)),
        ),
    ];
    for parent in manifest.parents() {
        edges.push(declared(
            &node,
            EdgeKind::DerivedFrom,
            NodeId::Change(parent.clone()),
        ));
    }
    for dependency in manifest.dependencies() {
        let to = NodeId::Change(dependency.change.clone());
        edges.push(declared(&node, EdgeKind::DependsOn(dependency.kind), to));
    }
    for item in &manifest.provenance().work_items {
        edges.push(declared(
            &node,
            EdgeKind::ForWorkItem,
            NodeId::WorkItem(Key::kernel(item)),
        ));
    }
    for modification in manifest.modifications() {
        let file = NodeId::File {
            repository: repository.clone(),
            path: modification.path.clone(),
        };
        edges.push(declared(&file, EdgeKind::FileOf, repo_node.clone()));
        edges.push(declared(&node, EdgeKind::Touches, file));
    }
    Assertion {
        at: Some(revision),
        nodes: vec![node],
        edges,
    }
}

fn expand_record(record: &SupersessionRecord) -> Assertion {
    let predecessor = NodeId::Change(record.predecessor().clone());
    let edge = match record.disposition() {
        Disposition::Replaced(by) => Edge::trusted(
            predecessor.clone(),
            EdgeKind::ReplacedBy,
            NodeId::Change(by.clone()),
        ),
        Disposition::Withdrawn => Edge::trusted(
            predecessor.clone(),
            EdgeKind::WithdrawnBy,
            NodeId::Agent(Key::kernel(&record.provenance().actor)),
        ),
    };
    Assertion {
        at: None,
        nodes: vec![predecessor],
        edges: vec![(edge, Basis::Declared)],
    }
}

impl fmt::Display for FactKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Change(id) => write!(f, "{id}"),
            Self::Supersession(id) => write!(f, "{id}"),
            Self::Observation { source, subject } => {
                write!(f, "observation:{source}/{subject}")
            }
        }
    }
}
