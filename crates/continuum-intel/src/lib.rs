//! Read-only Change Intelligence service for agents: scoped, budgeted, paginated.
//!
//! Wraps the `continuum-impact` queries over one immutable snapshot (a graph and the
//! closure it is read against). Every answer names its snapshot, closure and exact
//! target revision; nothing here writes, resolves or authorizes. Authentication is
//! out of scope: the caller supplies an already-decided [`Scope`]. See
//! `docs/intel-api-v1.md`.
#![forbid(unsafe_code)]

use continuum_closure::{Closure, ClosureId, Deferred};
use continuum_graph::{Basis, Edge, EdgeKind, FactKey, Graph, NodeId, TraversalLimits};
use continuum_impact::{Finding, OrderStep, Overlap, QueryError, Related, Step, Unknown};
use continuum_kernel::ChangeId;
use std::collections::BTreeSet;
use std::fmt;

/// Hard cap on explanation path length.
pub const MAX_DEPTH: usize = 16;
/// Hard cap on nodes one traversal may visit.
pub const MAX_NODES: usize = 4096;
/// Hard cap on items per page.
pub const MAX_PAGE: usize = 256;

/// Failures. None of them changes anything.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IntelError {
    /// The caller's scope does not include the repository asked about.
    Unauthorized,
    /// A budget is zero where it must not be, or exceeds a hard cap.
    InvalidBudget,
    /// The cursor was issued for another snapshot; restart the query.
    StaleCursor,
    /// The underlying #903 query refused.
    Query(QueryError),
}
impl fmt::Display for IntelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unauthorized => f.write_str("intel: repository not in scope"),
            Self::InvalidBudget => f.write_str("intel: invalid budget"),
            Self::StaleCursor => f.write_str("intel: cursor is for another snapshot"),
            Self::Query(e) => write!(f, "intel: {e}"),
        }
    }
}
impl std::error::Error for IntelError {}
impl From<QueryError> for IntelError {
    fn from(e: QueryError) -> Self {
        Self::Query(e)
    }
}

/// The repositories a caller may read. Decided by the caller's host, not here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scope {
    repositories: BTreeSet<String>,
}
impl Scope {
    /// A scope over exactly these repository keys.
    pub fn new(repositories: impl IntoIterator<Item = String>) -> Self {
        Self {
            repositories: repositories.into_iter().collect(),
        }
    }
    fn allows(&self, repository: &str) -> bool {
        self.repositories.contains(repository)
    }
}

/// Validated cost bounds for one query: path depth, nodes visited, items per page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    depth: usize,
    nodes: usize,
    page: usize,
}
impl Budget {
    /// Validate against the hard caps; `page` must be at least 1.
    pub fn new(depth: usize, nodes: usize, page: usize) -> Result<Self, IntelError> {
        let valid = depth <= MAX_DEPTH && nodes <= MAX_NODES && (1..=MAX_PAGE).contains(&page);
        match valid {
            true => Ok(Self { depth, nodes, page }),
            false => Err(IntelError::InvalidBudget),
        }
    }
    /// Maximum explanation path length.
    pub fn depth(self) -> usize {
        self.depth
    }
    /// Maximum nodes one traversal may visit.
    pub fn nodes(self) -> usize {
        self.nodes
    }
    /// Maximum items per page.
    pub fn page(self) -> usize {
        self.page
    }
    fn limits(self) -> TraversalLimits {
        TraversalLimits {
            max_depth: self.depth,
            max_nodes: self.nodes,
        }
    }
}

/// Caller-assigned generation of the graph and closure; cursors are bound to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Snapshot(pub u64);

/// A read-only question.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    Impact(ChangeId),
    Related(ChangeId),
    Dependencies(ChangeId),
    Order,
    /// Which facts assert this edge, with basis and revision.
    Provenance(Edge),
}

/// One fact supporting an edge, owned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Evidence {
    pub fact: FactKey,
    pub basis: Basis,
    pub at: Option<NodeId>,
}

/// One answer item. Graph items carry their explanation paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    Interface(Finding),
    Dependent(Finding),
    Related(Related),
    Upstream(ChangeId),
    Deferred(Deferred),
    Step(OrderStep),
    Overlap(Overlap),
    Evidence(Evidence),
}

