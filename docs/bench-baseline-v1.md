# Frozen baseline, matched workloads and comparator v1

`crates/continuum-bench` is the contract M5 policy trials are measured
against (Mill Board #919). It freezes the references that already exist,
generates matched synthetic workloads from them with a pinned seed, and sets a
trial's metrics beside the baseline. It measures nothing new and recaptures
nothing.

## Reproduce the reference metrics

From the workspace root:

```bash
cargo run --locked -q -p continuum-bench -- reference | diff - crates/continuum-bench/fixtures/reference.txt
cargo run --locked -q -p continuum-bench -- workload 919 24 2 | diff - crates/continuum-bench/fixtures/workload-919-24-2.jsonl
cargo test --locked -p continuum-baseline --test m0_samples
```

Both commands take the workspace root as an optional last argument. The tests
`frozen_baseline_reproduces_its_reference`, `pinned_workload_reproduces_byte_for_byte`
and `pinned_m0_samples_reproduce_their_audited_footprints` run the same checks.

## What is frozen

| Reference | Pin | Where |
|---|---|---|
| M0 cohort (#889, contract #891): 20 merged Rusty Mill PRs up to 2026-11-08T19:21:24Z | manifest sha256 `584168c0…`, archive sha256 `06461904…` | Kept where #889 accepted it. Not in this repository; pinned by digest only and reused unchanged |
| M0 reproduced samples #1566 and #1551 | `samples.tsv` sha256 `df167ee3…`; raw numstat sha256 `611e5db1…` and `03636090…` | `crates/continuum-baseline/fixtures/m0-2026-11-08` |
| Enrichment dataset (#991) `rusty-mill-2026w50`, a separate cohort | `manifest.json` sha256 `f9257e7f…` | `crates/continuum-history/fixtures/rusty-mill-2026w50` |
| Replay (#992) over that dataset | `manifest.json` sha256 `0f39f952…` | `crates/continuum-replay/fixtures/rusty-mill-2026w50` |

Loading refuses any byte that differs from its pin. The two M0 captures were
re-derived from Rusty Mill with the contract's exact command
(`git -c core.quotePath=true diff --numstat --no-renames --no-ext-diff --no-textconv <first_parent> <merge>`,
git 2.43.0). They match the digests #891 audited byte for byte, and the pinned
M0 CLI's stdout matches the audited stdout digests too. This is a reproduction
of existing samples, not a recapture: the other 18 cohort rows are not in this
repository, and no summary of them is invented here.

## Baseline series

`Frozen::series` holds every `continuum-history` metric of the enrichment
dataset, unchanged (definitions in [history-ingest-v1.md](history-ingest-v1.md)),
plus one estimated metric from the replay:

- `pr_elapsed` (creation to merge) and `integration_latency` (first merge-queue
  entry to merge) are different metrics with different event boundaries. They
  never share a row.
- **Observed rework**: `head_rewrites`, `commits_after_review`,
  `queue_ejections`. Observed events whose cause is not recorded.
- **Estimated rework**: `resolution_paths_last_premerge`, the paths a PR's
  change shares with the mainline at its last pre-merge revision under exact
  path-level application (0 when it applied). A counterfactual: Git's textual
  merge integrated all of them.

A metric is identified by name, unit and provenance (`observed` or
`estimated (method)`), so observed and estimated values never pair. A metric
one side lacks is shown as `absent`, never as zero. Missing values keep their
reasons.

## Pinned conditions

Every series carries its `Conditions`: the cohort pin, the workload pin (none
for the historical cohort), the integration policy, the environment, and the
exact commands. The baseline records what the sources show and writes
`not recorded by source` for the rest (required checks, batching, runner
type). It does not guess them.

## Matched workloads

`workload <seed> <changes> <shared_paths>` writes two workloads that differ
only in path overlap. Each change has the same arrival time, footprint size
and merge-gate cost in both:

- **disjoint**: no two changes share a path;
- **overlapping**: each change's first `min(shared_paths, size)` paths are the
  same hot paths, so every pair of non-empty changes overlaps.

Sizes, costs and arrival gaps are resampled with replacement from observed
baseline values: footprint = paths of each single replayed change; merge-gate
cost = first-attempt `ci_execution` of `merge_group` runs (an upper bound);
arrival gap = seconds between consecutive PR creations. Draws use SplitMix64,
whose output is fixed by its definition, with rejection sampling so indices
are unbiased. The header line pins the generator version
(`continuum-bench/workload/v1`), seed, sizes, source pin and overlapping-pair
counts. A trial pins the workload by the sha256 of the whole file.

## Comparator

`compare(baseline, trial)`:

- refuses a different cohort pin or a different workload pin;
- pairs rows by metric id, and gives the p50 difference only when both sides
  have values;
- lists every differing condition: policy keys as the **treatment**,
  environment keys and commands as **confounders**;
- always prints the declared confounders below.

The deltas are descriptive. They support no speedup, cost or causal claim.

A trial that ran a generated workload pins it as `Matched::pin(shape)`
(`workload:<seed>-<changes>-<shared>/<shape>`, the pair's sha256), so the two
shapes never compare. The historical series ran no workload, so `compare`
refuses it beside such a trial; `Frozen::series_for(workload, shape)` is the
same series pinned to a workload drawn from this baseline (and `None` for any
other source). The pin is a pairing key, not a claim that the cohort ran the
workload. The #923 matrix (`scale-matrix-v1.md`) uses it.

## Declared confounders

1. Calendar: the enrichment covers one week (2026-12-07 to 14); M0 covers its
   own window.
2. Survivorship: both cohorts are merged PRs only.
3. M0 sampling: the latest 20 merged PRs, not chosen for representativeness.
4. Policy drift: required checks and CI configuration were not captured per PR.
5. Runner variance: hosted-runner type, load, cache and cost are not recorded.
6. Event boundaries: PR elapsed time includes development and review; it is
   not integration latency.
7. Rework causes: head rewrites and queue ejections are observed, their causes
   are not.
8. Counterfactual replay: trials at revisions before a head was committed use
   content not yet written.
9. Synthetic workloads: generated changes resample observed sizes and costs;
   their paths are not real files.
