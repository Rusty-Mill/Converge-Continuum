//! Incremental index: apply, replace and retract facts; bounded deterministic queries.

use crate::fact::{Assertion, Fact, FactKey};
use crate::schema::{Basis, Edge, EdgeKind, NodeId};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// Result of applying a fact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Applied {
    Added,
    /// The same key already asserted exactly this; nothing changed.
    Unchanged,
    /// An observation under the same key was replaced (its old edges invalidated).
    Replaced,
}

/// Which edges a query follows from a node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Outgoing,
    Incoming,
    Both,
}

/// One fact supporting an edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Origin<'a> {
    pub fact: &'a FactKey,
    pub basis: Basis,
    /// The revision the fact speaks for; `None` for supersession records.
    pub at: Option<&'a NodeId>,
}

/// Hard bounds on a traversal: nodes more than `max_depth` edges from the start, and
/// nodes beyond the first `max_nodes` (start included), are not reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TraversalLimits {
    pub max_depth: usize,
    pub max_nodes: usize,
}

/// A node reached by a traversal, with the edge that first reached it (its explanation).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reached {
    pub node: NodeId,
    pub depth: usize,
    pub via: Option<Edge>,
}

/// Breadth-first result in deterministic order. `truncated` is true exactly when a
/// limit stopped at least one matching, not yet reached node from being reached.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Traversal {
    pub reached: Vec<Reached>,
    pub truncated: bool,
}

/// The projection. Fact sets with distinct keys give equal graphs in any apply order;
/// for a repeated observation key, the last applied wins.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Graph {
    facts: BTreeMap<FactKey, Assertion>,
    nodes: BTreeMap<NodeId, BTreeSet<FactKey>>,
    edges: BTreeMap<Edge, BTreeMap<FactKey, Basis>>,
    outgoing: BTreeMap<NodeId, BTreeSet<Edge>>,
    incoming: BTreeMap<NodeId, BTreeSet<Edge>>,
}

impl Graph {
    pub fn new() -> Self {
        Self::default()
    }

    /// Cold rebuild: the graph of exactly these facts. A later fact replaces an
    /// earlier one with the same key, as [`Graph::apply`] does.
    pub fn rebuild(facts: impl IntoIterator<Item = Fact>) -> Self {
        let mut graph = Self::new();
        for fact in facts {
            graph.apply(&fact);
        }
        graph
    }

    /// Apply one fact. Immutable facts are idempotent; an observation replaces any
    /// earlier observation with the same `(source, subject)`.
    pub fn apply(&mut self, fact: &Fact) -> Applied {
        let key = fact.key();
        let assertion = fact.expand();
        let outcome = match self.facts.get(&key) {
            Some(existing) if *existing == assertion => return Applied::Unchanged,
            Some(_) => Applied::Replaced,
            None => Applied::Added,
        };
        self.retract(&key);
        self.insert(key, assertion);
        outcome
    }

    /// Remove everything one fact asserted; nodes and edges other facts still assert
    /// remain. Returns whether the fact was present.
    pub fn retract(&mut self, key: &FactKey) -> bool {
        let Some(assertion) = self.facts.remove(key) else {
            return false;
        };
        for (edge, _) in &assertion.edges {
            self.unlink(edge, key);
        }
        for node in nodes_of(&assertion) {
            release(&mut self.nodes, node, key);
        }
        true
    }

    fn insert(&mut self, key: FactKey, assertion: Assertion) {
        for node in nodes_of(&assertion) {
            self.nodes
                .entry(node.clone())
                .or_default()
                .insert(key.clone());
        }
        for (edge, basis) in &assertion.edges {
            self.edges
                .entry(edge.clone())
                .or_default()
                .insert(key.clone(), *basis);
            self.outgoing
                .entry(edge.from().clone())
                .or_default()
                .insert(edge.clone());
            self.incoming
                .entry(edge.to().clone())
                .or_default()
                .insert(edge.clone());
        }
        self.facts.insert(key, assertion);
    }

    fn unlink(&mut self, edge: &Edge, key: &FactKey) {
        let Some(origins) = self.edges.get_mut(edge) else {
            return;
        };
        origins.remove(key);
        if !origins.is_empty() {
            return;
        }
        self.edges.remove(edge);
        release(&mut self.outgoing, edge.from(), edge);
        release(&mut self.incoming, edge.to(), edge);
    }

