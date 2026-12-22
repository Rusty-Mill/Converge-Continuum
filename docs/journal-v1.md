# Authoritative journal and artifacts, layout 1

Implementation contract for Mill Board #985. It applies the approved v0.9
persistence addendum ("Authoritative Event and State Store", "Immutable Object
Store") and the v1.0 rule that immutable artifacts are durable before anything
references them. It does not amend an approved decision.

## Backend choice

The addendum approves "one embedded transactional metadata/event database" and
leaves the specific store open. It also approves, as an alternative to a
transactional database, "a replayable event-only commit boundary with
deterministic projection recovery". This crate takes that alternative: one
append-only file of checksummed, hash-chained frames. Reasons:

- No new third-party dependency (only `sha2`, already in the workspace), matching
  `continuum-store` and `continuum-api`.
- Torn-write, gap and corruption handling is ours, so the tests exercise the real
  recovery code rather than an engine's internals.
- The essential state is small (stream versions, command keys, referenced
  artifacts) and rebuilds in one pass on open.

The public surface (`Journal`, `Command`, `Cursor`, `RecordedEvent`) names no
file layout, so a later card can put an embedded database behind it.

## Scope

In: versioned event envelopes, one ordered journal per directory, idempotent
commands with expected-version checks, deterministic rebuild of essential state,
cursor-based replay for other projections, a content-addressed artifact
directory, integrity verification and retention inputs.

Out: typed domain events (transaction versions #986, groups #987, integration
intent), the five-domain port contracts (#913), snapshots, segment rotation,
retention windows, deletion of anything, backup/restore, multi-process readers
and multi-node replication. Git stays the source-object store.

## Layout

```
<root>/FORMAT                              "converge-continuum journal 1\n"
<root>/LOCK                                exclusive OS lock held by the writer
<root>/journal                             frames, appended only
<root>/artifacts/sha256/<2 hex>/<62 hex>   artifact bytes
<root>/quarantine/tail-<offset>-<16 hex>   bytes cut from an interrupted append
<root>/tmp/                                staging files
```

`open` requires the root's parent to exist, creates and syncs the layout, and
refuses a different `FORMAT` (`UnsupportedLayout`). One `Journal` per directory:
a second open, in any process, fails with `Locked` until the first is dropped.
Dropping unlocks explicitly rather than by closing the file, because a child
process being spawned at that moment holds a copy of the descriptor until its
`exec`.

## Ordering

- `seq`: journal-wide, contiguous from 1, one per event. The consistency scope is
  one journal directory; nothing orders events across two journals.
- `version`: per stream, contiguous from 1. A stream (for example
  `transaction/T-17`) is the scope of an expected-version check.
- A command's events are one frame, so they commit or vanish together and are
  contiguous in both orders.

## Frames and envelope, version 1

A frame is `header | body | digest`. The 8-byte header is the u32 body length
and the first 4 bytes of SHA-256 of `converge.continuum/journal-header\0` and
that length, so a damaged length is not mistaken for a torn append. The digest
is SHA-256 of
`converge.continuum/journal-frame\0`, the previous frame's digest (32 zero bytes
for the first) and the body. The chain makes a removed, reordered or replaced
frame detectable.

Body, big endian, no padding:

| Field | Encoding |
| --- | --- |
| Envelope version | u16, `1` |
| First seq | u64 |
| Base stream version | u64, the stream's version before this commit |
| Command key | u8 length, 1-128 visible ASCII |
| Stream | u8 length, 1-128 visible ASCII |
| Expected version | u8 tag (0 Any, 1 NoStream, 2 Exact) and u64 (0 unless Exact; Exact is at least 1) |
| Event count | u32, 1 to 4096 |
| Per event | kind (u8 length, visible ASCII), payload schema u16, u32 artifact count (at most 1024) and 32-byte IDs, u32 payload length and payload |

Bodies are at most 16 MiB. Decoding is strict (no trailing bytes, all bounds
checked, base version must satisfy the expected version). A new envelope
version must keep version 1 readable. `kind` plus `schema` version the payload;
payloads are opaque to this crate.

## Commands

`append(Command { key, stream, expected, events })` checks, in order:

1. Bounds (`Invalid`). Exact(0) is invalid; use NoStream.
2. Key. The request fingerprint is SHA-256 of
   `converge.continuum/journal-request\0` and the encoded fields after the key.
   The same key with the same fingerprint returns the original receipt as
   `Replayed` and writes nothing, even if the stream has moved on. The same key
   with another fingerprint is `KeyConflict`.
3. Expected version (`VersionConflict { actual }`): Any, NoStream, or Exact(n).
4. Every referenced artifact is stored, verifies, and its directory entries are
   synced (`MissingArtifact`, `Artifact(Corrupt)`).

Then the frame is written at the end and `fsync`ed before the receipt returns.
A rejected command binds no key. If the write or sync fails the journal is
poisoned (`Poisoned` on later appends): the outcome is unknown, so the caller
reopens and calls `lookup(key)` before deciding to retry. Retrying the same
command under the same key is always safe.

## Recovery on open

Open re-reads every frame and rebuilds stream versions, keys and the referenced
artifact set (the essential projections). For each frame:

- The bytes after the last verified frame are an interrupted append that was
  never acknowledged when they are: shorter than a header; all zero (a file
  extended but not written); a verified header whose frame runs past the end; or
  a complete final frame whose digest fails. They are written durably to `quarantine/`, then cut
  from the journal; `Recovery.quarantined` names the file. Nothing is deleted.
- A header whose check fails over bytes that are not all zero, a digest failure
  with more frames after it, an oversized frame, a
  verified frame that does not decode, a sequence gap, a stream version gap or a
  repeated key is `Corrupt { offset, reason }`. The journal is not opened and
  nothing is changed.

If copying, syncing or linking the tail fails, open returns the error, removes
only that attempt's staging file and leaves the journal bytes unchanged; the
journal is truncated only after the quarantine file and its directory are
synced. A failure-injection test blocks the quarantine name, then retries.

Recovery memory is bounded: the tail is scanned and copied in 64 KiB chunks, and
a frame body is read only after its header verifies (at most 16 MiB). A
regression test quarantines a 64 MiB tail within a 4 MiB allocation budget.

Limitation: damage to the final acknowledged frame looks the same as an
interrupted append, so it is quarantined (and reported) rather than refused.

## Projections and replay

`replay(after, apply)` re-reads and re-verifies frames after `after` and calls
`apply` per event in seq order; it returns the cursor reached. A `Cursor` is
`(seq, digest)` at a commit boundary. A projection stores the cursor it applied
and resumes from it; a cursor that is not a boundary of this journal's history
fails with `Diverged`, so a projection built on other history is never silently
extended. Rebuilding from `Cursor::START` gives the same state as applying each
commit as it happened (tested).

## Artifacts

`artifacts().put(bytes)` stores bytes under SHA-256 of
`converge.continuum/artifact\0` and the bytes, using the shared publish-once
protocol in `continuum_store::durable`. An existing artifact is verified, never
rewritten; corrupt bytes are reported and left as found. `get` re-verifies.
`artifacts().reader()` is an owned handle with only `get`: it reads while the
journal is borrowed mutably and cannot write.

## Per-stream reads

`read_stream(stream, after, limit)` returns that stream's events with version
above `after`, oldest first. The journal keeps each stream's commit list in
memory (rebuilt on open), so a read touches and re-verifies only that stream's
frames.

## EventPort adapter

`JournalEventPort` implements `continuum_ports::EventPort` (#1838) over one
journal behind a mutex, and passes `compat::event_port`.

- Authorization first: `AppendEvents` or `ReadEvents` on the stream's repository.
- A port stream is the journal stream `ev1:` plus SHA-256 of
  `converge.continuum/port-event-stream\0` and the length-prefixed repository and
  stream name, so repositories never share a stream.
- A port key is the journal key `pk1:` plus SHA-256 of
  `converge.continuum/port-event-key\0` and the length-prefixed principal and
  key, so principals never share a binding. The journal's fingerprint then
  gives replay (same request) and `IdempotencyConflict` (another request).
- `Absent` maps to `NoStream` and `Exactly(v)` to `Exact(v)`; positions are
  stream versions.
- Every port event is journal kind `port.event` with the port schema. Its payload
  is a u16 envelope version (1), then the repository, stream name, port kind and
  port payload, each with a u32 length. Port names allow Unicode and up to 256
  bytes, which journal names do not; keeping them in the payload keeps the
  journal readable on its own. A read checks that the envelope names the stream
  it asked for.
- Errors: a refused command is `Invalid`, `IdempotencyConflict` or
  `VersionConflict`. A poisoned or locked journal is `Unavailable { applied: No }`.
  Any other append failure is `Unavailable { applied: Unknown }`: reconcile by
  reading or retrying with the same key. Read failures are `Applied::No`.
- No retention exists, so `CursorExpired` cannot occur yet; a cursor past the
  head is `Invalid`.

## Integrity and retention hooks

`verify()` re-reads the journal and reports referenced artifacts that are
missing or corrupt, stored artifacts no event references (orphans from a
command that failed after `put`), stray entries and pending staging files.
`referenced_artifacts()` is the set retention must keep. This crate has no
delete operation and chooses no retention window; a later retention card adds
collection and must keep everything in that set (and whatever later stores
reference).

## Validation

`crates/continuum-journal/tests/journal.rs` and unit tests cover global and
per-stream ordering; restart with rebuild equal to incremental projection and
cursor resume; duplicate commands (also after restart) and key conflicts; stale
updates and invalid commands writing nothing; a torn final frame at every cut
point, a garbled final frame and a zero-filled tail, quarantined with exact
bytes; mid-journal bit flips, a damaged length field and removed frames refused
without repair; forged but chained frames with
sequence gaps, version gaps and repeated keys; missing and corrupt artifacts
blocking a commit; verify's missing, corrupt, unreferenced and stray lists;
diverged cursors; the writer lock, also released while a copy of its descriptor
is open; foreign layouts and a missing parent.

Limitations: durability is tested by restart and file surgery, not power-loss
injection; a failed `fsync` (the `Poisoned` path) is not injected.
