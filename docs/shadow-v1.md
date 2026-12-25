# Stage 1 shadow mode, version 1

Mill Board #1920. Converge runs beside real Rusty Mill pull requests and records
what it would have done with each one. It promotes and merges nothing. This is
stage 1 of the rollout in [m5-comparison-v1.md](m5-comparison-v1.md), and the
first evidence at real time scale. Nano gave permission to start it on
2026-12-24, for stage 1 only. Code: `crates/continuum-shadow`.

## Run

```bash
cargo build --release --locked -p continuum-shadow
continuum-shadow open Rusty-Mill/rusty_mill main <work> <toolchain_bin> live.jsonl [seed]
continuum-shadow merged 12 Rusty-Mill/rusty_mill main <work> <toolchain_bin> merged.jsonl [seed]
continuum-shadow report . live.jsonl merged.jsonl
```

- `open` shadows every open, non-draft pull request on the branch as it is now.
- `merged` shadows the last N pull requests the merge queue landed, each on the
  branch tip at its final queue entry, so both systems judge the same head.
- `<toolchain_bin>` is the `bin` directory of Rusty Mill's own Rust toolchain.
- `[seed]` is a Cargo target directory with third-party dependencies already
  built. Build it with the checks' environment (`engine::environment`; ambient
  `RUSTFLAGS` or linker settings make the cache miss), with
  `HOME=<work>/home`, then run `cargo clean --workspace` in it so it holds no
  workspace member.

One JSON line is written per decision as it is made. A pull request already
decided at the same head is skipped, so a stopped run can be started again. A
`stale` line with another round due does not count as decided.

## Why it cannot write

- GitHub is read through `continuum-history`'s `gh api -X GET` adapter, the only
  one the crate has.
- `git fetch` is the only command given the remote's address. The private bare
  copy has no remote configured. Its refs, squash commits and worktrees stay local.
- `continuum-promotion`, `continuum-merge`, `continuum-authority` and
  `continuum-board` are not dependencies, directly or indirectly. A test checks
  the tree, and another checks that no ref of the observed repository moves.

That covers Converge's own code. A pull request's build scripts, tests and Cargo
configuration are somebody else's, and the `gh` session on the host may be able
to write. So that code runs in a bubblewrap sandbox (`src/sandbox.rs`):

- no network, and no view of the host's processes;
- only the listed environment, so no tokens;
- an ordinary user with no capabilities;
- the system's build tools and public CA certificates, the Rust toolchain, the
  downloaded dependencies and the mirror, read-only. Home directories, the journal and the evidence are not
  visible. Only the checkout and its target directory can be written, and the
  checkout's `.git` link cannot.

`open` and `merged` refuse to start without it, so they need Linux with `bwrap`
and user namespaces. A test runs a pull request that looks for each way out.

`cargo fetch` stays outside, because it needs the network. It compiles nothing,
runs where it does not find the checkout's own Cargo configuration, and gets
neither the caller's environment nor their home: Cargo is given `<work>/home`,
which holds downloads and no credential. A private Git dependency therefore
fails to download. It is a wrapper around the `cargo` that the existing local
worker runs, not a second worker.

## What it does with a pull request

1. **Import.** The pull request becomes one change: its head tree against its
   merge base with the branch.
2. **Plan.** `continuum-planner` applies it exactly to the base. If that is
   refused, Git's three-way merge is tried, which is what the author's agent
   would do to rebase. A clean result is validated and marked `rebased`. If Git
   conflicts too, the decision is `conflict` and nothing runs.
3. **Scope.** `continuum-affected` picks the members to validate. The record
   also holds how many it would pick if files no member owns were ignored. That
   number is for comparison and changes nothing.
4. **Validate.** The production pool and scheduler, one slot, policy
   `shadow@2`: `cargo fmt --check`, `cargo check --all-targets` on the scope,
   and `cargo test` on the members that own a changed file.
5. **Decide.** The production gate reads the evidence. For a live pull request
   the branch is fetched again: if it moved, the decision is `stale` and the
   change is validated again, up to three times. Otherwise it is `promote`,
   and the run stops there.

`shadow@2` is not Rusty Mill's gate. GitHub's `required-gate` runs clippy and
nextest with all features, on Linux and Windows, over the crates its own planner
picks. Shadow mode builds default features on Linux only, compiles more crates
and tests fewer.

## The run of 2026-12-24

One 4-CPU cloud container, Rust 1.98.1, warm third-party dependencies, one slot.
Records and report are pinned in `crates/continuum-shadow/fixtures/2026-12-24/`,
and a test checks that the records still give the report. The live run was
restarted once from the beginning, after its dependency cache was found to be
built with the wrong flags. The partial records from before that are not used.

