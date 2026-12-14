# Local change store, layout 1

Implementation contract for Mill Board #894. It applies the approved v0.9
persistence direction ("Immutable Object Store": reuse Git objects for source
content, a content-addressed directory for Converge objects) and the v1.0 rule
that immutable artifacts are durable before anything references them. It does
not amend an approved decision.

## Scope

`continuum-store` stores schema-1 published changes (the canonical manifests from
[canonical-change-v1.md](canonical-change-v1.md)) and nothing else. Source content
is not copied: manifests carry Git object IDs and Git remains the source authority.
Verifying that those Git objects exist and match is the Git adapter's job (#897).

Out of scope: the authoritative event/projection store (#985), integration,
application or transaction records, other artifact kinds, retention, garbage
collection and any deletion. No database and no third-party dependency is added.

## Port

`ChangeStore` has two operations and no update or delete:

- `publish(&PublishedChange)` returns `Created` or `AlreadyPresent`. Both mean
  the exact canonical bytes are durable under that identity.
- `get(&ChangeId)` returns `None` when never published here, or a change whose
  bytes were re-verified against the ID on this read.

`LocalChangeStore` is the only adapter. It is `Send + Sync`, and any number of
instances or processes may open one directory concurrently.

## Layout

```
<root>/FORMAT                          "converge-continuum change store 1\n"
<root>/changes/sha256/<2 hex>/<62 hex>  canonical bytes of one change
<root>/tmp/                             private staging files
```

The object path is the lowercase hex SHA-256 change digest, split 2/62. The
schema and hash tags are fixed by the `changes/sha256` location and layout 1;
another schema or hash needs a new location or layout version. `open` creates an
empty store, syncs every layout directory and the root's own entry in its parent,
requires that parent to exist already (so no ancestor is created unsynced),
and refuses a directory whose `FORMAT` differs (`UnsupportedLayout`).

## Publish-once protocol

1. Every parent and dependency must already be stored and verify. Otherwise
   `MissingReference` (or `Corrupt` for a damaged target), and nothing is written.
   Each target's directory entries are synced before it is relied on, because a
   concurrent writer may have linked it and stopped before its own sync.
2. If the object exists, go to step 5.
3. Write the bytes to a new uniquely named `tmp/` file (`create_new`), `fsync` it.
4. `hard_link` it to the object path. Linking fails rather than replaces when the
   target exists, so a concurrent winner is never overwritten. Then `fsync` the
   containing directory (Unix) and remove the staging file.
5. When the object already exists, read and verify it: same bytes give
   `AlreadyPresent` after its directory entries are synced; bytes that fail verification give `Corrupt`; verified but
   different bytes give `IdentityCollision` (only possible with a SHA-256
   collision). An existing object is never rewritten or repaired.

Readers see either no object or complete, synced bytes. A crash before step 4
leaves only a staging file; after step 4 the object is complete. Fan-out
directory creation is also synced before linking. A directory sync is `fsync` on
Unix and `FlushFileBuffers` on a directory handle on Windows; on any other
platform, or when the flush fails, publication fails rather than claim
durability. Hard links are required, so FAT/exFAT volumes are unsupported.

Steps 3 and 4 and the directory sync live in one place, the public
`continuum_store::durable` module (`Staging::publish`, `sync_dir`, `FsError`).
The Change API's command log uses the same module, so a fix to the protocol
reaches both. It is a building block for local adapters, not part of the
`ChangeStore` port.

## Integrity scan

`scan()` reads everything and changes nothing. It returns sorted lists of verified
objects, corrupt objects with the kernel's reason, dangling references (from a
verified object to a change that is absent or corrupt), stray entries in the
object tree, and pending staging files. Pending staging files are leftovers of
in-flight or interrupted writes and do not make a store unclean. Removing them,
or repairing corrupt objects, needs an approved retention/repair policy; this
slice reports only.

## Validation

`crates/continuum-store/tests/local.rs` covers exact byte round trips and
deterministic reads; idempotent republish without rewrite; restart; reference
ordering (missing and corrupt targets); truncation, bit flip, empty file and
valid-bytes-under-wrong-ID corruption, each detected on read, publish and scan
with no silent repair; interrupted publication before and after linking;
8 concurrent writers on separate instances (exactly one `Created`) and a shared
instance across threads; dangling references and stray entries; foreign layout.

Limitations: durability is tested by restart, not by power-loss injection; the
`fsync` calls are present but their effect cannot be observed in a unit test.
