//! Queries answered from the derived graph: downstream impact and related changes.

use crate::{Finding, Freshness, QueryError, Step, Unknown, revision_node};
use continuum_closure::Target;
use continuum_graph::{
    Basis, Direction, Edge, EdgeKind, FactKey, Graph, NodeId, NodeKind, Origin, TraversalLimits,
};
use continuum_kernel::{ChangeId, DependencyKind};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Downstream impact of one change at a target revision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Impact {
    pub change: ChangeId,
    pub target: NodeId,
    /// Touched files, their symbols, owning and dependent components, covering tests.
    pub interfaces: Vec<Finding>,
    /// Changes that declare a (transitive) dependency on `change`.
    pub dependents: Vec<Finding>,
    pub unknowns: Vec<Unknown>,
    /// A limit hid at least one further node.
    pub truncated: bool,
}

/// Why two changes are related. Relatedness is not a conflict classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Relation {
    SharedPath,
    SharedComponent,
    Ancestry,
    Dependency,
    Supersession,
}

/// One explained reason, as the edges that connect the two changes.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Reason {
    pub relation: Relation,
    pub via: Vec<Step>,
}

/// A related change and every reason found, sorted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Related {
    pub change: NodeId,
    pub reasons: Vec<Reason>,
}

/// Related changes, sorted by node identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Relatedness {
    pub change: ChangeId,
    pub target: NodeId,
    pub related: Vec<Related>,
    pub unknowns: Vec<Unknown>,
    /// More related changes exist than `max_nodes` allowed.
    pub truncated: bool,
}

/// One allowed move: from a node of `from` kind along `kind` in `direction`.
struct Rule {
    from: NodeKind,
    kind: EdgeKind,
    direction: Direction,
}
const fn rule(from: NodeKind, kind: EdgeKind, direction: Direction) -> Rule {
    Rule {
        from,
        kind,
        direction,
    }
}

const INTERFACES: &[Rule] = &[
    rule(NodeKind::Change, EdgeKind::Touches, Direction::Outgoing),
    rule(NodeKind::File, EdgeKind::Defines, Direction::Outgoing),
    rule(NodeKind::File, EdgeKind::Owns, Direction::Incoming),
    rule(
        NodeKind::Component,
        EdgeKind::UsesComponent,
        Direction::Incoming,
    ),
    rule(NodeKind::File, EdgeKind::Covers, Direction::Incoming),
    rule(NodeKind::Symbol, EdgeKind::Covers, Direction::Incoming),
    rule(NodeKind::Component, EdgeKind::Covers, Direction::Incoming),
];
const DEPENDENTS: &[Rule] = &[
    rule(
        NodeKind::Change,
        EdgeKind::DependsOn(DependencyKind::Required),
        Direction::Incoming,
    ),
    rule(
        NodeKind::Change,
        EdgeKind::DependsOn(DependencyKind::Optional),
        Direction::Incoming,
    ),
];

/// Downstream impact of `change`: what its paths reach and who depends on it.
/// Bounded by `limits` per walk; ordering is breadth-first by identity.
pub fn impact(
    graph: &Graph,
    target: &Target,
    change: &ChangeId,
    limits: TraversalLimits,
) -> Result<Impact, QueryError> {
    let at = revision_node(target)?;
    let start = NodeId::Change(change.clone());
    let mut result = Impact {
        change: change.clone(),
        target: at.clone(),
        interfaces: vec![],
        dependents: vec![],
        unknowns: vec![],
        truncated: false,
    };
    // Dependents are declared by other stored changes, so they are known even when
    // `change` itself has no fact; its own interfaces are not.
    let (interfaces, cut_a) = match graph.contains_fact(&FactKey::Change(change.clone())) {
        true => {
            same_repository(graph, &start, &at)?;
            walk(graph, &at, &start, INTERFACES, limits)
        }
        false => {
            result.unknowns.push(Unknown::NotInGraph(change.clone()));
            (vec![], false)
        }
    };
    let (dependents, cut_b) = walk(graph, &at, &start, DEPENDENTS, limits);
    for file in graph.neighbors(&start, Direction::Outgoing) {
        if file.kind() == EdgeKind::Touches {
            result.unknowns.extend(file_unknowns(graph, file.to()));
        }
    }
    for found in &dependents {
        result.unknowns.extend(unmaterialized(graph, &found.node));
    }
    result.unknowns.sort();
    result.unknowns.dedup();
    result.interfaces = interfaces;
    result.dependents = dependents;
    result.truncated = cut_a || cut_b;
    Ok(result)
}

