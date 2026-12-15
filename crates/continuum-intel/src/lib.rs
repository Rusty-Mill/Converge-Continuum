//! Read-only Change Intelligence service for agents: scoped, budgeted, paginated.
//!
//! Wraps the `continuum-impact` queries over one immutable snapshot (a graph and the
//! closure it is read against). Every answer names its snapshot, closure and exact
//! target revision; nothing here writes, resolves or authorizes. A #902 conflict
//! [`Assessment`] of the same closure may be bound to answer why two changes
//! conflict. Authentication is
//! out of scope: the caller supplies an already-decided [`Scope`], usually
//! [`Scope::granted`] from an authenticated `AuthContext`. `Intelligence` also
//! implements `continuum_ports::IntelligencePort`. See `docs/intel-api-v1.md`.
#![forbid(unsafe_code)]

mod port;
mod view;

use continuum_closure::{Closure, ClosureId, Deferred};
use continuum_conflict::{Assessment, AssessmentId, Outcome, Pair, Participant};
use continuum_graph::{Basis, Edge, FactKey, Graph, NodeId, TraversalLimits};
use continuum_impact::{Finding, OrderStep, Overlap, QueryError, Related, Unknown};
use continuum_kernel::ChangeId;
use std::collections::BTreeSet;
use std::fmt;
use view::View;

/// Hard cap on explanation path length.
pub const MAX_DEPTH: usize = 16;
/// Hard cap on nodes one traversal may visit.
pub const MAX_NODES: usize = 4096;
/// Hard cap on items per page.
pub const MAX_PAGE: usize = 256;
/// Hard cap on evidence entries returned for one explanation step.
pub const MAX_EVIDENCE: usize = 16;

/// Failures. None of them changes anything.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IntelError {
    /// The caller's scope does not include the repository asked about.
    Unauthorized,
    /// A budget is zero where it must not be, or exceeds a hard cap.
    InvalidBudget,
    /// The cursor was issued for another snapshot; restart the query.
    StaleCursor,
    /// The conflict assessment is not of this closure, or does not classify
    /// every pair of its members.
    AssessmentMismatch,
    /// The underlying #903 query refused.
    Query(QueryError),
}
impl fmt::Display for IntelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unauthorized => f.write_str("intel: repository not in scope"),
            Self::InvalidBudget => f.write_str("intel: invalid budget"),
            Self::StaleCursor => f.write_str("intel: cursor is for another snapshot"),
            Self::AssessmentMismatch => {
                f.write_str("intel: assessment does not cover this closure")
            }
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
    /// The repositories `auth` holds `ReadIntelligence` on: the scope a port caller gets.
    pub fn granted(auth: &continuum_ports::AuthContext) -> Self {
        let repositories = auth.repositories(continuum_ports::Permission::ReadIntelligence);
        Self::new(repositories.map(|r| r.as_str().to_owned()))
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
    /// Interfaces a change reaches and changes depending on it (graph).
    Impact(ChangeId),
    /// Changes related to a change, with shortest reasons (graph).
    Related(ChangeId),
    /// Closure members a change depends on, and deferred optionals (closure).
    Dependencies(ChangeId),
    /// The candidate integration order of the closure.
    Order,
    /// Which facts assert this edge, with basis and revision.
    Provenance(Edge),
    /// Classified member pairs from the bound assessment: all of them, or those
    /// involving one change.
    Conflicts(Option<ChangeId>),
}

/// One fact supporting an edge, owned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Evidence {
    /// The fact asserting the edge.
    pub fact: FactKey,
    /// How firmly it asserts it.
    pub basis: Basis,
    /// The revision it speaks for; `None` for supersession records.
    pub at: Option<NodeId>,
}

/// The visible evidence for one explanation step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepEvidence {
    /// At most [`MAX_EVIDENCE`] entries, in fact order.
    pub evidence: Vec<Evidence>,
    /// More visible evidence exists than was returned.
    pub truncated: bool,
}

/// One answer item. Graph items carry their explanation paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    /// A file, symbol, component or test an impact query reached.
    Interface(Finding),
    /// A change declaring a (transitive) dependency on the queried change.
    Dependent(Finding),
    /// A related change with its reasons.
    Related(Related),
    /// A closure member the queried change depends on.
    Upstream(ChangeId),
    /// An optional dependency left out of the closure.
    Deferred(Deferred),
    /// One position of the candidate integration order.
    Step(OrderStep),
    /// Two members modifying the same paths: a hint, not a conflict verdict.
    Overlap(Overlap),
    /// One fact supporting the queried edge.
    Evidence(Evidence),
    /// A classified pair; its participants' evidence is [`Intelligence::participant`].
    Pair(Pair),
}

