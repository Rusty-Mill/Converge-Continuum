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
| Target | repository, branch (`refs/...`; Git ref-format rules are not checked, as nothing here touches refs), base revision | membership |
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
keeps the evidence, and it is still a new manifest and a new version. The
encoding stores evidence without its binding, so a decoded manifest's evidence
is always bound to that manifest's membership.

The binding itself is stated by the caller (`Evidence` names the membership it
claims to validate); nothing here can inspect the evidence object. The store
refuses the misuse it can see: a define whose evidence an earlier version of the
same transaction recorded for a different membership is `Invalid`. Verifying
that evidence really validated a candidate belongs to the validation records
that produce it (#987 and later).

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
Events of other kinds on other streams belong to other domains and are
skipped. Any other kind on a `tx/` stream, or a transaction event with another payload schema, an undecodable payload, a stream that does not
match its repository and ID, or a version out of order fails the open with
`Corrupt { seq }`. Nothing is repaired.

After a define, the store catches up by reading the new events first and folding
them only once the read succeeds. If the read or a fold fails, the model is
marked stale and every later call, define or read, is
`Unavailable { applied: No }` until the store is reopened, so no expected-version
or evidence check ever runs against a model behind the journal.

**Shared journal, one writer.** The journal is single-writer per directory (it
holds `LOCK`), and `Transactions` owns its `Journal`. Other domains share the
same history, and their events are skipped on replay. But while transactions
are open, no other domain can append to that journal. A shared writer handle
across domains is a decision for the first card that needs two domains live at
once (#987 groups).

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
once a missing change is published. A Change port failure during the reference
check is `Unavailable { applied: No }`, since nothing has been written yet. A
failed journal write is `Unavailable { applied: Unknown }` and poisons the
journal: reopen the store (`Transactions::open`), then retry with the same key,
which returns the original result if the write landed.

## Reads

`latest`, `version` (an exact earlier version, as defined) and `history` need
`ReadChanges` on the repository, as `TransactionPort::transaction` does, else `Forbidden`; an unknown transaction or
version is `NotFound(Transaction)`. Each record carries the version, manifest,
manifest digest, defining principal and journal sequence number.

## Relation to the Transaction port

`Transactions` implements `continuum_ports::TransactionPort` (#1847, contract
2.0). The port's `TransactionDefinition` carries every manifest field; the
repository is the call's argument. `Manifest::from_definition` binds the
definition's evidence to its own membership digest, and `Manifest::definition`
converts back, so a define and read through the port drop nothing. `Branch`,
`CheckName` and `PolicyRef` now live in `continuum-ports` and are re-exported
here; their constructors return `PortError`.

## Validation

`src/manifest.rs` unit tests: deterministic encoding independent of set
insertion order, round trip, pinned digest, member order in the identity,
refusal at every truncation point and of trailing bytes, unknown schema and
unsorted sets, membership validation, and evidence invalidation by membership
and base changes but not by decisions. Two pinned digests: SHA-1 base with no
evidence, and SHA-256 base with requires and evidence.

`tests/transactions.rs`, against the real `ChangeApi` and journal: version
history and exact earlier versions; independent transactions with one
definition; expected-version conflicts and four threads racing on one version
with exactly one winner; replay after newer versions, key conflicts and
per-principal keys; missing member and required changes, retry after publishing
and foreign-repository changes; authorization order and unreadable changes;
evidence dropped on a membership version, and relabelled evidence refused; restart rebuilding identical
histories, keys and versions; foreign events in the shared journal; and
damaged transaction events, or a foreign event on a transaction stream,
refusing the open. The stale-model path is not failure-injected.
