# Dependency closure, schema 1

Implementation contract for Mill Board #984. It applies the specification's
"Dependencies on unintegrated changes" recommendation (a published change may
depend on a published but unintegrated change; the orchestrator materializes the
dependency closure and preserves evidence of the exact resolved set) and the
conflict-resolution pipeline's first step, "resolve dependency closure and pin a
target authoritative revision". It does not amend an approved decision.

## Scope

`continuum-closure` is a pure in-process library over the `ChangeStore` port
([change-store-v1.md](change-store-v1.md)). It only reads (`get`); it never
publishes, repairs or rewrites. Out of scope: applicability of the closure to the
target tree and structural conflicts (change application), transaction and
integration-group records, promotion, persistence of closure records (the event
history, #985) and the derived graph (#900). Ancestry (`parents`) and supersession
([lineage-v1.md](lineage-v1.md)) are never consulted.

## Operation

`resolve(store, target, roots)` returns a `Closure` or a `ClosureError`.

- `Target` is the opaque repository key and the pinned authoritative revision.
- `roots` are the requested change IDs: nonempty, no duplicates, sorted on use.
- Required dependencies are followed transitively. Integration status is not
  consulted, so unintegrated changes resolve like any other.
- Members are the roots plus that required closure, each exactly as stored,
  re-verified by the store on this read.
- Order: every member after each of its dependencies that is a member (required or
  optional), ties broken by change ID bytes. The order is a function of the set.
- `deferred` lists optional dependencies whose target is not a member, each with
  the `Availability` observed in the store: `Available`, `Absent`,
  `Incompatible(reason)` or `Corrupt`. Optional references are resolved and
  classified this way, but never added. Availability is reported, not bound into
  the closure identity: the set does not depend on it. A corrupt optional target is
  a status, not a failure, and is left as found; an I/O failure still fails.

The closure is pinned by exact IDs. A superseded change stays in the closure;
choosing a replacement is a new resolution over new roots, never a silent
substitution. Resolving the same roots for the same target over stores holding
the same changes always yields an equal `Closure` and identity.

## Failures

Nothing is written on any path. The traversal frontier is processed lowest change
ID first, so the reported failure is a function of the stored changes and the
roots, not of request order.

| Error | Meaning |
| --- | --- |
| `NoRoots`, `DuplicateRoot` | Invalid request |
| `UnknownRoot` | A root is not stored |
| `MissingRequired { change, missing }` | A required dependency is not stored |
| `Store(Corrupt)` and other `Store(..)` | Read failed; corrupt objects are left as found |
| `Substituted { requested, returned }` | The port answered one ID with another change |
| `Incompatible { change, reason }` | Member's repository or Git object format differs from the target |
| `Cycle(ids)` | Members that cannot be ordered: on a cycle or depending on one |
| `LimitExceeded` | More than 65,536 roots or members |

Cycles: a change ID hashes its declared dependency IDs, and the store requires
dependencies to be stored first, so a cycle cannot be built from honest content
addressing. The ordering step still detects and reports one (covered by unit tests
over a fabricated graph) instead of assuming it away, and never breaks it.

Compatibility here is structural only: same repository key and same Git object
format. A member's base revision may differ from the target; whether its file
transitions apply there is the change-application step's job.

## Policy choices made and left open

The specification lists "dependency declaration policy and whether change cycles
can be resolved automatically" as an open decision. This slice:

- **Optional dependencies do not pull a change in.** They only order members that
  are present for another reason and are otherwise reported as `deferred` with
  their availability. Open: whether an available optional dependency should join
  the closure, and whether a deferred optional (above all an absent, incompatible
  or corrupt one) needs review or should block.
- **Cycles are rejected, never resolved.** Regrouping changes before publication
  is the specification's remedy; any automatic resolution needs a decision.
- **Missing required dependencies fail the whole resolution.** There is no partial
  closure. Open: whether a policy may waive one.

## Closure record

Identity is SHA-256 of the whole record below, displayed as
`cc-closure:v1:sha256:<64 lowercase hex>`. Integer, field and Git object ID
encodings match [canonical-change-v1.md](canonical-change-v1.md).

| Order | Field | Encoding |
| --- | --- | --- |
| 1 | Domain | Exact 27 bytes `converge.continuum/closure` followed by NUL |
| 2 | Schema | u16 = 1 |
| 3 | Hash algorithm | u8 = 1 (SHA-256) |
| 4 | Target repository | UTF-8 field |
| 5 | Target revision | Git object ID |
| 6 | Roots | List of embedded change IDs, sorted |
| 7 | Members | List of embedded change IDs, in resolution order |

`deferred` is derived from the members' manifests, which their IDs already bind,
so it is not encoded. There is no decoder yet: persisting and re-reading closure
records belongs with the evidence history.

## Validation

`crates/continuum-closure/tests/closure.rs` covers chains, a diamond, independent
and combined roots, repeat and permuted resolution, identity binding of roots and
target revision, missing required dependencies and roots, invalid roots, a corrupt
stored dependency left unrepaired, a substituting port, optional dependencies
absent, present, incompatible and corrupt (availability not in the identity),
ordering by an optional edge against ID order, repeat resolution over two
adapters, a deterministic first failure among several, too many roots, repository and
Git object format incompatibility, a superseded dependency kept exactly, and
unchanged stored bytes and IDs. `tests/fixtures/closure-v1.{hex,id}` is an
independently assembled Python `struct`/`hashlib` vector for the chain, including
the three change manifests. Unit tests in `src/order.rs` cover cycles, self
cycles and dependents of a cycle.
