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
     `README.md` (CRLF) to `docs/README.md`. Import records the move as a
     delete plus an add, which is why alpha has 4 path transitions.
   - Beta bumps `Cargo.toml`, makes `scripts/build.sh` executable, and adds a
     symlink `build`.

   Names and timestamps are fixed, so every object ID is reproducible. Git
   environment variables such as `GIT_DIR` are cleared, so the fixture never
   writes into a surrounding repository.
2. **Session 1: import and publish.** Each commit becomes a canonical change
   (`continuum-git`). Its exact path transitions are diffed from Git's trees,
   its base revision and base tree are pinned, the author `Name <email>` becomes
   the origin actor, and the agent's work item is attached. Each change is
   published under its agent's idempotency key (`continuum-api`) and is
   `Accepted` / `Created`. The session then drops the store, the command log,
   the Git reader and every in-memory draft.
3. **Session 2: reopen and recover.** The store, the command log and the Git
   reader are reopened. Each commit is re-imported from Git by its commit ID.
   Replaying the same command with the fresh draft gives `Replayed` /
   `AlreadyPresent` under the same ID, so re-import is deterministic across the
   restart. `lookup(key)` still names that ID.
4. **Verify.** `verify` re-reads each change and re-hashes it against its ID. It
   also checks references, but neither demo change has parents or dependencies,
   so that check is trivial here.
5. **Exact rebuild.** From the verified, stored manifest alone (base tree plus
   transitions), `reconstruct_tree` recomputes each result tree in memory. The
   demo fails unless it has the same tree object ID as the commit's tree, as Git
   reports it in session 2.

Both sessions run in one process: "restart" here means every handle is dropped
and reopened, not that a new process starts. The cross-process crash and
restart cases are covered by the #898 suite (`conformance-v1.md`).

## Stable identities

| Agent | Commit | Change ID | Result tree (Git) |
| --- | --- | --- | --- |
| alpha | `1cec1735cd41a08e417c37ed5b8a03b1765e5192` | `cc-change:v1:sha256:5632e0342058fcfa85cda1092843266d015aad28e2a2ce1368f190ddc32f76b2` | `a19bf12406ba88977935966bd1333cfca2b4c200` |
| beta | `501fe3f707fae32c0fcaa8e344aaa19936b48dc7` | `cc-change:v1:sha256:b208a8fb5e996b72ce923420567dc306190426bd24451e1483c9c2e869532c8b` | `23cec55093830e0f73002d81c9b78c044e7af3b1` |

Both share base revision `70181a8288688ca6982a5094c1b96f6dea4a7263` and base
tree `fc1468553de99a3025edeb819bf4e2375ed2aa08`. `tests/m1_slice.rs` pins every
value in this section and the byte counts below. It runs on Ubuntu and Windows
CI, and checks that a second run in a fresh directory gives the same IDs and
trees. As a negative control, it also checks that alpha's stored change is
refused (`BaseMismatch`) on a tree whose before-states differ from its base.

## Measured costs

These are five release-build runs in a 4-core Linux cloud container with Git
2.43, summed over both changes.

| Stage | What it times | Range (ms) |
| --- | --- | --- |
| Git open | Starting the reader: two `rev-parse` calls, a config check, and the persistent `git cat-file --batch-command` process | 5.4 - 6.9 |
| Reopen | Session 2: store and log open (directory syncs, format markers) plus a second Git open | 6.8 - 9.8 |
| Import (4 imports) | Two commits, imported in each session; requests over the open `cat-file` pipe | 4.3 - 6.1 |
| Publish (2) | Key binding and object writes, each with fsync and directory sync | 2.3 - 4.0 |
| Replay (2) | Key lookup plus an existing-object check, which re-syncs its directory entries | 0.6 - 1.0 |
| Verify (2) | Store read, SHA-256 identity check, reference check | 0.02 |
| Rebuild (2 trees) | Tree reads over the open pipe; result trees hashed in memory | 0.5 - 0.9 |

Process start-up appears only in "Git open" and "Reopen". On disk, the two
changes take 351 and 324 manifest bytes. The store holds 709 bytes in total (both
manifests plus its `FORMAT` marker). The command log holds 284 bytes (two key
bindings plus its marker). File content is not copied: it stays in Git.

## Implemented vs deferred

| Capability | Status |
| --- | --- |
| Exact Git import with pinned base revision and base tree | Implemented (#897) |
| Content-addressed immutable change identity | Implemented (#893) |
| Durable publish-once store, verified reads | Implemented (#894) |
| Keyed, idempotent Change API with replay after restart | Implemented (#895) |
| Ancestry and supersession records | Implemented in the kernel (#896); not persisted (#985) |
| Exact rebuild of each change's own result tree | Implemented, demonstrated here |
| Durable commit-to-change mapping and result tree | **Not stored.** The manifest pins only the base. The source commit and result tree (`SourceRecord`) are not identity-bound and are not persisted. The caller keeps the commit ID, and Git stays the authority for its tree. |
| Applying both changes together onto one base | **Deferred.** See the note below. |
| Required-dependency closure | **Deferred** (#984) |
| Overlap and conflict classification | **Deferred** (M2) |
| Integration planning, validation and ref promotion | **Deferred** (M3) |
| Agent and Mill Board orchestration | **Deferred** (M4) |

The two changes touch disjoint paths. Mechanically, `reconstruct_tree` would
accept alpha's transitions on beta's result tree, because every before-state
alpha names is unchanged there. That is not integration. Nothing decides that
the changes are compatible, checks their meaning, validates the combined tree
or records an application, and the demo does not attempt it. Each change is
proven only against its own base.

## Limits

- This is a fixture repository, not a live Rusty Mill checkout. The #897
  tests run the real Git adapter, but only on synthetic fixture history built
  with Git plumbing. Importing an existing project's history is unproven.
- Timings are wall-clock samples from one machine. They are not benchmarks.
- Blob content never enters the kernel. Rebuilding checks that after-state
  objects exist and have the right kind, but does not read blob bytes (see
  `conformance-v1.md`).
- The production Git reader (`GitCli::open`) does not clear `GIT_DIR`-style
  environment variables, and neither does the #897 test fixture. Only this
  demo's fixture builder does. That is noted here as a possible follow-up, not
  changed.
