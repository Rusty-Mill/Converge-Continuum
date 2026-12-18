# Historical moving-mainline replay v1

`crates/continuum-replay` replays a pinned [history dataset](history-ingest-v1.md)
against a local clone of its repository. Each merged PR becomes a published
change. Its closure is applied exactly, in memory, at successive revisions of
the first-parent mainline. Nothing is pushed: no ref is created, moved or
deleted, in the clone or anywhere else. The historical cohort stays as it was.
Conflicts are recorded, never resolved.

## Run

```bash
git clone --bare --shallow-since=2026-11-15 https://github.com/Rusty-Mill/rusty_mill /tmp/rm.git
git -C /tmp/rm.git fetch origin '+refs/pull/*/head:refs/pr/*'   # PR heads the clone lacks
cargo run --release --locked -p continuum-replay -- run \
  crates/continuum-history/fixtures/rusty-mill-2026w50 /tmp/rm.git /tmp/replay 6 2
cargo run --locked -p continuum-replay -- report \
  crates/continuum-history/fixtures/rusty-mill-2026w50 crates/continuum-replay/fixtures/rusty-mill-2026w50
```

`run` takes the history directory, the clone, an output directory, the most
revisions to sample per change (default 6), and the number of identical runs
per trial (default 2). It writes the replay files, `report.txt` and
`timings.txt`. `report` checks every pinned digest, refuses a history dataset whose
`manifest.json` sha256 differs from the replay's pin, and prints the report
again.
Git is read only through `git log`, `merge-base`, `rev-parse`, `cat-file` and
`diff-tree`, with the ambient `GIT_*` environment cleared.

## What is replayed

- **Location.** A PR's merge commit's first parent must be on the mainline's
  first-parent chain. Its base is `merge-base(head, merge^1)`. When that base is
  off the chain (another PR's head, say), the trial range starts at the first
  mainline revision that contains it, and the change records
  `base_on_mainline: false`. A PR that cannot be located is a gap, with its
  reason, and is not replayed.
- **Changes.** Each PR's diff from base to its final head is published as one
  change in a scratch `LocalChangeStore`, with provenance `pr:N`. Every change
  is published a second time at the end of the replay, and the run fails unless
  the ids match.
- **Singles.** Each change is applied at up to `max_revisions` evenly spaced
  revisions, from its base through the last revision before its merge. Each
  trial records the outcome and the first conflict (`path kind`). It also
  records how many of the change's paths the mainline touched since the base
  (`resolution_paths`). At the last pre-merge revision, when the merge commit's
  second parent is exactly the head, it records whether the candidate tree
  equals the historical merge tree. A batched merge group is not comparable.
- **Pairs.** Two PRs that merged one after the other and were in flight
  together (each opened before the other merged, by the recorded times, and
  the later one's base precedes the earlier one's merge) are classified `independent`, `overlapping` (shared paths) or
  `interface` (one PR's crate depends on the other's, from the `Cargo.toml`
  files at the target revision). Their closure is applied at the first PR's
  last pre-merge revision. Members apply in closure order and application
  stops at the first conflict. A conflict is `member` only when the other
  member was already applied and touches the conflicting path. Otherwise it is
  `mainline`.
- **Stacks.** A PR is stacked when a commit on its timeline contains another
  cohort PR's head but not that PR's merge. Its stacked change runs from the
  dependency's head to that commit and requires the dependency. It is applied
  with the dependency hidden (`missing_dependency`, which must be refused) and
  with the dependency present (`stacked`), before any member of the stack has
  merged.

## Records

`manifest.json` (schema `continuum-replay/v1`) pins the history manifest digest,
the mainline (ref, first, tip, revision count), the strategy, the Git version,
the sampling, the run count and `validation: "not run"`. It also pins the sha256
of each file:

| File | One line per |
|---|---|
| `changes.jsonl` | published change: PR, variant, id, base, head, dependencies, path count, canonical sha256 |
| `trials.jsonl` | trial: subject, case, revision, outcome, closure and application ids, candidate tree, blame |
| `gaps.jsonl` | PR not replayed, and why |
| `timings.jsonl` | run of a trial: resolve and apply microseconds |

Every trial runs `runs` times, and the replay fails unless the outcome, the
closure, the application identities and the member list are the same each
time.

## Inputs and outcomes

The replay's inputs are Git objects and the PRs' heads and merge commits. No
CI run is an input. As Nano required on PR #40, a run or latest attempt that
was updated after a decision instant is an outcome, not an input. Rusty Mill
#2036 is the negative control: its failed attempt 2 started two days after the
run was created. A test replays the synthetic fixture with and without such a
run and requires identical changes, trials and report. The report's
observed-history table (head rewrites, queue ejections) sits beside the replay
outcomes, labeled as outcomes.

Each change is the PR's **final** head. A trial at a revision older than that
head's committer time uses content not yet written at that revision, so it is a
counterfactual. Such trials are flagged `head_after_revision`. In the pinned
run, 499 of 834 single trials are flagged, including #2036's trial at its base.
Committer time approximates when a head existed. A push later than the commit
is not visible.

## Pinned result: rusty-mill-2026w50

`crates/continuum-replay/fixtures/rusty-mill-2026w50` (git 2.43.0, 6 revisions,
2 runs). The test `pinned_rusty_mill_replay_reproduces_its_report` checks its
digests and regenerates `report.txt` from the records.

- 208 of 208 cohort PRs replayed; 211 changes (3 stacked); no gaps.
- Singles: 834 trials, 637 applied, 197 conflicted, 0 failed. 147 PRs were
  clean at every sampled revision. 61 needed focused resolution of p50 1 path
  (max 5).
- At the last pre-merge revision, every comparable applied candidate (143)
  equals the historical merge tree. 4 are batched merges and not comparable.
  The 61 conflicted there are paths Git's textual merge integrated, which exact
  path-level application refuses.
- Pairs: independent 133 (79 applied, 54 mainline conflicts), overlapping 18
  (6 member, 12 mainline), interface 16 (4 applied, 12 mainline).
- Stacks: all 3 refused without their dependency and applied with it
  (2263>2267, 2297>2302, 2302>2304 with three members).

`timings.txt` holds single-machine wall times. They are not a performance claim.

## Limits

- Exact path-level application (continuum-worktree): a path both sides touched
  conflicts even where Git merges the text.
- Validation was not run, so "applied" means the tree was built, not that it
  passes checks.
- Only final heads are replayed. Earlier heads, and the force pushes between
  them, are not.
- Pairs are adjacent merges only. `interface` is a Cargo.toml heuristic.
- Observed history is descriptive. There is no causal, speedup or cost claim.
  Compare replays only under the same strategy, Git version, sampling and
  history dataset.
- The clone must hold each PR's head and merge commit. A clone missing objects
  produces gaps, not guesses.
