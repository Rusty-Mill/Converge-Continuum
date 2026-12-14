# M1 kernel conformance suite

Test contract for Mill Board #898. It hardens the M1 change kernel (#893-#897)
with adversarial, cross-crate tests and amends no approved decision. The suite
lives in `crates/continuum-conformance`, a test-only crate that ships no code.
Kernel, store, Change API and Git adapter contracts stay owned by their crates.

## One invariant set, every publication route

A change reaches durable storage by one of two routes:

| Route | Path | Adapters |
| --- | --- | --- |
| `Store` | `ChangeStore::publish` | `LocalChangeStore` |
| `Api` | `ChangeApi::publish`, keyed by the change ID | `LocalChangeStore` + `LocalCommandLog` |

These are the only store and command-log adapters in the workspace today. Every
test below runs on both routes, except the ones marked *API only*, which target
the command log, the one adapter that only the API route has. A new adapter or
route joins `support::Route` and inherits the suite.

## What is proven

| Threat | Test | Invariant |
| --- | --- | --- |
| Duplicate publication, restart | `publish_is_exact_idempotent_and_survives_restart` | First publish is `Created`, every repeat (also after reopening) is `AlreadyPresent`, and stored bytes never change. |
| Mutable annotations | `annotations_never_change_identity_or_stored_bytes` | Labels, notes and timestamps never change the ID or the bytes. An identity-bound field always does. |
| Client keys (*API only*) | `client_keys_bind_exactly_one_change_across_restart` | A client-chosen key bound to one draft refuses a different draft (`KeyConflict`, nothing stored), and replays a draft that differs only in annotations, across restarts. |
| Git metadata outside identity | `commit_metadata_outside_identity_never_splits_a_change` | Author/committer times, the committer and the message do not split a change, including after a restart. The author `Name <email>` does. Source facts stay in `SourceRecord`. |
| Missing references | `references_must_be_durable_before_dependents` | A change whose parent (checked first) or dependency is unstored is refused, and no change is stored. On the API route the key stays bound, and a retry after the reference lands completes it. |
| Corrupt references | `corrupt_reference_blocks_dependents` | A damaged parent blocks its children and is not repaired. |
| Truncated writes, invalid encoding, mismatched hash | `every_damaged_object_is_rejected_and_never_repaired` | Every strict prefix, every single-bit flip, an extension, another change's valid bytes and non-change bytes are all `Corrupt` on read and on republish, and the file is left as found. |
| Damaged key records (*API only*) | `every_damaged_key_record_is_rejected_and_never_repaired` | Every prefix, every bit flip, an extension and another key's valid record are refused as corrupt on publish and left as found. |
| Crash states | `every_crash_state_is_recovered_or_refused_after_restart` | Each state a crashed writer can leave, built exactly, is handled after restart: a partial staging file, a complete but unlinked staging file, a linked object whose staging file remains, a key bound with no stored change, and a torn file under the final object name. Leftovers stay invisible and the retry is `Created`; the torn object is `Corrupt` and not repaired. |
| Crash under real kills | `killed_writers_leave_a_verifiable_prefix_and_replay_completes` | Eight kills on one store, each after a different delay, each leave a clean store holding exactly a prefix of the chain. Restarted writers resume and a final replay completes it. |
| Concurrent writers (threads) | `concurrent_threads_publish_each_identity_exactly_once` | Eight instances released by a barrier, racing on one identity, produce exactly one `Created`. |
| Concurrent writers (processes) | `concurrent_processes_publish_each_identity_exactly_once` | Four OS processes released together once all are ready race on 16 shared identities. Each identity gets exactly one `Created`. |
| Exact Git reconstruction | `stored_changes_rebuild_the_exact_git_tree_after_restart` | For SHA-1 and SHA-256 repositories, the change read back after restart, by the ID its route reported, rebuilds the commit's own tree ID, with no Git writes or ref moves. |
| Path, mode and binary cases | same fixture | Non-UTF-8 bytes, NFC vs NFD, case-distinct names, leading dash, spaces, deep nesting, rename as delete + add, file/directory swaps, mode change, symlink retarget, gitlink update, binary, CRLF and empty blobs. |
| Large changes | `binary_change_with_thousands_of_paths_round_trips` | 4,096 changed binary paths (manifest over 128 KiB) round-trip exactly. |
| Missing or substituted Git objects | `missing_or_substituted_git_objects_fail_explicitly` | Starting from a stored change: a touched tree that is gone is `MissingObject`, a touched tree replaced by another tree's bytes is `CorruptObject`, an after-state blob that is gone is `MissingObject`, and an after-state naming a tree where its mode says blob is `WrongKind`. |

## Determinism

Every assertion is independent of scheduling. Kill timing varies from run to
run, but the checked property, a clean prefix plus a complete replay, holds
wherever a kill lands. The exact crash states that a kill can produce are
tested separately and deterministically. Fixture content comes from fixed
seeds. Process tests re-run the test binary as a worker (`worker`, a no-op
without the `CC_WORKER_*` variables), and every wait has a 60-second deadline.
Workers are killed and reaped if the parent test panics.

## Limits

- Kills simulate a process crash, not power loss. Directory-sync durability
  across power loss is argued in `change-store-v1.md` and is not tested here.
- Blob content never enters the kernel. Manifests carry Git object IDs, and
  reconstruction checks only that each after-state object exists and has the
  right kind. Blob bytes, before-state objects, and untouched subtrees and blobs
  are not read, so substituted blob content and missing objects there do not
  change the result.
- Supersession records have no store yet (#985), so they are covered only by the
  kernel's own lineage tests.