/// Changes related to `change` by paths, components, ancestry, dependency or
/// supersession: at most `limits.max_nodes` changes (lowest identities first), each
/// with one reason per relation (the fewest edges, then lowest identities). A reason
/// longer than `limits.max_depth` edges is not reported.
pub fn related(
    graph: &Graph,
    target: &Target,
    change: &ChangeId,
    limits: TraversalLimits,
) -> Result<Relatedness, QueryError> {
    let at = revision_node(target)?;
    let start = NodeId::Change(change.clone());
    let materialized = graph.contains_fact(&FactKey::Change(change.clone()));
    if materialized {
        same_repository(graph, &start, &at)?;
    }
    let mut best: Best<'_> = BTreeMap::new();
    let mut too_deep: BTreeSet<(&NodeId, Relation)> = BTreeSet::new();
    let depth = limits.max_depth;
    let mut add = |other, relation, edges| {
        keep(
            &mut best,
            &mut too_deep,
            depth,
            &start,
            other,
            relation,
            edges,
        )
    };
    let mut touched: BTreeMap<&NodeId, &Edge> = BTreeMap::new();
    for edge in graph.neighbors(&start, Direction::Both) {
        let other = far(edge, &start);
        match edge.kind() {
            EdgeKind::DerivedFrom => add(other, Relation::Ancestry, vec![edge]),
            EdgeKind::DependsOn(_) => add(other, Relation::Dependency, vec![edge]),
            EdgeKind::ReplacedBy => add(other, Relation::Supersession, vec![edge]),
            EdgeKind::Touches => {
                touched.insert(other, edge);
            }
            _ => {}
        }
    }
    // The lowest touched file through which each owning component is reached.
    let mut components: BTreeMap<&NodeId, (&Edge, &Edge)> = BTreeMap::new();
    for (file, touches) in &touched {
        for (via, other) in sharers(graph, file) {
            add(other, Relation::SharedPath, vec![touches, via]);
        }
        for owns in incoming(graph, file, EdgeKind::Owns) {
            components.entry(owns.from()).or_insert((touches, owns));
        }
    }
    // Other files of the component: a file both touch is already a shared path.
    for (component, (touches, owns)) in &components {
        let owned = outgoing(graph, component, EdgeKind::Owns);
        for owned in owned.into_iter().filter(|o| !touched.contains_key(o.to())) {
            for (via, other) in sharers(graph, owned.to()) {
                add(
                    other,
                    Relation::SharedComponent,
                    vec![touches, owns, owned, via],
                );
            }
        }
    }
    // A depth-hidden reason truncates only when no shorter reason of its kind remains.
    let hidden = too_deep
        .iter()
        .any(|(other, relation)| !best.get(other).is_some_and(|r| r.contains_key(relation)));
    let truncated = hidden || best.len() > limits.max_nodes;
    let related: Vec<Related> = best
        .into_iter()
        .take(limits.max_nodes)
        .map(|(other, reasons)| Related {
            change: other.clone(),
            reasons: reasons
                .into_iter()
                .map(|(relation, edges)| Reason {
                    relation,
                    via: edges.into_iter().map(|e| step(graph, &at, e)).collect(),
                })
                .collect(),
        })
        .collect();
    let mut unknowns: Vec<Unknown> = related
        .iter()
        .flat_map(|r| unmaterialized(graph, &r.change))
        .collect();
    if !materialized {
        unknowns.push(Unknown::NotInGraph(change.clone()));
    }
    unknowns.sort();
    Ok(Relatedness {
        change: change.clone(),
        target: at,
        related,
        unknowns,
        truncated,
    })
}

type Best<'g> = BTreeMap<&'g NodeId, BTreeMap<Relation, Vec<&'g Edge>>>;

/// Record a reason for `other`, keeping the one with the fewest, then lowest, edges.
/// A reason longer than `depth` is not kept but noted in `too_deep`.
fn keep<'g>(
    best: &mut Best<'g>,
    too_deep: &mut BTreeSet<(&'g NodeId, Relation)>,
    depth: usize,
    start: &NodeId,
    other: &'g NodeId,
    relation: Relation,
    edges: Vec<&'g Edge>,
) {
    if other == start || other.kind() != NodeKind::Change {
        return;
    }
    if edges.len() > depth {
        too_deep.insert((other, relation));
        return;
    }
    let kept = best
        .entry(other)
        .or_default()
        .entry(relation)
        .or_insert_with(|| edges.clone());
    if (edges.len(), &edges) < (kept.len(), &*kept) {
        *kept = edges;
    }
}

/// A stored change must be based in the target's repository.
fn same_repository(graph: &Graph, start: &NodeId, at: &NodeId) -> Result<(), QueryError> {
    let based = outgoing(graph, start, EdgeKind::BasedOn);
    match based.iter().all(|e| e.to().repository() == at.repository()) {
        true => Ok(()),
        false => Err(QueryError::RepositoryMismatch),
    }
}

