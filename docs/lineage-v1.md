# Change ancestry and supersession, schema 1

Implementation contract for Mill Board #896. It applies the architecture v3
rule that "corrections and revisions are new changes that supersede prior
publications; existing identities never silently change meaning" and the v1.0
specification's "do not silently mutate published changes; resolutions are new
immutable records". It does not amend an approved decision.

## Four distinct relationships

| Relationship | Where it lives | Meaning |
| --- | --- | --- |
| Ancestry | `parents` of a published change (identity-bound, #893) | The change was derived from these changes. |
| Fork | Derived: a change with two or more children | Several changes were derived from one. No record. |
| Supersession | `SupersessionRecord` (new, additive) | A published change is replaced by another, or withdrawn. |
| Dependency | `dependencies` of a published change (#893) | Declared requirement; resolution and closure are #984. |

Workflow labels, notes and timestamps stay in `Annotations` and never enter any
identity. None of these relationships implies another: a child is not a
revision until a record says so, a dependency is not an ancestor, and a
replacement need not descend from its predecessor.

## Parent semantics: the choice made and what is open

The specification and architecture do not define whether parents are ordered,
whether one is "primary", or how a merge of several parents is interpreted.
Schema 1 (#893) already encodes parents as a **sorted, duplicate-free set**, and
this slice keeps that: there is no first or primary parent, and permuting the
parents given at publication yields the same identity. If a later approved
decision needs ordered parents or a primary parent, that is a new change schema,
not a reinterpretation of schema 1. Open: whether a revision should be required
to name its predecessor as a parent; this slice does not require it.

## Supersession record

A record states one predecessor and one disposition:

- `Replaced(change)`: the predecessor is replaced by that published change.
- `Withdrawn`: the predecessor is withdrawn with no replacement.

It also carries an origin `Provenance` (actor and work items), an assertion with
the same status as change provenance: not authentication, not authority to
supersede. Reasons, review state and timestamps are later separate records or
annotations. A record never alters its predecessor's bytes or identity.

Identity is SHA-256 of the whole canonical encoding below, displayed as
`cc-supersession:v1:sha256:<64 lowercase hex>`, a namespace distinct from
`cc-change`. Integer and field encodings match canonical-change-v1.

| Order | Field | Encoding |
| --- | --- | --- |
| 1 | Domain | Exact 32 bytes `converge.continuum/supersession` followed by NUL |
| 2 | Schema | u16 = 1 |
| 3 | Hash algorithm | u8 = 1 (SHA-256) |
| 4 | Predecessor | Embedded change ID |
| 5 | Disposition | u8 1 then embedded replacement change ID, or u8 2 (withdrawn) |
| 6 | Actor | UTF-8 field |
| 7 | Work items | List of UTF-8 fields, sorted by bytes, unique |

Construction sorts work items; the decoder accepts only canonical bytes and
rejects truncation, trailing bytes, unknown tags, unsupported schema/hash tags
(including in embedded change IDs), noncanonical order, a replacement equal to
its predecessor (`SelfReference`) and, in `verify`, an identity mismatch. Limits
are those of canonical-change-v1.

## Lineage graph

`Lineage` is a pure in-memory, append-only index over published changes and
records. It has no I/O, persistence or authority; durable records belong to the
event history (#985), and which disposition governs integration belongs to
transaction/integration policy.

- `add_change` requires every parent to be present already, so ancestry is a DAG
  by construction. Dependencies are not checked here.
- `add_record` requires the predecessor and any replacement to be present and
  rejects a record that would make a change transitively replace itself
  (`ReplacementCycle`). An ancestor may replace a descendant (a revert) when no
  cycle results.
- Both insertions are idempotent (`Insertion::AlreadyPresent`); a rejected
  insertion changes nothing.
- Queries: `parents`, `children` (fork points), `ancestors`, `descends_from`,
  `dispositions`, `is_live` (no record names the change) and `heads` (live
  changes reachable through replacements, including the change itself if live).

Multiple records for one predecessor are all kept. Two replacements may be a
split or competing revisions; the specification does not say, so `heads`
reports both and nothing chooses between them. A withdrawal ends a chain:
`heads` of a change whose chain ends only in withdrawals is empty. Withdrawal is
not deletion: ancestry through a withdrawn change is unchanged.

## Validation

`crates/continuum-kernel/tests/lineage.rs` covers independently assembled Python
`struct`/`hashlib` vectors for both dispositions
(`tests/fixtures/supersession-{replaced,withdrawn}-v1.{hex,id}`), identity
binding of every record field, invalid input, every prefix truncation and
tampering, domain separation from change manifests, and a DAG fixture with a
fork, a two-parent merge and a dependency outside ancestry. Edge tests cover
insertion order, idempotency, revisions without rewriting, chains, divergent and
unrelated replacements, withdrawal, replacement cycles, reverts, unknown
references and annotation exclusion. Change identities and fixtures from #893
are unchanged.
