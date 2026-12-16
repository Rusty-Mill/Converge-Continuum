# Transaction manifest versions, schema 1

Implementation contract for Mill Board #986. It applies the Change Model
Specification v1.0 transaction record: "an independent ID and versioned manifest
listing change IDs, dependency constraints, target repository and base,
integration policy, validation requirements and evidence references. A membership
change creates a new manifest version, not an in-place alteration of the version
validated previously." It does not amend an approved decision.

Crate: `crates/continuum-transaction`. It depends on `continuum-kernel`,
`continuum-ports` and `continuum-journal`, and edits none of them.

## Scope

In: transaction identity, immutable manifest versions, their canonical encoding
and digests, evidence bound to membership, persistence as journal events,
expected-version and idempotency checks, reads of the latest version, an exact
version or the whole history, and rebuild on open.

Out: the lifecycle states (Proposed to Committed), integration groups (#987),
closure resolution against the base (#984 is consumed by #987), candidate
materialization, promotion and any permission change. A transaction version
records intent; it authorizes nothing.

## Identity

A transaction is named by `(RepositoryId, TransactionId)`, the Transaction port's
names. Versions start at 1 and have no gaps. A version, once written, never
changes, and the published changes it references are only read, never altered.

## Manifest

| Part | Content | Role |
| --- | --- | --- |
| Target | repository, branch (`refs/...`), base revision | membership |
| Changes | 1 to 4096 change IDs, in integration order, each once | membership |
| Requires | up to 1024 change IDs the members depend on but the transaction does not carry; disjoint from changes | membership |
| Checks | up to 1024 validation requirements of the combined candidate | decision |
| Policies | up to 1024 policy references (name and version) | decision |
| Evidence | up to 1024 `EvidenceRef` digests | bound to membership |

**Membership** is what evidence validates. Its digest is SHA-256 of
`converge.continuum/transaction-membership\0`, the schema and the encoded target,
changes and requires. Evidence is held only for the manifest's own membership:
`with_evidence` refuses evidence whose binding names another membership
(`StaleEvidence`), and `with_membership` clears evidence whenever the membership
differs, including a new base. Changing checks or policies is a decision: it
keeps the evidence, and it is still a new manifest and a new version. A manifest
carrying evidence for another membership cannot be built or decoded.

## Encoding

Big endian, no padding, length-prefixed. Decoding is strict: every count is
bounded, sets must be in strictly ascending order, and trailing bytes are
refused, so a manifest has exactly one encoding.

```
u16 schema (1)
text repository | text branch | u8 format (1 SHA-1, 2 SHA-256) + object bytes
u32 n + n × (u16 schema, u8 hash, 32-byte digest)    changes, in order
u32 n + n × change id                                requires, ascending
u32 n + n × text                                     checks, ascending
u32 n + n × text                                     policies, ascending
u32 n + n × 32 bytes                                 evidence, ascending
```

`text` is a u16 length and UTF-8 bytes. The manifest digest is SHA-256 of
`converge.continuum/transaction-manifest\0` and these bytes; a unit test pins it.

## Persistence

Each version is one journal event, kind `transaction.version-defined`, payload
schema 1: `text` transaction ID, `text` defining principal, manifest bytes. The
stream is `tx/` and the hex SHA-256 of
`converge.continuum/transaction-stream\0`, the repository and the ID, because
repository names can be longer than a stream name. The journal's stream version
is the transaction version, so its expected-version check is the race guard.

The journal command key is `t1:` and the hex SHA-256 of
`converge.continuum/transaction-define-key\0`, the principal and the port key, so
keys are scoped per principal. The expected version is part of the command: the
same key with another expected version is a conflict.

On open, the read model is rebuilt by replaying the journal from the start.
Events of other kinds belong to other domains and are skipped. A transaction
event with another payload schema, an undecodable payload, a stream that does not
match its repository and ID, or a version out of order fails the open with
`Corrupt { seq }`. Nothing is repaired.

## Define

`define(auth, key, id, manifest, expected)` checks, in the Transaction port's
order:

1. Authorization: `DefineTransactions` on the target repository, else `Forbidden`.
2. Key: a command already recorded under this principal's key returns its first
   result with `replayed: true`, even after newer versions. The same key with
   another manifest or expected version is `IdempotencyConflict`.
3. Expected version: `Absent` or `Exactly(v)`; otherwise `VersionConflict`.
4. References: every member and required change is read through
   `continuum_ports::ChangePort` with the caller's own grants. An unpublished
   change, or one the caller cannot read, is `NotFound(Change)`; a change based
   in another repository is `Invalid`.

A refused define writes nothing and binds no key, so the same command succeeds
once a missing change is published. A failed journal write is
`Unavailable { applied: Unknown }`: reconcile by retrying with the same key.

## Reads

`latest`, `version` (an exact earlier version, as defined) and `history` need
`ReadChanges` on the repository, else `Forbidden`; an unknown transaction or
version is `NotFound(Transaction)`. Each record carries the version, manifest,
manifest digest, defining principal and journal sequence number.

## Relation to the Transaction port

`continuum_ports::TransactionPort` defines a transaction as a list of changes
only, with no base, requires, checks, policies or evidence. Adapting this crate
to it would drop those fields, so this card does not adapt it. Widening
`TransactionDefinition` is a shared contract change for a follow-up card.

## Validation

`src/manifest.rs` unit tests: deterministic encoding independent of set
insertion order, round trip, pinned digest, member order in the identity,
refusal at every truncation point and of trailing bytes, unknown schema and
unsorted sets, membership validation, and evidence invalidation by membership
and base changes but not by decisions.

`tests/transactions.rs`, against the real `ChangeApi` and journal: version
history and exact earlier versions; independent transactions with one
definition; expected-version conflicts and four threads racing on one version
with exactly one winner; replay after newer versions, key conflicts and
per-principal keys; missing member and required changes, retry after publishing
and foreign-repository changes; authorization order and unreadable changes;
evidence dropped on a membership version; restart rebuilding identical
histories, keys and versions; foreign events in the shared journal; and
damaged transaction events refusing the open.
