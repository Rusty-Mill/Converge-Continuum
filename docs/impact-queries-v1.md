# Impact and integration-order queries, schema 1

Implementation contract for Mill Board #903 (`crates/continuum-impact`). Pure,
read-only queries over two inputs with different authority:

| Input | Authority | Used for |
| --- | --- | --- |
| `continuum_closure::Closure` (#984) | Authoritative resolved dependency set for a target revision | `dependencies`, `order` |
| `continuum_graph::Graph` (#900) | Derived, disposable projection | `impact`, `related` |

Bounded graph traversal never stands in for dependency resolution: dependency
answers come only from a closure. No answer authorizes promotion or integration.

## Queries

- **`dependencies(closure, change)`**: the members `change` transitively depends
  on (required, or optional and present), in closure order, plus the deferred
  optional dependencies of `change` and its upstream with their observed
  availability. A non-member is `QueryError::NotAMember`.
- **`order(closure)`**: the candidate integration order, which is the closure's
  own dependency order. Each step lists the direct member dependencies that
  justify its position. `overlaps` lists member pairs modifying the same exact
  paths, from the manifests: a hint, never a conflict verdict.
- **`impact(graph, target, change, limits)`**: breadth-first, along directed rules
  only: touched files, their defined symbols, owning components, components that
  use those (transitively), and tests covering any of them (`interfaces`), plus
  changes declaring a transitive dependency on `change` (`dependents`). Other
  changes' files are never reached. For a change with no fact of its own (for
  example an unstored dependency), interfaces are unknown (`NotInGraph`), but
  dependents declared by stored changes are still reported.
- **`related(graph, target, change, limits)`**: changes related by a shared path,
  a shared component (another file the same component owns, not one both
  touch), ancestry, declared dependency or supersession. Each related change gets
  one reason per relation: the witness with the fewest, then lowest, edges.

Graph queries on a stored change based in another repository than the target
fail with `QueryError::RepositoryMismatch`.

## Explanations, freshness and unknowns

Every graph answer carries its path as `Step`s: the edge, its freshness against
the target revision, and the strongest basis (`Declared` < `Observed` <
`Inferred`) among the origins giving that freshness, so both describe the same
support. Freshness is the best available: `Declared` (bound into an immutable
identity), then `Current` (observed at the target revision), then
`Stale(revision)` (observed only elsewhere; the lowest such revision by
identity, since the graph holds no commit dates).

`Unknown`s are reported, never guessed: `NotInGraph` (the queried change has no
fact), `Unowned` and `Uncovered` (a touched file with no owning-component
observation, or no test observed covering it, its symbols or its owners),
`Unmaterialized` (a change only referenced, such as an unstored optional
dependency) and `InteractionUnassessed` (see below). Missing enrichment yields
unknowns, never errors.

## Determinism and bounds

Order follows node and edge identity (no hashing, no insertion order), so equal
fact sets and closures give equal answers in any apply order.
In `impact`, `limits.max_depth` bounds path length and `limits.max_nodes` bounds
findings per walk, not counting the start (unlike `Graph::traverse`, which counts
it). In `related`, `max_depth` drops reasons longer than that many edges (reasons are
at most four edges), and `max_nodes` bounds related changes, lowest identities
first. `truncated` is true exactly when a
limit hid a further match.

## Open, deliberately not chosen here

- **Conflict classification (#902)** is not yet on main. Pairwise interaction of
  closure members is reported as `InteractionUnassessed` and overlaps stay
  hints. Joining #902's pair assessments (keyed by `(first, second)` change IDs)
  is a follow-up.
- Whether a stale observation should fail a query, and any ranking or scoring of
  impact, need a decision; this schema only reports.
- Persistence of answers as evidence belongs with the event history (#985).
