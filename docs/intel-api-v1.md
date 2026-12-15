# Read-only Change Intelligence API, schema 1

Implementation contract for Mill Board #904 (`crates/continuum-intel`). The
agent-facing service over the #903 queries (`continuum-impact`). It is a typed
Rust API; transports such as MCP are thin adapters over it and add no semantics.

## Snapshot

An `Intelligence` reads one immutable snapshot: a `Graph` (#900), the `Closure`
(#984) it is read against, and a caller-assigned `Snapshot(u64)` generation.
Every `Answer` names the snapshot, the closure id and the exact target revision
node that every `Freshness` value is relative to. Nothing here writes, resolves,
promotes or authorizes; an order is a recommendation only.

## Requests

| Request | Source | Items |
| --- | --- | --- |
| `Impact(change)` | graph | `Interface`, then `Dependent` findings with paths |
| `Related(change)` | graph | `Related` changes with their shortest reasons |
| `Dependencies(change)` | closure | `Upstream` members, then `Deferred` optionals |
| `Order` | closure | `Step`s, then `Overlap` hints, then `Deferred` |
| `Provenance(edge)` | graph | `Evidence`: fact key, basis, observed revision |
| `Conflicts(change?)` | assessment | `Pair`s of members, all or those involving `change` |

Every graph item carries the path that explains it, each step with its `Basis`
(declared, observed, inferred) and `Freshness` (declared, current, stale at a
named revision). What a query cannot determine is listed in `unknowns`, never
guessed.

## Conflict assessments

"Why do two changes conflict" is answered from a #902 `Assessment`
(`continuum-conflict`, `docs/conflict-classification-v1.md`), bound with
`Intelligence::with_assessment`. Binding is refused as `AssessmentMismatch`
unless the assessment resolved to exactly this closure (same closure id and
target), has one participant per member, and classifies every member pair
once. An `Unresolved` assessment never binds: its closure did not resolve, so it
cannot describe this one; report its `DependencyConflict` from the assessment
itself.

- `Conflicts(None)` lists every classified pair; `Conflicts(Some(c))` those
  involving `c` (`NotAMember` otherwise). Each `Pair` keeps its relation
  (concurrent, or ordered with dependency and dependent), classes and findings.
  `Intelligence::participant` gives each side's evidence revisions and `Gap`.
- Without an assessment, `Conflicts` has no items and reports
  `InteractionUnassessed`. With one, `Order` drops `InteractionUnassessed`,
  since every pair is classified.
- A pair is withheld if either change belongs to a repository outside the scope.
- Every `Answer` names the bound assessment's id, or none. No class is a
  verdict: `Independent` never proves semantic compatibility.


## Scope

Authentication is out of scope: the host authenticates the caller and passes
the `Scope`, a set of repository keys it may read. Build it with
`Scope::granted(&auth)` from the caller's `continuum_ports::AuthContext`
(its `ReadIntelligence` grants); `Intelligence` also serves the
`IntelligencePort` contract this way (see [ports-v1.md](ports-v1.md)).

- The target repository must be in scope, or the query is `Unauthorized`.
  Scope is checked again on every page, so narrowing it stops a resumed query.
- A node's repository is its own key; a change's is the base revision it is
  projected `BasedOn`. Nodes with no repository (symbols, tests, unprojected
  changes) are visible.
- An origin (fact) is visible when both endpoints of its edge are visible, its
  fact key's subject (an observation's subject, a change fact's change) is
  visible, and it speaks for a visible revision, or for none (declared facts). An edge is visible
  when at least one of its origins is.
- An item is withheld if a node it names is hidden, or an edge on its explanation
  path is. Each step's `basis` and `freshness` are recomputed from visible origins
  only, so no step names another repository's revision.
- `Unowned` and `Uncovered` are judged by visible ownership and coverage edges, so
  coverage known only from another repository leaves the gap reported.
- A queried change based in an out-of-scope repository reads exactly like a change
  the graph does not hold (`NotInGraph`), so the API is no existence oracle.
- A deferred dependency "stored for another repository" is withheld unless the
  graph names that repository and the scope allows it.
- Unknowns naming hidden nodes are withheld; `Provenance` of a hidden edge
  returns nothing.
- `withheld` is a flag, not a count, so hidden data is not measured. Hidden items
  are never paged and not counted in `total`.

## Budgets and pagination

`Budget::new(depth, nodes, page)` bounds path length, nodes visited and items per
page; it is `InvalidBudget` past `MAX_DEPTH` (16), `MAX_NODES` (4096) or
`MAX_PAGE` (256), or for an empty page. Depth and nodes may be zero; the answer
may then be `partial`.

What the budget bounds: graph traversals (`Impact` runs two walks, interfaces
and dependents, each up to `nodes`), path length, and items per page. Evidence
per step is capped at `MAX_EVIDENCE` (16), with `truncated` set when more exists.
What it does not bound: closure queries (`Dependencies`, `Order`, including
`Overlap` path lists and `after` lists), which are bounded by the closure and
manifest limits (`MAX_ITEMS`) instead; and `unknowns`, which are not paged and are
repeated on every page. Every page recomputes the whole answer over the
immutable snapshot.

`partial` is true when a traversal limit hid a result or anything was withheld.
A page holds at most `page` items in the order of the whole answer; `total` is
the visible item count across pages and `next` is a `Cursor` for the rest.
Concatenating pages gives exactly the one-page answer.

A cursor keeps its request, budget and offset and is bound to its snapshot:
`resume` on an `Intelligence` with another snapshot is `StaleCursor`, and the
caller restarts the query. Each page recomputes the answer over the immutable
snapshot, which keeps cursors stateless at the cost of repeating bounded work.

## MCP adapter

`crates/continuum-intel-mcp` serves the API as MCP tools on Rusty Mill's
`rusty_mcp_server` (a git dependency pinned to one `rusty_mill` commit; it and
its seven first-party crates bring no serde and no async runtime). `server(Host)`
builds the server over a `Host` (graph, closure, snapshot, scope, and an
optional conflict assessment); serve it with
`rusty_mcp_server::serve_stdio`. There is no binary yet: no persisted graph to
load exists until projection is wired (#985).

| Tool | Request | Arguments |
| --- | --- | --- |
| `change_impact` | `Impact` | `change`, `depth`, `nodes`, `page` or `cursor` |
| `related_changes` | `Related` | `change`, `depth`, `nodes`, `page` or `cursor` |
| `change_dependencies` | `Dependencies` | `change`, `page` or `cursor` |
| `integration_order` | `Order` | `page` or `cursor` |
| `change_conflicts` | `Conflicts` | optional `change`, `page` or `cursor` |

All tools are annotated read-only, idempotent and closed-world. Omitted limits
default to depth 8, nodes 1024, page 50. Ids are canonical text
(`cc-change:v1:sha256:<hex>`, graph node and fact keys as in `graph-v1.md`).
`structuredContent` holds `snapshot`, `closure`, `assessment` (id, detector,
version and method, or null), `revision`, `total`, `partial`, `withheld`, `next`,
`items` and `unknowns`; the text content is the same JSON.

A `change_conflicts` item is a `pair`: `first`, `second`, `relation`
(`"concurrent"` or `{"ordered": {dependency, dependent}}`), `classes`
(`independent`, `structural_dependency`, `structural`, `semantic_risk`,
`unknown`), `findings` (`overlapping_path` with `identical`, `nested_path`,
`shared_component` with each side's status) and `evidence.first`/`second`: the
change, the base and result revisions its dependency evidence was read at (or
null) and its `gap` (`no_evidence`, `unattributed_paths` or null).

Provenance is inline: every explanation step carries `evidence` (at most 16, with
`evidence_truncated`), the facts asserting its edge with basis and revision (`Intelligence::evidence`, scoped like
everything else). `Provenance(edge)` stays in the typed API only, since an agent
would need graph node identities it cannot yet parse.

`next` is a text cursor `c1.<snapshot>.<tool>.<depth>.<nodes>.<page>.<offset>[.<change>]`.
It is not a capability: a forged or edited cursor is re-validated, is refused for
another tool, and is `stale_cursor` for another snapshot. A cursor is used alone.

Failures are tool results with `isError` and `structuredContent.error`, so an
agent can read and react to them: `invalid_arguments` (unknown or ill-typed
argument, malformed id or cursor), `invalid_budget` (a limit past its cap, from
arguments or a cursor), `unauthorized`, `stale_cursor`, `assessment_mismatch` or `query_refused`.

## Errors

`Unauthorized`, `InvalidBudget`, `StaleCursor`, `AssessmentMismatch`, or
`Query(QueryError)` passed
through from #903 (`NotAMember`, `InvalidTarget`, `RepositoryMismatch`). No error
changes anything.
