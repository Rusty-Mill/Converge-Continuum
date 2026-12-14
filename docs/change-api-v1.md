# Native Change API, version 1

Implementation contract for Mill Board #895. It applies the v0.8 interface
decisions ("Change API: publish and inspect immutable changes"; "require
idempotency keys for retried publication") and the v1.0 rule that ambiguous
outcomes are reconciled before retry. It does not amend an approved decision.

## Scope

`continuum-api` is an in-process Rust API over two ports: the `ChangeStore` from
[change-store-v1.md](change-store-v1.md) and a new `CommandLog`. There is no
network transport, publication service, authentication or authorization; keys are
not scoped to an actor because there is no authenticated actor yet. Dependency
resolution (#984), supersession records (#896), the authoritative event journal
(#985) and the Git adapter's object checks (#897) are out of scope.

## Operations

| Operation | Result | Errors |
| --- | --- | --- |
| `publish(key, draft)` | `Receipt { id, command, publication }` | `InvalidDraft`, `KeyConflict`, `Store(..)`, `Log(..)` |
| `lookup(key)` | `Option<ChangeId>` bound to the key | `Log(..)` |
| `get(id)` | the stored `PublishedChange`, re-verified on this read | `UnknownChange`, `Store(Corrupt)` |
| `verify(id)` | `Verified`: exact ID, schema and hash tags, base, provenance and canonical bytes | as `get`, plus `BrokenReference` |

`verify` is `get` plus a check that every parent and dependency is stored and
verifies. Neither read writes, repairs or rewrites anything; a corrupt object or
record is reported and left exactly as found.

## Two kinds of idempotency

1. **Content identity.** The change ID is the hash of the canonical manifest, so
   the same content always publishes to the same ID, under any key. A second
   publication of that content reports `Publication::AlreadyPresent`.
2. **Command identity.** An `IdempotencyKey` names one publish command. The first
   use binds the key, durably and write-once, to the requested change ID
   (`Command::Accepted`). A later call with the same key and a draft with the
   same ID is a retry (`Command::Replayed`) and returns the same ID. The same key
   with a draft of any other ID is `KeyConflict { key, bound, requested }` and
   publishes nothing. Annotations are not part of the ID, so a retry whose only
   difference is annotations is still a replay.

The command fingerprint is the change ID itself: it already binds every
identity-bound field, so no second request hash is needed.

### Ordering and recovery

`publish` validates the draft (an invalid draft binds no key), binds the key,
then runs the store's idempotent publish. Binding first means a key can never
name two changes, even when concurrent callers race with different drafts:
exactly one binds and the others get `KeyConflict`.

A replay always re-runs the store write. That completes a publication
interrupted between binding and storing (the replay reports `Replayed` with
`Created`), and lets a command that failed on `MissingReference` succeed under
the same key once the reference is published. A failed command keeps its key.

After a timeout or crash, a caller reconciles with `lookup(key)` and `get(id)`
before choosing between retrying the same command and issuing a new one under a
new key. Retrying with the same key and draft is always safe.

## Keys

1 to 128 bytes of visible ASCII (`!` to `~`), compared exactly with no case or
Unicode normalization. Callers should use a fresh random value per command.

## Local command log, layout 1

```
<root>/FORMAT                          "converge-continuum command log 1\n"
<root>/publish/sha256/<2 hex>/<62 hex>  binding record for one key
<root>/tmp/                             private staging files
```

The record path is SHA-256 of `converge.continuum/publish-key\0` followed by the
key bytes, split 2/62. A record is, big endian with no padding:

| Field | Encoding |
| --- | --- |
| Domain | `converge.continuum/publish-binding` followed by NUL |
| Version | u16 = 1 |
| Key | u32 length then key bytes |
| Change ID | u16 schema, u8 hash tag, 32 digest bytes |
| Checksum | SHA-256 of all preceding bytes |

A record must decode exactly, name the key it was looked up by, carry supported
tags and match its checksum; otherwise it is `LogError::Corrupt`. The checksum
detects accidental damage and naive edits, not a deliberate forger who
recomputes it: the log is a local trusted directory, not an authenticated record.

Records are written with the change store's publish-once protocol: stage, fsync,
hard-link without replacing, sync the directory. Directory entries of an observed
record are synced before it is relied on. `open` requires the root's parent to
exist and rejects a foreign `FORMAT`. There is no update, delete, expiry or
garbage collection of bindings; a retention policy needs separate approval.

## Validation

`crates/continuum-api/tests/api.rs` covers end-to-end draft, publish, get,
verify and lookup; key replay across restart, including an annotation-only
difference; incompatible key reuse across restart; content deduplication under
different keys; unknown IDs on get and verify; invalid drafts binding no key;
missing-parent failure retried under the same key; publication interrupted after
binding; a tampered change detected by get, verify and both publish paths with
no repair; verify rejecting a removed parent; a tampered key record; a foreign
log layout and missing parent directory; 8 threads retrying one key (exactly one
`Accepted`) and 8 separate instances racing different drafts on one key (exactly
one binds). Unit tests check every record prefix, every single-bit flip,
trailing bytes and key validation.

Limitations: durability is tested by restart, not power-loss injection. The
staging and directory-sync code duplicates the change store's private helpers;
extracting a shared publish-once primitive would touch `continuum-store` and is
left to a follow-up so this slice does not edit the #894 contract.