/// Where to resume a query; valid only for its snapshot.
///
/// Its parts are public so a transport can carry it as text. A rebuilt cursor
/// grants nothing: `resume` checks its snapshot and the caller's scope again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cursor {
    snapshot: Snapshot,
    request: Request,
    budget: Budget,
    offset: usize,
}
impl Cursor {
    /// Rebuild a cursor a transport carried.
    pub fn new(snapshot: Snapshot, request: Request, budget: Budget, offset: usize) -> Self {
        Self {
            snapshot,
            request,
            budget,
            offset,
        }
    }
    /// The snapshot the cursor was issued for.
    pub fn snapshot(&self) -> Snapshot {
        self.snapshot
    }
    /// The query being paged.
    pub fn request(&self) -> &Request {
        &self.request
    }
    /// The budget of the query being paged.
    pub fn budget(&self) -> Budget {
        self.budget
    }
    /// Index of the first item of the next page.
    pub fn offset(&self) -> usize {
        self.offset
    }
}

/// One page of an answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    pub snapshot: Snapshot,
    pub closure: ClosureId,
    /// The exact target revision every freshness value is relative to.
    pub revision: NodeId,
    pub items: Vec<Item>,
    /// Items in the whole answer, across pages.
    pub total: usize,
    pub next: Option<Cursor>,
    /// A budget limit hid results, or items outside the caller's scope were withheld.
    pub partial: bool,
    /// Items and unknowns withheld because they name a repository outside the scope.
    pub withheld: usize,
    pub unknowns: Vec<Unknown>,
}

/// A read-only view over one snapshot.
pub struct Intelligence<'a> {
    graph: &'a Graph,
    closure: &'a Closure,
    snapshot: Snapshot,
}

impl<'a> Intelligence<'a> {
    /// A view over `graph` read against `closure`, labelled `snapshot`.
    pub fn new(graph: &'a Graph, closure: &'a Closure, snapshot: Snapshot) -> Self {
        Self {
            graph,
            closure,
            snapshot,
        }
    }

    /// First page of `request`.
    pub fn query(
        &self,
        scope: &Scope,
        request: Request,
        budget: Budget,
    ) -> Result<Answer, IntelError> {
        self.page(
            scope,
            Cursor {
                snapshot: self.snapshot,
                request,
                budget,
                offset: 0,
            },
        )
    }

    /// The page `cursor` points at. Scope is checked again on every page.
    pub fn resume(&self, scope: &Scope, cursor: &Cursor) -> Result<Answer, IntelError> {
        if cursor.snapshot != self.snapshot {
            return Err(IntelError::StaleCursor);
        }
        self.page(scope, cursor.clone())
    }

    /// The facts asserting `edge` that the scope may see: the provenance of one
    /// explanation step, unpaged (an edge has few origins).
    pub fn evidence(&self, scope: &Scope, edge: &Edge) -> Result<Vec<Evidence>, IntelError> {
        if !scope.allows(&self.closure.target().repository) {
            return Err(IntelError::Unauthorized);
        }
        Ok(self
            .graph
            .origins(edge)
            .into_iter()
            .filter(|o| o.at.is_none_or(|n| self.node_visible(scope, n)))
            .map(|o| Evidence {
                fact: o.fact.clone(),
                basis: o.basis,
                at: o.at.cloned(),
            })
            .collect())
    }

    fn page(&self, scope: &Scope, cursor: Cursor) -> Result<Answer, IntelError> {
        let target = self.closure.target();
        if !scope.allows(&target.repository) {
            return Err(IntelError::Unauthorized);
        }
        let full = self.answer(&cursor.request, cursor.budget)?;
        let (items, withheld): (Vec<Item>, Vec<Item>) = full
            .items
            .into_iter()
            .partition(|item| self.visible(scope, item));
        let unknowns: Vec<Unknown> = full
            .unknowns
            .iter()
            .filter(|u| self.unknown_visible(scope, u))
            .cloned()
            .collect();
        let hidden = withheld.len() + (full.unknowns.len() - unknowns.len());
        let total = items.len();
        let end = cursor.offset.saturating_add(cursor.budget.page).min(total);
        let next = (end < total).then(|| Cursor {
            offset: end,
            ..cursor.clone()
        });
        Ok(Answer {
            snapshot: self.snapshot,
            closure: self.closure.id().clone(),
            revision: full.revision,
            items: items
                .into_iter()
                .skip(cursor.offset)
                .take(cursor.budget.page)
                .collect(),
            total,
            next,
            partial: full.truncated || hidden > 0,
            withheld: hidden,
            unknowns,
        })
    }

