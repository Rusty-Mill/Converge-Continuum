# Graph and impact queries over real history, v1

Mill Board #1879, under M2 (#873), whose exit asks for graph queries on real
Rusty Mill samples and correct incremental update tests. Until now every graph,
dependency-evidence and impact test ran on synthetic workspaces
([dependency-evidence-v1.md](dependency-evidence-v1.md),
[graph-benchmark-v1.md](graph-benchmark-v1.md)). `crates/continuum-graph-history`
runs them on a pinned stretch of Rusty Mill's real mainline. It changes no
semantics of [the graph](graph-v1.md), [the evidence](dependency-evidence-v1.md)
or [the queries](impact-queries-v1.md); it only feeds them real input.

## Capture

```bash
git clone --bare --shallow-since=2026-11-15 https://github.com/Rusty-Mill/rusty_mill /tmp/rm.git
cargo run --release --locked -p continuum-graph-history -- capture \
  crates/continuum-history/fixtures/rusty-mill-2026w50 /tmp/rm.git /tmp/gh-co \
  crates/continuum-graph-history/fixtures/rusty-mill-2026w50
```

Arguments: the [history dataset](history-ingest-v1.md) (#991) whose cohort sets
the window, a local clone, a scratch work-tree path (created as a detached
`git worktree` when missing) and the output directory.

- **Mainline.** The first-parent history of the dataset's base branch, from the
  parent of the cohort's first merge commit through its last. Every cohort merge
  commit must be on it. In the pinned window that is 209 revisions and 208
  commits. Four merge commits each merged two cohort PRs, and four commits in the
  range are not cohort merges; each step records the PRs it merged (`prs`), so
  all 208 cohort PRs are present.
- **Changes.** Each commit is imported against its first parent with
  `continuum_git::import_commit`, which re-applies the transitions and requires
  the commit's exact tree. Provenance is replaced by actor `graph-history` and
  work items `pr:N`: author identities stay in Git and are not committed.
- **Metadata.** Each revision is checked out and observed with
  `continuum_deps::CargoMetadata` (clean checkout, exact `HEAD`). Cargo then runs
  once more for its raw output. The fixture keeps each member package's parsed
  fields only, with the checkout root rewritten to `/workspace`, and stores each
  distinct package once. Capture fails unless the compacted form parses to
  exactly the observed workspace, and unless every revision used the same
  analyzer. The analyzer is the Cargo the tool is given (`$CARGO` under
  `cargo run`), so the converge toolchain's Cargo 1.99.1 reads Rusty Mill
  manifests, not the 1.98.1 that Rusty Mill pins; the manifest records it.
- **Outputs.** Capture then runs the fixture (below) and writes the answers and
  report. Recapturing from the same clone reproduces the inputs byte for byte.

## Fixture

| File | Content |
| --- | --- |
| `manifest.json` | Schema, dataset, repository key, SHA-256 of the history dataset's `manifest.json`, analyzer, SHA-256 of every other file |
| `packages.jsonl` | Each distinct compacted member package, keyed by the SHA-256 of its JSON |
| `revisions.jsonl` | The mainline, oldest first: revision, merged PRs, member packages added and removed since the previous revision with metadata (or why metadata is absent), and the change's canonical bytes in hex (none for the start) |
| `answers.jsonl` | Per change: label, PRs, change id, distinct paths, components and files `impact` reached, dependents, unknowns by kind, deps' own counts (direct members, propagated members, workspace inputs, unknown paths), related earlier changes with their relations, truncation |
| `report.txt` | Totals and distributions; timings are printed by `check`, never pinned |

Loading refuses a file whose SHA-256 differs from the manifest, a package whose
key differs from its content's digest, a package delta that removes a
non-member or adds a member twice, an undecodable change, and a change whose base
is not the previous revision in the manifest's repository. `.gitattributes`
turns off line-ending conversion for the pinned files.

## Run

`run` is pure over the decoded fixture. Each step applies the change, the
containment ownership of its touched paths (from `attribute` against the
previous revision) and the component statements at its revision, then asks
`impact` and `related` about the change at that revision, with effectively
unbounded limits (depth 64, 100,000 nodes) so answers are complete.

Checks, each a hard failure:

- **Incremental equals rebuild.** Every 25 steps and after the last, the
  incremental graph equals `Graph::rebuild` of the current facts, value and text
  dump. At the end it also equals a rebuild in reverse fact order.
- **Direct owners reached.** Every member that `attribute` ties a touched path
  to directly on the result side (manifest, target source, build script or
  containment) is among the components `impact` reaches.

`check <fixture> <history>` (and the test in `tests/rusty_mill.rs`) reruns a
committed fixture offline, requires the history pin, and requires answers and
report to equal the pinned files byte for byte.

```bash
cargo run --release --locked -p continuum-graph-history -- check \
  crates/continuum-graph-history/fixtures/rusty-mill-2026w50 \
  crates/continuum-history/fixtures/rusty-mill-2026w50
```

## Findings on rusty-mill-2026w50

From the pinned `report.txt`: 310 workspace members at the start and 318 at the
end; 1,447 facts, 3,477 nodes and 6,909 edges in the final graph; the
incremental graph equals a cold rebuild at all 10 checkpoints. Per change, the
median touches 5 paths and reaches 2 components (p90 9). One change, PR 2285,
reaches 148. 56 changes reach no component.

- **Graph impact matches deps' propagation for 185 of 208 changes.** It is never
  wider. The 23 narrower ones are exactly the changes that touch workspace
  inputs (`Cargo.lock`, the root `Cargo.toml`): deps treats them as impacting
  every member, while the graph records them as unowned, as
  [dependency-evidence-v1.md](dependency-evidence-v1.md) specifies. A consumer
  that needs the conservative answer must read `Evidence`, not the graph alone.
- **Every change has an unknown path.** Rusty Mill commits a changelog fragment
  under `changes/` with each PR, outside every member. Unknowns are reported
  (`unowned`), never guessed. `uncovered` appears for every touched file because
  no test-coverage observations exist yet.
- **Relatedness.** The median change is related to 12 earlier changes in the
  window, by shared path or shared component.

Timings from one release run on the cloud container (apply about 5.5 s in
total, all rebuilds 0.2 s, all queries 0.06 s) are a single observation, not a
cost model. Apply time is dominated by restating about 310 component
observations at every revision, most of them unchanged.

## Limits

- One window of one repository; the fixture only grows by recapturing.
- No test, symbol or coverage observations: `uncovered` is always reported.
- Containment of untouched files is as fresh as the last change that touched
  them (graph projection rule from #1826).
- Capture needs network access to clone Rusty Mill; CI only reruns the
  committed fixture.
