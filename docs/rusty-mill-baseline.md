# Rusty Mill baseline

M0 starts with change footprint. The tool summarizes Git's numstat output as
changed paths, binary paths, lines added, and lines deleted. These counts
describe the size of a change. They do not measure quality or effort.

## Reproduce the pilot

The sample is [Rusty Mill PR #1566](https://github.com/Rusty-Mill/rusty_mill/pull/1566).
Use a Rusty Mill clone containing both commits and run this from the
Converge-Continuum checkout in Bash or Git Bash. Adjust the clone path as needed.

```bash
set -o pipefail
git -C ../rusty_mill -c core.quotePath=true diff \
  --numstat --no-renames --no-ext-diff --no-textconv \
  70013fd26cb1214d5543379f20d79c6d239df972 \
  d7c843e52a4f1206d7c1595d224a2af78165c7fb |
  cargo run --locked --quiet -p continuum-baseline
```

The pilot used Git 2.56.0.windows.4 and returned:

```text
paths=3
binary_paths=0
lines_added=345
lines_deleted=8
```

Each numstat row counts as one path. Disabling rename detection means a rename
appears as a deletion and an addition. Binary rows count toward paths but have
no line counts. The CLI expects standard, newline-delimited numstat. Its
synthetic fixtures cover mixed text and binary changes, an empty diff, and
malformed input.

## Collect the baseline cohort

1. Freeze a UTC cutoff and take the 20 most recent PRs merged into Rusty Mill
   `main` on or before it. Keep the manifest ordered by merge time, with PR
   number as the tie-breaker. Retain docs-only and empty changes.
2. For each PR, record its URL, merge commit and first parent, Git version,
   raw numstat, and the four CLI totals. Record unavailable input and the reason.
3. Record PR creation and merge timestamps in UTC and compute elapsed hours.
   Keep missing timestamps explicit. Publish the cohort size, missing counts,
   and median and range of each metric with the raw captures.
4. Recompute at least one sample independently from the pinned commits.
   When comparing later cohorts, reuse the same definitions and show
   footprint alongside elapsed time so differences in change size stay visible.