    pub fn contains(&self, node: &NodeId) -> bool {
        self.nodes.contains_key(node)
    }
    pub fn contains_fact(&self, key: &FactKey) -> bool {
        self.facts.contains_key(key)
    }
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }
    pub fn edge_count(&self) -> usize {
        self.edges.len()
    }
    /// All nodes, sorted.
    pub fn nodes(&self) -> impl Iterator<Item = &NodeId> {
        self.nodes.keys()
    }
    /// All edges, sorted by (from, kind, to).
    pub fn edges(&self) -> impl Iterator<Item = &Edge> {
        self.edges.keys()
    }

    /// The facts supporting an edge, sorted by fact key; empty if the edge is absent.
    pub fn origins(&self, edge: &Edge) -> Vec<Origin<'_>> {
        self.edges
            .get(edge)
            .into_iter()
            .flatten()
            .map(|(fact, basis)| Origin {
                fact,
                basis: *basis,
                at: self.facts.get(fact).and_then(|a| a.at.as_ref()),
            })
            .collect()
    }

    /// Edges at `node` in `direction`, sorted (outgoing before incoming for `Both`).
    pub fn neighbors(&self, node: &NodeId, direction: Direction) -> Vec<&Edge> {
        let out = matches!(direction, Direction::Outgoing | Direction::Both);
        let inc = matches!(direction, Direction::Incoming | Direction::Both);
        let outgoing = out.then(|| self.outgoing.get(node)).flatten();
        let incoming = inc.then(|| self.incoming.get(node)).flatten();
        outgoing.into_iter().chain(incoming).flatten().collect()
    }

    /// Bounded breadth-first traversal from `start` along `kinds` (empty: all kinds).
    /// Order is fully determined by the graph: no hashing, no insertion order.
    pub fn traverse(
        &self,
        start: &NodeId,
        direction: Direction,
        kinds: &[EdgeKind],
        limits: TraversalLimits,
    ) -> Traversal {
        let mut result = Traversal::default();
        if !self.contains(start) {
            return result;
        }
        if limits.max_nodes == 0 {
            result.truncated = true;
            return result;
        }
        let mut seen = BTreeSet::from([start.clone()]);
        result.reached.push(Reached {
            node: start.clone(),
            depth: 0,
            via: None,
        });
        let mut next = 0;
        while let Some(current) = result.reached.get(next).cloned() {
            next += 1;
            for edge in self.neighbors(&current.node, direction) {
                if !kinds.is_empty() && !kinds.contains(&edge.kind()) {
                    continue;
                }
                let other = if edge.from() == &current.node {
                    edge.to()
                } else {
                    edge.from()
                };
                if seen.contains(other) {
                    continue;
                }
                if current.depth >= limits.max_depth || result.reached.len() >= limits.max_nodes {
                    result.truncated = true;
                    continue;
                }
                seen.insert(other.clone());
                result.reached.push(Reached {
                    node: other.clone(),
                    depth: current.depth + 1,
                    via: Some(edge.clone()),
                });
            }
        }
        result
    }
}

/// Deterministic text form for fixtures and diffs: nodes, then attributed edges.
impl fmt::Display for Graph {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for node in self.nodes.keys() {
            writeln!(f, "node {node}")?;
        }
        for (edge, origins) in &self.edges {
            write!(f, "edge {} -{}-> {}", edge.from(), edge.kind(), edge.to())?;
            for (fact, basis) in origins {
                write!(f, " [{basis:?} {fact}")?;
                if let Some(at) = self.facts.get(fact).and_then(|a| a.at.as_ref()) {
                    write!(f, " @ {at}")?;
                }
                write!(f, "]")?;
            }
            writeln!(f)?;
        }
        Ok(())
    }
}

fn nodes_of(assertion: &Assertion) -> impl Iterator<Item = &NodeId> {
    assertion
        .nodes
        .iter()
        .chain(assertion.edges.iter().flat_map(|(e, _)| [e.from(), e.to()]))
}

/// Remove `item` from `map[key]`, dropping the entry once empty.
fn release<K: Ord + Clone, V: Ord>(map: &mut BTreeMap<K, BTreeSet<V>>, key: &K, item: &V) {
    if let Some(set) = map.get_mut(key) {
        set.remove(item);
        if set.is_empty() {
            map.remove(key);
        }
    }
}