**This run was not sandboxed.** It used `shadow@1`: the same checks, run as root
with the container's network. The checks' environment held no tokens, but a pull
request's code could have reached the network and the parent process. Codex found
this on PR #75, and the sandbox was added afterwards. A later read of the added
code in all 28 validated pull requests found none that looks for credentials or
contacts an outside host. All 28 came from branches of Rusty Mill itself, not
forks. That was a pattern search and a read of its matches: it does not cover
unchanged code or dependencies, and no network record was kept to confirm it.

Two of the same pull requests were then run in the sandbox, at the same heads on
a newer `main`: #2559 would promote again (294 s, 390 s before), and #2591,
refused below, would promote (261 s). Those two results are not in the pinned
records, and they predate the separate home for downloads.

**Live, 02:43 to 04:05 UTC.** All 20 open pull requests on `main` at `fcd53dd7`.

| Decision | Count | GitHub's required check on the same head |
|---|---|---|
| would promote | 15 | 14 passed, 1 not finished when read |
| conflict | 4 | passed on the head, but GitHub also reports each as unmergeable |
| refuse | 1 (#2591) | passed |

**Paired, 04:06 to 05:04 UTC.** The last 12 pull requests the queue merged: 10
would promote (2 after a clean rebase) and 2 were refused (#2569, #2573).

### The three refusals

None of them shows a fault that the pull request introduced and GitHub missed.

- **#2591**: `auto_falls_back_to_fusermount3_when_the_namespace_path_fails`
  expects mounting over a plain file to fail. Checks here run as root, where
  `fusermount3` does mount over a plain file (reproduced separately). It passes in
  the sandbox, where checks are not root and there is no `/dev/fuse`.
- **#2569 and #2573**: the `gallery` example of `rusty_render_host` did not
  compile without the `softbuffer` feature, because its `required-features` line
  was missing. The fault was already on `main` at both bases. #2573 changes only
  a document. #2546 added the line. A gate that builds all features cannot see it.

So the check policy, not the scheduling, is where the two systems disagree. A
gate for stage 2 has to run what `required-gate` runs, on the hosts it runs on.

### Against the M5 comparison

The same rules, on the 10 paired pull requests that would promote:

| Criterion | M5, 10 ms run | Real pull requests | Status |
|---|---|---|---|
| overhead: p50 at most 2x the zero-overhead estimate | 824 and 837 s against 584 s | 369 s against 321 s | met |
| tail latency: p95 at most 18 784 s | 1996 and 2025 s | 683 s | met |
| redundant work: at most 1.0 per change | 0.67 | not measured | open |
| correctness | met on the exact run | nothing was landed, so not tested | not re-tested |

On those 10, GitHub's queue took p50 636 s and p95 1099 s from the final queue
entry to the merge. The Converge figures are an estimate: measured preparation
and validation costs, served one at a time in the real arrival order. It is not
a race between equals, because the checks differ as described above. The two
refused pull requests are left out of both sides, and one of them is the slowest
of the 12 on GitHub (#2569, 7841 s). With 10 values, p95 is the largest one.

### What real pull requests showed that M5 could not

- **Affected scopes hardly ever apply.** 27 of 28 validations covered all 331
  members, because the scope rule widens to everything when a file belongs to no
  member or is a workspace input. Rusty Mill's changes nearly always carry a
  `changes/*.md` note, a script or a lock file edit. Ignoring files no member
  owns, 13 of the 28 would select a p50 of 15 members. That is not safe
  to assume: scripts and workflows are such files too. It needs a declared list of
  inert paths.
- **Full validation is affordable here, but not in parallel with a moving
  branch.** A validation took p50 306 s live. Landing any of the 15 would have
  made every later one stale. `main` did not move during the live run, so the
  zero `stale` decisions say nothing about how often that happens.
- **Preparation is cheap.** p50 13 s live and 17 s paired, about 5% of a
  validation, in a repository of 331 members.

## Limits

- Two short cohorts from one day, one run each, on one host.
- Merged pull requests are survivors: each had already passed GitHub's gate, so
  the paired cohort cannot show Converge catching a bad change.
- Decisions were compared with GitHub's by hand for the refusals only.
- CPU and money were not compared. In the sandbox a check's peak memory is not
  measured either.
- A test that needs the network or a device fails or skips in the sandbox.
- Converge's own `git` still reads a checkout after its checks have run in it.

## What this does and does not settle

Stage 1's timing data now exists. It does not start stage 2, which still needs
every precondition in [m5-comparison-v1.md](m5-comparison-v1.md) confirmed by a
person. This run leaves three of them open: redundant work is unmeasured on real
pull requests, `shadow@2` is not equal to `required-gate`, and Rusty Mill's
ruleset does not require branches to be up to date, so the #916 path would hold
at `BaseUnenforced`.

## Root edits for owner reconciliation

The root `Cargo.toml` gains the `crates/continuum-shadow` member and `Cargo.lock`
its entry. Both files belong to the sibling project.
