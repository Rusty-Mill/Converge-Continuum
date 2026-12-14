# M1 vertical-slice demonstration

Deliverable for Mill Board #899, the M1 gate. It shows the kernel from #893-#898
working end to end on two independent agent changes and amends no approved
decision.

```sh
cargo run --locked -p continuum-conformance --example m1_slice [EMPTY_DIR]
```

With no argument, the demo works in a new directory under the system temp
directory and leaves it in place for inspection. It refuses a non-empty
directory. The same code runs in CI as `tests/m1_slice.rs`, which pins both
change IDs.

## What it does

1. **Git input.** It builds a bare SHA-1 repository with Git plumbing: a small
   Rust crate as the base commit, and two commits on that base by two agents.
   - Alpha edits `src/mill.rs`, adds a binary `assets/logo.png`, and moves
     `README.md` (CRLF) to `docs/README.md`.
   - Beta bumps `Cargo.toml`, makes `scripts/build.sh` executable, and adds a
     symlink `build`.

   Names and timestamps are fixed, so every object ID is reproducible.
2. **Import** (`continuum-git`). Each commit becomes a canonical change. Its
   exact path transitions are diffed from Git's trees, its base revision and
   base tree are pinned, the author `Name <email>` becomes the origin actor, and
   the agent's work item is attached.
3. **Publish** (`continuum-api`). Each change is published under its agent's
   idempotency key and is `Accepted` / `Created`.
4. **Restart and replay.** It drops and reopens the store and command log, then
   replays both commands. Each is `Replayed` / `AlreadyPresent` with the same
   ID, and `lookup(key)` still names that ID.
5. **Verify.** `verify` re-reads each change, re-hashes it against its ID, and
   checks its references.
6. **Exact rebuild.** From the verified, stored manifest alone (base tree plus
   transitions), `reconstruct_tree` recomputes each result tree. The demo fails
   unless it equals the commit's own tree from Git, byte for byte.

## Stable identities

| Agent | Change ID | Result tree (Git) |
| --- | --- | --- |
| alpha | `cc-change:v1:sha256:5632e0342058fcfa85cda1092843266d015aad28e2a2ce1368f190ddc32f76b2` | `a19bf12406ba88977935966bd1333cfca2b4c200` |
| beta | `cc-change:v1:sha256:b208a8fb5e996b72ce923420567dc306190426bd24451e1483c9c2e869532c8b` | `23cec55093830e0f73002d81c9b78c044e7af3b1` |

Both share base revision `70181a8288688ca6982a5094c1b96f6dea4a7263` and base
tree `fc1468553de99a3025edeb819bf4e2375ed2aa08`. The test asserts the IDs on
Ubuntu and Windows CI, and checks that a second run in a fresh directory gives
the same IDs and trees.

## Measured costs

These are five release-build runs in a 4-core Linux cloud container with Git
2.43, summed over both changes. Each stage starts at least one `git` process, so
the numbers mostly reflect process start-up and fsync; they are not throughput
figures.

| Stage | Range (ms) |
| --- | --- |
| Import (2 commits) | 2.6 - 3.7 |
| Publish (2, cold) | 1.5 - 2.7 |
| Restart + replay (2) | 1.0 - 1.6 |
| Verify (2) | 0.01 - 0.07 |
| Rebuild (2 trees) | 0.6 - 1.2 |

On disk, the two changes take 351 and 324 manifest bytes. The store holds 709
bytes in total (both manifests plus its `FORMAT` marker). The command log holds
284 bytes (two key bindings plus its marker). File content is not copied: it
stays in Git.

## Implemented vs deferred

| Capability | Status |
| --- | --- |
| Exact Git import with pinned base and result trees | Implemented (#897) |
| Content-addressed immutable change identity | Implemented (#893) |
| Durable publish-once store, verified reads | Implemented (#894) |
| Keyed, idempotent Change API with replay after restart | Implemented (#895) |
| Ancestry and supersession records | Implemented in the kernel (#896); not persisted (#985) |
| Exact rebuild of each change's own result tree | Implemented, demonstrated here |
| Applying both changes together onto one base | **Deferred.** No composition or application of several changes exists. |
| Required-dependency closure | **Deferred** (#984) |
| Overlap and conflict classification | **Deferred** (M2) |
| Integration planning, validation and ref promotion | **Deferred** (M3) |
| Agent and Mill Board orchestration | **Deferred** (M4) |

The two demo changes touch disjoint paths, but nothing here decides that they
are compatible or merges them. Each is proven only against its own base.

## Limits

- This is a fixture repository, not a live Rusty Mill checkout. Importing real
  history with this code path is covered by the #897 tests.
- Timings are wall-clock samples from one machine and include `git` process
  start-up. They are not benchmarks.
- Blob content never enters the kernel. Rebuilding checks that after-state
  objects exist and have the right kind, but does not read blob bytes (see
  `conformance-v1.md`).