/// Breadth-first walk following only `rules`; returns findings with their paths.
fn walk(
    graph: &Graph,
    at: &NodeId,
    start: &NodeId,
    rules: &[Rule],
    limits: TraversalLimits,
) -> (Vec<Finding>, bool) {
    let mut seen = BTreeSet::from([start.clone()]);
    let mut queue = VecDeque::from([(start.clone(), Vec::<Step>::new())]);
    let mut found = Vec::new();
    let mut truncated = false;
    while let Some((node, path)) = queue.pop_front() {
        for edge in moves(graph, &node, rules) {
            let next = far(edge, &node);
            if seen.contains(next) {
                continue;
            }
            if path.len() >= limits.max_depth || found.len() >= limits.max_nodes {
                truncated = true;
                continue;
            }
            seen.insert(next.clone());
            let mut extended = path.clone();
            extended.push(step(graph, at, edge));
            found.push(Finding {
                node: next.clone(),
                path: extended.clone(),
            });
            queue.push_back((next.clone(), extended));
        }
    }
    (found, truncated)
}

/// Edges at `node` that some rule allows, in the graph's deterministic order.
fn moves<'g>(graph: &'g Graph, node: &NodeId, rules: &[Rule]) -> Vec<&'g Edge> {
    graph
        .neighbors(node, Direction::Both)
        .into_iter()
        .filter(|edge| {
            rules.iter().any(|r| {
                r.from == node.kind()
                    && r.kind == edge.kind()
                    && match r.direction {
                        Direction::Outgoing => edge.from() == node,
                        Direction::Incoming => edge.to() == node,
                        Direction::Both => true,
                    }
            })
        })
        .collect()
}

/// Annotate an edge with its freshness at `at` and the strongest basis among the
/// origins that give that freshness, so basis and freshness describe the same support.
fn step(graph: &Graph, at: &NodeId, edge: &Edge) -> Step {
    let origins = graph.origins(edge);
    let freshness_of = |o: &Origin<'_>| match (o.basis, o.at) {
        (Basis::Declared, _) => Freshness::Declared,
        (_, Some(r)) if r == at => Freshness::Current,
        (_, Some(r)) => Freshness::Stale(r.clone()),
        (_, None) => Freshness::Declared,
    };
    let best = origins
        .iter()
        .map(|o| (freshness_of(o), o.basis))
        // `Freshness` orders declared < current < stale; `Basis` strongest first.
        .min();
    // Every graph edge has at least one origin, so `best` is always `Some`.
    let (freshness, basis) = best.unwrap_or((Freshness::Declared, Basis::Declared));
    Step {
        edge: edge.clone(),
        basis,
        freshness,
    }
}

fn far<'a>(edge: &'a Edge, near: &NodeId) -> &'a NodeId {
    if edge.from() == near {
        edge.to()
    } else {
        edge.from()
    }
}

fn incoming<'g>(graph: &'g Graph, node: &NodeId, kind: EdgeKind) -> Vec<&'g Edge> {
    let edges = graph.neighbors(node, Direction::Incoming);
    edges.into_iter().filter(|e| e.kind() == kind).collect()
}

fn outgoing<'g>(graph: &'g Graph, node: &NodeId, kind: EdgeKind) -> Vec<&'g Edge> {
    let edges = graph.neighbors(node, Direction::Outgoing);
    edges.into_iter().filter(|e| e.kind() == kind).collect()
}

/// Changes touching `file`, with the edge that says so.
fn sharers<'g>(graph: &'g Graph, file: &NodeId) -> Vec<(&'g Edge, &'g NodeId)> {
    incoming(graph, file, EdgeKind::Touches)
        .into_iter()
        .map(|e| (e, e.from()))
        .collect()
}

/// Unowned and uncovered status of one touched file.
fn file_unknowns(graph: &Graph, file: &NodeId) -> Vec<Unknown> {
    let owners: Vec<&NodeId> = incoming(graph, file, EdgeKind::Owns)
        .into_iter()
        .map(Edge::from)
        .collect();
    let symbols: Vec<&NodeId> = outgoing(graph, file, EdgeKind::Defines)
        .into_iter()
        .map(Edge::to)
        .collect();
    let covered = std::iter::once(file)
        .chain(symbols)
        .chain(owners.iter().copied())
        .any(|n| !incoming(graph, n, EdgeKind::Covers).is_empty());
    let mut unknowns = Vec::new();
    if owners.is_empty() {
        unknowns.push(Unknown::Unowned(file.clone()));
    }
    if !covered {
        unknowns.push(Unknown::Uncovered(file.clone()));
    }
    unknowns
}

/// A change node that only some edge references.
fn unmaterialized(graph: &Graph, node: &NodeId) -> Option<Unknown> {
    let NodeId::Change(id) = node else {
        return None;
    };
    (!graph.contains_fact(&FactKey::Change(id.clone())))
        .then(|| Unknown::Unmaterialized(node.clone()))
}