/// Where to resume a query; valid only for its snapshot.
///
/// Its parts are readable and it can be rebuilt, so a transport can carry it as text. A rebuilt cursor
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
    /// The snapshot answered from.
    pub snapshot: Snapshot,
    /// The closure the answer is read against.
    pub closure: ClosureId,
    /// The bound conflict assessment, if any; its detector is on the assessment.
    pub assessment: Option<AssessmentId>,
    /// The exact target revision every freshness value is relative to.
    pub revision: NodeId,
    /// This page's items, in the order of the whole answer.
    pub items: Vec<Item>,
    /// Items in the whole answer, across pages.
    pub total: usize,
    /// Where the next page starts; `None` on the last page.
    pub next: Option<Cursor>,
    /// A budget limit hid results, or items outside the caller's scope were withheld.
    pub partial: bool,
    /// Something was withheld because it names, or rests only on, a repository
    /// outside the scope. A flag, not a count, so hidden data is not measured.
    pub withheld: bool,
    /// What could not be determined, repeated on every page.
    pub unknowns: Vec<Unknown>,
}

/// A read-only view over one snapshot.
pub struct Intelligence<'a> {
    graph: &'a Graph,
    closure: &'a Closure,
    snapshot: Snapshot,
    assessment: Option<&'a Assessment>,
}

impl<'a> Intelligence<'a> {
    /// A view over `graph` read against `closure`, labelled `snapshot`.
    pub fn new(graph: &'a Graph, closure: &'a Closure, snapshot: Snapshot) -> Self {
        Self {
            graph,
            closure,
            snapshot,
            assessment: None,
        }
    }

    /// Bind a conflict assessment. Refused unless it resolved to exactly this
    /// closure and classifies every pair of its members, so its pairs can stand
    /// in for `InteractionUnassessed`.
    pub fn with_assessment(self, assessment: &'a Assessment) -> Result<Self, IntelError> {
        if !covers(self.closure, assessment) {
            return Err(IntelError::AssessmentMismatch);
        }
        Ok(Self {
            assessment: Some(assessment),
            ..self
        })
    }

    /// The bound assessment, if any.
    pub fn assessment(&self) -> Option<&'a Assessment> {
        self.assessment
    }

    /// A member's evidence provenance and gap in the bound assessment.
    pub fn participant(&self, change: &ChangeId) -> Option<&'a Participant> {
        let (participants, _) = resolved(self.assessment?)?;
        participants.iter().find(|p| &p.change == change)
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
    /// explanation step. Empty when either endpoint is outside the scope.
    pub fn evidence(&self, scope: &Scope, edge: &Edge) -> Result<StepEvidence, IntelError> {
        let at = self.revision()?;
        if !scope.allows(&self.closure.target().repository) {
            return Err(IntelError::Unauthorized);
        }
        let mut evidence = self.view(scope, &at).evidence(edge);
        let truncated = evidence.len() > MAX_EVIDENCE;
        evidence.truncate(MAX_EVIDENCE);
        Ok(StepEvidence {
            evidence,
            truncated,
        })
    }

    fn view<'v>(&'v self, scope: &'v Scope, at: &'v NodeId) -> View<'v> {
        View {
            graph: self.graph,
            scope,
            at,
        }
    }

    fn revision(&self) -> Result<NodeId, IntelError> {
        let target = self.closure.target();
        let repository = continuum_graph::Key::new(target.repository.clone())
            .map_err(|_| QueryError::InvalidTarget)?;
        Ok(NodeId::Revision {
            repository,
            commit: target.revision.clone(),
        })
    }

    fn page(&self, scope: &Scope, cursor: Cursor) -> Result<Answer, IntelError> {
        if !scope.allows(&self.closure.target().repository) {
            return Err(IntelError::Unauthorized);
        }
        let revision = self.revision()?;
        let view = self.view(scope, &revision);
        let full = self.answer(&view, &cursor.request, cursor.budget)?;
        let shown = full.items.len();
        let items: Vec<Item> = full
            .items
            .into_iter()
            .filter_map(|i| view.item(i))
            .collect();
        let unknowns: Vec<Unknown> = full
            .unknowns
            .iter()
            .filter(|u| view.unknown(u))
            .cloned()
            .collect();
        let withheld = full.hidden || items.len() < shown || unknowns.len() < full.unknowns.len();
        let total = items.len();
        let end = cursor.offset.saturating_add(cursor.budget.page).min(total);
        let next = (end < total).then(|| Cursor {
            offset: end,
            ..cursor.clone()
        });
        Ok(Answer {
            snapshot: self.snapshot,
            closure: self.closure.id().clone(),
            assessment: self.assessment.map(|a| a.id().clone()),
            items: items
                .into_iter()
                .skip(cursor.offset)
                .take(cursor.budget.page)
                .collect(),
            revision,
            total,
            next,
            partial: full.truncated || withheld,
            withheld,
            unknowns,
        })
    }

    fn answer(
        &self,
        view: &View<'_>,
        request: &Request,
        budget: Budget,
    ) -> Result<Full, IntelError> {
        let target = self.closure.target();
        let mut full = Full::default();
        match request {
            Request::Impact(change) | Request::Related(change)
                if !view.node(&NodeId::Change(change.clone())) =>
            {
                // A change stored for a repository outside the scope reads exactly
                // like one the graph does not hold.
                full.unknowns.push(Unknown::NotInGraph(change.clone()));
            }
            Request::Impact(change) => {
                let out = continuum_impact::impact(self.graph, target, change, budget.limits())?;
                full.items
                    .extend(out.interfaces.into_iter().map(Item::Interface));
                full.items
                    .extend(out.dependents.into_iter().map(Item::Dependent));
                full.truncated = out.truncated;
                // Ownership and coverage gaps are judged again by what the scope sees.
                full.unknowns = out
                    .unknowns
                    .into_iter()
                    .filter(|u| !matches!(u, Unknown::Unowned(_) | Unknown::Uncovered(_)))
                    .chain(view.file_unknowns(&NodeId::Change(change.clone())))
                    .collect();
                full.unknowns.sort();
                full.unknowns.dedup();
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
                if self.assessment.is_some() {
                    full.unknowns
                        .retain(|u| *u != Unknown::InteractionUnassessed);
                }
            }
            Request::Conflicts(change) => self.conflicts(change.as_ref(), &mut full)?,
            Request::Provenance(edge) => {
                let all = self.graph.origins(edge).len();
                let visible = view.evidence(edge);
                // Hidden origins are not items to filter later: mark them here.
                full.hidden = visible.len() < all;
                full.items.extend(visible.into_iter().map(Item::Evidence));
            }
        }
        Ok(full)
    }
}

