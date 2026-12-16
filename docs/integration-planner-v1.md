# Integration planner, schema 1

Implementation contract for Mill Board #907. It applies the specification's
resolution pipeline up to the candidate (resolve the dependency closure, pin a
target revision, attempt exact application) to a set of eligible transaction
versions, and builds the integration groups of #987
([integration-group-v1.md](integration-group-v1.md)) from them. It amends no
approved decision. A plan is a scheduling recommendation and a readiness
report: it never grants permission to integrate.

Crate: `crates/continuum-planner`. It reads through `continuum-transaction`,
`continuum-closure`, `continuum-group`, `continuum-worktree`, `continuum-impact`
and `continuum-graph`, and writes nothing. It adds one read-only function to
`continuum-worktree`: `plan_candidate`, the half of `prepare` that plans the
candidate in memory without creating a worktree.

## Operation

`plan(auth, transactions, store, repo, repository, branch, eligible, graph)`
plans the exact `(TransactionId, Version)` pins in `eligible` for `branch` at
its current revision in `repo`. It needs `AssessIntegration` (and `ReadChanges`
for the transaction reads). Input order does not matter: pins are sorted by
transaction ID, and listing a transaction twice is `DuplicateTransaction`.

1. **Base.** The branch's current revision is the base of every proposal.
2. **Current versions.** Each pinned version is read. It is blocked when a newer
   version exists (`Superseded`), when it targets another repository or branch
   (`OtherTarget`), or another base (`StaleBase`).
3. **Carriers.** A change carried by two transactions blocks the one with the
   higher ID (`SharedChange`).
4. **Needs.** Each transaction's own closure is resolved at the base. Every
   member it does not carry, and every change its manifest `requires`, must be
   carried by another live transaction, which it then *needs*; otherwise it is
   `Missing`. A blocked version's changes count as carried by nobody, so its
   dependents report `Missing`. Closure failures block too
   (`ChangeCycle`, `Incompatible`). Then, until nothing changes, a transaction
   that needs a blocked one is `Upstream`.
5. **Groups.** Transactions connected by needs form one group, so a group is
   never split and never flattened into a change list. A group whose members
   touch no common path is `Compatible`. Otherwise it is `Ordered`, each member
   after those it needs and after every member carrying a change one of its
   changes depends on, optionally or not (inside the group an optional
   dependency orders the closure too), ties by transaction ID; when no such order exists the
   whole group is blocked (`TransactionCycle`: regroup the changes).
6. **Candidate.** `continuum_group::resolve` re-checks the group and its closure
   (a refusal blocks the group as `Group`), then `plan_candidate` computes the
   candidate tree. A change that does not apply on the base blocks the group
   (`Conflict`, `MissingObject`).

A failure that is not about one transaction (authorization, a store or Git read,
or the repository or transactions moving during planning) fails the whole plan
with `Error`; plan again.

## Plan

| Field | Content |
| --- | --- |
| `repository`, `branch`, `base` | the target, pinned |
| `proposals` | in recommended order, by lowest transaction ID |
| `blocked` | each version left out and its `Block`, by transaction ID |
| `contention` | pairs of proposals that interact |
| `unknowns` | what was not assessed |
| `truncated` | a graph limit hid further related changes |

A `Proposal` holds the `Group` (exact pins, combination, union of required
checks), the closure ID, the candidate order from `continuum_impact::order`
(each position with the dependencies that explain it, overlaps and deferred
optional dependencies) and the worktree adapter's `Candidate` (base, applied
order, tree).

Every proposal shares the base, so promoting any one of them moves the branch and
makes the rest stale: they must be redefined and planned again. `contention`
says where the interaction goes further:
- `Paths`: both candidates change these exact paths, from the manifests;
- `Related`: with a graph, `continuum_impact::related` relates a change of each,
  with the edges that explain it (shared component, ancestry, supersession and
  so on), at most four edges long, at most 256 related changes per change.

Without a graph and with more than one proposal, `unknowns` holds
`InteractionUnassessed`. With a graph, it holds the graph's own unknowns.

## Determinism

The plan is a function of the pinned versions, the stored changes, the
repository and the graph: every collection is ordered by identity, and the same
inputs in any order give an equal `Plan`.

## Not here

- Running validation (#909), evidence (#989), authorization (#988), promotion
  (#910).
- Choosing among alternative groupings, splitting a transaction or partial
  plans: the grouping is the connected components of needs.
- Pairwise conflict classification with dependency evidence (#902 needs Cargo
  snapshots per change); `Paths` and graph relations are hints, and combined
  validation stays required.

## Validation

`tests/planner.rs`, against real Git, the local change store and real
transactions:
- one scenario with an ordered dependent pair on one path, a compatible
  dependent pair, an independent change, a rival edit of the same path, a
  requirement nobody carries and a transaction needing the blocked one: the
  exact groups, combinations, orders and their explanations, pinned checks and
  versions, blocks, path contention and the unassessed unknown; no worktree and
  no ref written;
- reproducibility under reversed input and repetition;
- superseded and stale-base versions, a change carried twice, a candidate that
  does not apply, and two transactions that need each other on one path;
- an optional dependency between members ordering an `Ordered` group;
- graph evidence relating proposals by a shared component and a shared path;
- `AssessIntegration` required and duplicate pins refused.

`crates/continuum-worktree/tests/worktree.rs` checks that `plan_candidate`
writes nothing and equals the candidate `prepare` builds.
