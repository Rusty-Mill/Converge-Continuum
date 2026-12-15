# Graph projection, schema 1

Implementation contract for Mill Board #900 (`crates/continuum-graph`). The
graph is a **derived, disposable projection**: it is never source authority
(Git), transaction or integration authority (M3), or work authority (Mill
Board). It is a deterministic function of the facts applied to it and can always
be thrown away and rebuilt from them.

## Inputs (facts)

| Fact | Key | Mutability | Edges it asserts |
| --- | --- | --- | --- |
| Published change | its `cc-change` ID | immutable | `BasedOn`, `RevisionOf`, `DerivedFrom`, `DependsOn(required/optional)`, `Touches`, `FileOf`, `AuthoredBy`, `ForWorkItem` |
| Supersession record | its `cc-supersession` ID | immutable | `ReplacedBy`, or `WithdrawnBy` (to the record's actor) |
| Observation | `(source, subject)` | replaceable | any kind that is not identity-bound, each marked `Observed` or `Inferred` |

Every edge records which facts assert it, with a basis: `Declared` (bound into an
immutable identity), `Observed` or `Inferred`. Observations cannot claim
`Declared`, and cannot assert the identity-bound kinds (`BasedOn`, `DerivedFrom`,
`DependsOn`, `ReplacedBy`, `WithdrawnBy`, `Touches`, `AuthoredBy`, `ForWorkItem`),
so no analyzer can alter ancestry, dependencies, paths or provenance. An edge's revision is that of its asserting fact: the change's base
revision, or the revision an observation was made at; supersession records have
none.

An observation is a source's **complete current statement** about one subject.
Applying a new observation under the same key replaces the old one, which is how
analyzer output is invalidated. Retracting a fact removes only what it alone
asserted: a node or edge stays while any other fact still asserts it.

## Nodes and edges

Node kinds: Repository, Revision, Change, TransactionVersion, IntegrationGroup,
Component, File, Symbol, Test, Agent, WorkItem, Evidence, Metric.
TransactionVersion and IntegrationGroup are opaque keys naming authoritative M3
records; the graph never mints or interprets those identities. `EdgeKind::allows`
fixes which node kinds each edge kind may connect, and `Edge::new` refuses others.
Repository-scoped endpoints (Repository, Revision, Component, File) must name the
same repository, except `UsesComponent`, which may cross repositories. An
observation's subject must be in the repository of the revision it was made at.

References are projected even when their target has no fact yet (for example an
optional dependency on an unpublished change): the node exists while the edge
does. Dependency *resolution* is #984 and is not a graph query.

## Guarantees

- **Rebuild equivalence.** Applying a set of facts with distinct keys in any
  order, or rebuilding cold, yields an equal graph and an identical text dump.
  Retracting a fact yields the graph rebuilt without it. Two observations with
  the same key are versions of one statement: the last applied wins.
- **Optional enrichment.** Observations are never needed by the core: retracting
  all of them yields exactly the graph of the immutable facts alone.
- **Deterministic, bounded traversal.** Breadth-first, ordered by node and edge
  identity (no hashing, no insertion order), with hard depth and node limits;
  `truncated` is true exactly when a limit kept a matching node from being
  reached, and each reached node carries the
  edge that first reached it as its explanation.

## Open, deliberately not chosen here

- Persistence and checkpoints. The card names #985 (journal and projection
  store), which is still parked; the project owner chose on 2026-12-15 to ship the pure
  projection first. Feeding it from the journal waits for #985.
- Port contracts (#913) for exposing queries to agents (#904).
- Analyzer identity and version beyond the `source` key; #901 may refine this.

## Text dump

`Graph`'s `Display` is the fixture format: one `node` line per node, then one
`edge` line per edge with each origin as `[basis fact @ revision]`. Text keys
are quoted and escaped, so distinct nodes never print alike.