impl Intelligence<'_> {
    /// Pairs of the bound assessment, optionally those involving `change`.
    /// Without an assessment the interaction is reported unassessed.
    fn conflicts(&self, change: Option<&ChangeId>, full: &mut Full) -> Result<(), IntelError> {
        if let Some(c) = change
            && !self.closure.members().iter().any(|m| m.id() == c)
        {
            return Err(QueryError::NotAMember(c.clone()).into());
        }
        let Some((_, pairs)) = self.assessment.and_then(resolved) else {
            full.unknowns.push(Unknown::InteractionUnassessed);
            return Ok(());
        };
        let involves = |p: &&Pair| change.is_none_or(|c| &p.first == c || &p.second == c);
        full.items
            .extend(pairs.iter().filter(involves).cloned().map(Item::Pair));
        Ok(())
    }
}

fn resolved(assessment: &Assessment) -> Option<(&[Participant], &[Pair])> {
    match assessment.outcome() {
        Outcome::Resolved {
            participants,
            pairs,
            ..
        } => Some((participants, pairs)),
        Outcome::Unresolved(_) => None,
    }
}

/// Whether `assessment` resolved to `closure` and classifies each member pair once.
fn covers(closure: &Closure, assessment: &Assessment) -> bool {
    let Outcome::Resolved {
        closure: id,
        participants,
        pairs,
    } = assessment.outcome()
    else {
        return false;
    };
    let members: BTreeSet<&ChangeId> = closure.members().iter().map(|m| m.id()).collect();
    let assessed: BTreeSet<&ChangeId> = participants.iter().map(|p| &p.change).collect();
    let classified: BTreeSet<(&ChangeId, &ChangeId)> =
        pairs.iter().map(|p| (&p.first, &p.second)).collect();
    let n = members.len();
    id == closure.id()
        && assessment.target() == closure.target()
        && assessed == members
        && participants.len() == n
        && classified.len() == pairs.len()
        && pairs.len() == n * n.saturating_sub(1) / 2
        && pairs.iter().all(|p| {
            p.first < p.second && members.contains(&p.first) && members.contains(&p.second)
        })
}

/// An unpaginated answer.
#[derive(Default)]
struct Full {
    items: Vec<Item>,
    /// Something was hidden before it became an item.
    hidden: bool,
    truncated: bool,
    unknowns: Vec<Unknown>,
}
