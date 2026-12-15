//! What one caller's scope may see of the graph. Every rule that keeps another
//! repository's data out of an answer lives here.

use crate::{Evidence, Item, Scope};
use continuum_closure::{Availability, Incompatibility};
use continuum_graph::{Basis, Direction, Edge, EdgeKind, FactKey, Graph, NodeId, Origin};
use continuum_impact::{Finding, Freshness, Related, Step, Unknown};
use continuum_kernel::ChangeId;

/// The graph as `scope` sees it, read against the target revision `at`.
pub(crate) struct View<'a> {
    pub graph: &'a Graph,
    pub scope: &'a Scope,
    pub at: &'a NodeId,
}

impl View<'_> {
    /// Nodes with no known repository (symbols, tests, unstored changes) are visible.
    pub fn node(&self, node: &NodeId) -> bool {
        self.repository_of(node)
            .is_none_or(|repository| self.scope.allows(&repository))
    }

    /// The origins of `edge` the scope may see: none if either endpoint is hidden,
    /// otherwise those whose fact subject is visible and that speak for a visible
    /// revision (or for none).
    pub fn origins(&self, edge: &Edge) -> Vec<Origin<'_>> {
        if !(self.node(edge.from()) && self.node(edge.to())) {
            return vec![];
        }
        self.graph
            .origins(edge)
            .into_iter()
            .filter(|o| o.at.is_none_or(|n| self.node(n)) && self.fact(o.fact))
            .collect()
    }

    /// A fact key names its subject: hidden if that subject is.
    fn fact(&self, key: &FactKey) -> bool {
        match key {
            FactKey::Change(id) => self.node(&NodeId::Change(id.clone())),
            FactKey::Observation { subject, .. } => self.node(subject),
            // A record's edges join changes, which `origins` already checks.
            FactKey::Supersession(_) => true,
        }
    }

    /// The step with basis and freshness recomputed from visible origins only;
    /// `None` when no visible origin asserts the edge.
    fn step(&self, step: &Step) -> Option<Step> {
        let (freshness, basis) = self
            .origins(&step.edge)
            .iter()
            .map(|o| (self.freshness(o), o.basis))
            // `Freshness` orders declared < current < stale; `Basis` strongest first.
            .min()?;
        Some(Step {
            edge: step.edge.clone(),
            basis,
            freshness,
        })
    }

    fn freshness(&self, origin: &Origin<'_>) -> Freshness {
        match (origin.basis, origin.at) {
            (Basis::Declared, _) | (_, None) => Freshness::Declared,
            (_, Some(r)) if r == self.at => Freshness::Current,
            (_, Some(r)) => Freshness::Stale(r.clone()),
        }
    }

    fn path(&self, path: &[Step]) -> Option<Vec<Step>> {
        path.iter().map(|s| self.step(s)).collect()
    }

    fn finding(&self, f: Finding) -> Option<Finding> {
        if !self.node(&f.node) {
            return None;
        }
        let path = self.path(&f.path)?;
        Some(Finding { path, ..f })
    }

    fn related(&self, r: Related) -> Option<Related> {
        if !self.node(&r.change) {
            return None;
        }
        let mut reasons = Vec::with_capacity(r.reasons.len());
        for mut reason in r.reasons {
            reason.via = self.path(&reason.via)?;
            reasons.push(reason);
        }
        Some(Related { reasons, ..r })
    }

    /// The item as the scope may see it, or `None` if it must be withheld.
    pub fn item(&self, item: Item) -> Option<Item> {
        match item {
            Item::Interface(f) => self.finding(f).map(Item::Interface),
            Item::Dependent(f) => self.finding(f).map(Item::Dependent),
            Item::Related(r) => self.related(r).map(Item::Related),
            Item::Evidence(e) => {
                e.at.as_ref()
                    .is_none_or(|n| self.node(n))
                    .then_some(Item::Evidence(e))
            }
            Item::Deferred(d) => self.deferred_visible(&d).then_some(Item::Deferred(d)),
            Item::Pair(p) => {
                let visible = |c: &ChangeId| self.node(&NodeId::Change(c.clone()));
                (visible(&p.first) && visible(&p.second)).then_some(Item::Pair(p))
            }
            // Closure members are based in the target repository, which is in scope.
            Item::Upstream(_) | Item::Step(_) | Item::Overlap(_) => Some(item),
        }
    }

    /// "Stored for another repository" names that repository's data: shown only
    /// when the graph says which repository it is and the scope allows it.
    fn deferred_visible(&self, d: &continuum_closure::Deferred) -> bool {
        let node = NodeId::Change(d.optional.clone());
        let elsewhere = d.availability == Availability::Incompatible(Incompatibility::Repository);
        self.node(&node) && (!elsewhere || self.repository_of(&node).is_some())
    }

    /// Whether an unknown names only visible nodes.
    pub fn unknown(&self, unknown: &Unknown) -> bool {
        match unknown {
            Unknown::Unowned(n) | Unknown::Uncovered(n) | Unknown::Unmaterialized(n) => {
                self.node(n)
            }
            Unknown::NotInGraph(_) | Unknown::InteractionUnassessed => true,
        }
    }

    /// Visible evidence for an edge.
    pub fn evidence(&self, edge: &Edge) -> Vec<Evidence> {
        self.origins(edge)
            .into_iter()
            .map(|o| Evidence {
                fact: o.fact.clone(),
                basis: o.basis,
                at: o.at.cloned(),
            })
            .collect()
    }

    /// `Unowned` and `Uncovered` for each file `change` touches, judged only by
    /// edges the scope can see, so hidden ownership or coverage hides no gap.
    pub fn file_unknowns(&self, change: &NodeId) -> Vec<Unknown> {
        let mut unknowns = vec![];
        for file in self.adjacent(change, EdgeKind::Touches, Direction::Outgoing) {
            let owners = self.adjacent(file, EdgeKind::Owns, Direction::Incoming);
            let symbols = self.adjacent(file, EdgeKind::Defines, Direction::Outgoing);
            let covered = std::iter::once(file)
                .chain(symbols)
                .chain(owners.iter().copied())
                .any(|n| {
                    !self
                        .adjacent(n, EdgeKind::Covers, Direction::Incoming)
                        .is_empty()
                });
            if owners.is_empty() {
                unknowns.push(Unknown::Unowned(file.clone()));
            }
            if !covered {
                unknowns.push(Unknown::Uncovered(file.clone()));
            }
        }
        unknowns
    }

    /// Far ends of visible `kind` edges at `node`.
    fn adjacent<'g>(
        &'g self,
        node: &NodeId,
        kind: EdgeKind,
        direction: Direction,
    ) -> Vec<&'g NodeId> {
        self.graph
            .neighbors(node, direction)
            .into_iter()
            .filter(|e| e.kind() == kind && !self.origins(e).is_empty())
            .map(|e| if e.from() == node { e.to() } else { e.from() })
            .collect()
    }

    /// The repository a node belongs to: its own key, or a stored change's base.
    fn repository_of(&self, node: &NodeId) -> Option<String> {
        if let Some(key) = node.repository() {
            return Some(key.as_str().to_owned());
        }
        let NodeId::Change(id) = node else {
            return None;
        };
        if !self.graph.contains_fact(&FactKey::Change(id.clone())) {
            return None;
        }
        self.graph
            .neighbors(node, Direction::Outgoing)
            .into_iter()
            .find(|e| e.kind() == EdgeKind::BasedOn)
            .and_then(|e| e.to().repository())
            .map(|k| k.as_str().to_owned())
    }
}
