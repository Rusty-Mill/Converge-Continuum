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

Every graph item carries the path that explains it, each step with its `Basis`
(declared, observed, inferred) and `Freshness` (declared, current, stale at a
named revision). What a query cannot determine is listed in `unknowns`, never
guessed. Member interaction stays `InteractionUnassessed` until #902 conflict
classification is joined in, so "why do two changes conflict" is not answered
yet.

## Scope

Authentication is out of scope (#913 is parked): the host authenticates the
caller and passes the `Scope`, a set of repository keys it may read.

- The target repository must be in scope, or the query is `Unauthorized`.
  Scope is checked again on every page, so narrowing it stops a resumed query.
- An item is withheld if any node it names, or any node on its explanation
  path, belongs to a repository outside the scope. A node's repository is its own
  key; a change's is the base revision it is projected `BasedOn`. Nodes with no
  repository (symbols, tests, unprojected changes) are visible.
- Unknowns naming out-of-scope nodes are withheld the same way.
- `withheld` counts what was hidden. Hidden items are never paged and not
  counted in `total`.

## Budgets and pagination

`Budget::new(depth, nodes, page)` bounds path length, nodes visited and items per
page; it is `InvalidBudget` past `MAX_DEPTH` (16), `MAX_NODES` (4096) or
`MAX_PAGE` (256), or for an empty page. Depth and nodes may be zero: the answer
is then `partial`.

`partial` is true when a traversal limit hid a result or anything was withheld.
A page holds at most `page` items in the order of the whole answer; `total` is
the visible item count across pages and `next` is a `Cursor` for the rest.
Concatenating pages gives exactly the one-page answer.

A cursor keeps its request, budget and offset and is bound to its snapshot:
`resume` on an `Intelligence` with another snapshot is `StaleCursor`, and the
caller restarts the query. Each page recomputes the answer over the immutable
snapshot, which keeps cursors stateless at the cost of repeating bounded work.

## Errors

`Unauthorized`, `InvalidBudget`, `StaleCursor`, or `Query(QueryError)` passed
through from #903 (`NotAMember`, `InvalidTarget`, `RepositoryMismatch`). No error
changes anything.
