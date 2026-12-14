# M1 kernel conformance suite

Test contract for Mill Board #898. It hardens the M1 change kernel (#893-#897)
with adversarial, cross-crate tests and amends no approved decision. The suite
lives in `crates/continuum-conformance`, a test-only crate that ships no code.
Kernel, store, Change API and Git adapter contracts stay owned by their crates.

## One invariant set, every publication route

A change reaches durable storage by one of two routes, and every invariant in
`tests/publication.rs` and `tests/git_pipeline.rs` runs through both:

| Route | Path | Adapters |
| --- | --- | --- |
| `Store` | `ChangeStore::publish` | `LocalChangeStore` |
| `Api` | `ChangeApi::publish`, keyed by the change ID | `LocalChangeStore` + `LocalCommandLog` |

These are the only store and command-log adapters in the workspace today. A new
adapter or route joins `support::Route` and inherits the whole suite.

## What is proven

| Threat | Test | Invariant |
| --- | --- | --- |
| Duplicate publication | `publish_is_exact_idempotent_and_survives_restart` | First publish is `Created`, every repeat is `AlreadyPresent`, stored bytes never change. |
| Restart | same, plus every Git test | A reopened route reads back the exact canonical bytes. |
| Mutable annotations | `annotations_never_change_identity_or_stored_bytes` | Labels, notes and timestamps never change the ID or bytes; on the API route the same key replays and does not conflict. |
| Git metadata outside identity | `commit_metadata_outside_identity_never_splits_a_change` | Author/committer times, committer and message do not split a change; the author `Name <email>` does. Source facts stay in `SourceRecord`. |
| Missing references | `references_must_be_durable_before_dependents` | A change whose parent or dependency is unstored is refused and nothing is stored; a retry after the reference lands succeeds. |
| Corrupt references | `corrupt_reference_blocks_dependents` | A damaged parent blocks its children and is not repaired. |
| Truncated writes, invalid encoding, mismatched hash | `every_damaged_object_is_rejected_and_never_repaired` | Every strict prefix, every single-bit flip, an extension, another change's valid bytes and non-change bytes are all `Corrupt` on read and on republish, and the file is left as found. |
| Concurrent writers (threads) | `concurrent_threads_publish_each_identity_exactly_once` | Eight independent instances racing on one identity produce exactly one `Created`. |
| Concurrent writers (processes) | `concurrent_processes_publish_each_identity_exactly_once` | Four OS processes racing on one identity produce exactly one `Created`. |
| Crash mid-write | `killed_writers_leave_a_verifiable_prefix_and_replay_completes` | After each of four kills on one store, the store scans clean and holds exactly a prefix of the chain; restarted writers resume, and a final replay completes it. |
| Exact Git reconstruction | `stored_changes_rebuild_the_exact_git_tree_after_restart` | For SHA-1 and SHA-256 repositories, the manifest read back after restart rebuilds the commit's own tree ID, with no Git writes or ref moves. |
| Path, mode and binary cases | same fixture | Non-UTF-8 bytes, NFC vs NFD, case-distinct names, leading dash, spaces, deep nesting, rename as delete + add, file/directory swaps, mode change, symlink retarget, gitlink update, binary, CRLF and empty blobs. |
| Large binary changes | `large_binary_change_with_thousands_of_paths_round_trips` | An 8 MiB binary blob plus 4,096 changed paths (manifest over 128 KiB) round-trips exactly. |
| Missing Git objects | `missing_or_substituted_git_objects_fail_explicitly` | A touched tree whose object is gone fails as `MissingObject`. |
| Substituted Git objects | same | A touched tree whose bytes were replaced by another tree's fails as `CorruptObject`. |

## Determinism

Every assertion is independent of scheduling. Kill timing varies from run to
run, but the checked property, a clean prefix plus a complete replay, must hold
wherever the kill lands. Fixture content, including the 8 MiB blob, comes from
fixed seeds. Process tests re-run the test binary as a worker (`worker`, which
is a no-op without the `CC_WORKER_*` variables), so they need no extra binary.

## Limits

- Kills simulate a process crash, not power loss. Directory-sync durability
  across power loss is argued in `change-store-v1.md` and is not tested here.
- Reconstruction reads only the trees a change touches. A missing *untouched*
  subtree or a missing blob does not affect the rebuilt tree ID, and nothing here
  claims otherwise. Checking that Git objects are available is a separate concern.
- Supersession records have no store yet (#985), so they are covered only by the
  kernel's own lineage tests.