    fn answer(&self, request: &Request, budget: Budget) -> Result<Full, IntelError> {
        let target = self.closure.target();
        let revision = NodeId::Revision {
            repository: continuum_graph::Key::new(target.repository.clone())
                .map_err(|_| QueryError::InvalidTarget)?,
            commit: target.revision.clone(),
        };
        let mut full = Full {
            revision,
            items: vec![],
            truncated: false,
            unknowns: vec![],
        };
        match request {
            Request::Impact(change) => {
                let out = continuum_impact::impact(self.graph, target, change, budget.limits())?;
                full.items
                    .extend(out.interfaces.into_iter().map(Item::Interface));
                full.items
                    .extend(out.dependents.into_iter().map(Item::Dependent));
                full.truncated = out.truncated;
                full.unknowns = out.unknowns;
            }
            Request::Related(change) => {
                let out = continuum_impact::related(self.graph, target, change, budget.limits())?;
                full.items
                    .extend(out.related.into_iter().map(Item::Related));
                full.truncated = out.truncated;
                full.unknowns = out.unknowns;
            }
            Request::Dependencies(change) => {
                let out = continuum_impact::dependencies(self.closure, change)?;
                full.items
                    .extend(out.upstream.into_iter().map(Item::Upstream));
                full.items
                    .extend(out.deferred.into_iter().map(Item::Deferred));
            }
            Request::Order => {
                let out = continuum_impact::order(self.closure);
                full.items.extend(out.steps.into_iter().map(Item::Step));
                full.items
                    .extend(out.overlaps.into_iter().map(Item::Overlap));
                full.items
                    .extend(out.deferred.into_iter().map(Item::Deferred));
                full.unknowns = out.unknowns;
            }
            Request::Provenance(edge) => {
                let origins = self.graph.origins(edge);
                full.items.extend(origins.into_iter().map(|o| {
                    Item::Evidence(Evidence {
                        fact: o.fact.clone(),
                        basis: o.basis,
                        at: o.at.cloned(),
                    })
                }));
            }
        }
        Ok(full)
    }

    /// Whether every node an item names, explanation paths included, is in scope.
    fn visible(&self, scope: &Scope, item: &Item) -> bool {
        let steps = |path: &[Step]| path.iter().all(|s| self.edge_visible(scope, &s.edge));
        match item {
            Item::Interface(f) | Item::Dependent(f) => {
                self.node_visible(scope, &f.node) && steps(&f.path)
            }
            Item::Related(r) => {
                self.node_visible(scope, &r.change) && r.reasons.iter().all(|x| steps(&x.via))
            }
            Item::Evidence(e) => e.at.as_ref().is_none_or(|n| self.node_visible(scope, n)),
            Item::Upstream(_) | Item::Deferred(_) | Item::Step(_) | Item::Overlap(_) => true,
        }
    }

    fn edge_visible(&self, scope: &Scope, edge: &Edge) -> bool {
        self.node_visible(scope, edge.from()) && self.node_visible(scope, edge.to())
    }

    /// Nodes with no known repository (symbols, tests, unstored changes) are visible.
    fn node_visible(&self, scope: &Scope, node: &NodeId) -> bool {
        self.repository_of(node)
            .is_none_or(|repository| scope.allows(&repository))
    }

    fn unknown_visible(&self, scope: &Scope, unknown: &Unknown) -> bool {
        match unknown {
            Unknown::Unowned(n) | Unknown::Uncovered(n) | Unknown::Unmaterialized(n) => {
                self.node_visible(scope, n)
            }
            Unknown::NotInGraph(_) | Unknown::InteractionUnassessed => true,
        }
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
            .neighbors(node, continuum_graph::Direction::Outgoing)
            .into_iter()
            .find(|e| e.kind() == EdgeKind::BasedOn)
            .and_then(|e| e.to().repository())
            .map(|k| k.as_str().to_owned())
    }
}

/// An unpaginated answer.
struct Full {
    revision: NodeId,
    items: Vec<Item>,
    truncated: bool,
    unknowns: Vec<Unknown>,
}
