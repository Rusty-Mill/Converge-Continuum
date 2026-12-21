# M5 comparison and staged rollout recommendation v1

Mill Board #924 (M5). One read-only report sets Converge's M5 trials beside
the GitHub merge-queue baseline, evaluates go/no-go criteria that were fixed
in code before the last run, and gives a staged recommendation for a
controlled Rusty Mill pilot. Code: `crates/continuum-report`.

The report authorizes nothing. It changes no policy, ref, ruleset or card.
The decision on any stage is Nano's.

## Reproduce

From the workspace root:

```bash
cargo run --locked -q -p continuum-report | diff - crates/continuum-report/fixtures/report.txt
cargo test --locked -p continuum-report
```

It runs in about 2 s in a debug build. The test
`report_reproduces_its_pinned_fixture` checks the same bytes.

## Inputs, kept apart

| Section | Source | Kind | How it is pinned |
|---|---|---|---|
| 1 | #919 frozen baseline: the #991 `rusty-mill-2026w50` cohort, 208 merged PRs, GitHub merge queue | deterministic, observed | `Frozen::load` refuses any byte that differs from its manifest pins |
| 2 | #922 policy experiment: the holdout seeds over the real #920 scheduler | deterministic, estimated (a simulation) | re-run from the frozen baseline on every report |
| 3 | #923 scale, failure and recovery matrix on one cloud host | experimental, observed | the run's own report file, copied into `fixtures/` and pinned by SHA-256 and `Source` in `MATRIX_RUNS` |

Sections 1 and 2 give identical bytes on every run. Section 3 cannot be
re-run byte for byte, because its timings are wall time, so the report reads
the pinned files and never regenerates them. A changed file is refused. To add
a run, run the #923 example, copy its output into `fixtures/`, and add its
digest and source to `MATRIX_RUNS`.

Every run's `Source` says what it can show. The 0.5, 2 and 10 ms timing
runs are `Historical`: they predate #59's fault-observation corrections (`1c38ce2`).
Their correctness rows do not establish that a partition's update was sent
before the remote went unreadable, that a restart interrupted an executing
lease, or that the lost lease's own late result was the one discarded. Their
timings stand; their "correct" counts are not correctness evidence. Only an
`Exact` run of the corrected matrix counts, and only for rows that report its
full predicate set (`matrix::corrected_checks`: 10 per trial, 11 for
`stale-ref`, `partition` and `lost-lease`, 12 for `restart`). The fourth
pinned run, `m5-matrix-923-12-2-500-exact-7837370.md`, is that `Exact` run:
the corrected matrix at main `7837370`, after #59 merged.

## Metrics and where each comes from

| Card metric | Baseline (section 1) | Simulation (section 2) | Matrix (section 3) |
|---|---|---|---|
| p50/p95 integration latency | `integration_latency`, first queue entry to merge, with 95% bootstrap intervals (2000 resamples, seed 924) | pooled latency, arrival to passing evidence | arrival to `Confirmed` |
| Validated integrations per hour | merged PRs over the 168 h window, and the busiest hour | not given (fixed job lists) | integrations per workload hour over the trial's makespan |
| Redundant work | queue anchor runs beyond each PR's first, CI re-runs | wasted (aborted) run time | validations beyond one per change |
| Compute cost | runner-seconds of first-attempt CI execution; money not recorded | not given | slot utilization and host ms per validation and promotion; CPU, memory and money not measured |
| Rework | head rewrites, commits after review, queue ejections (observed); replay resolution paths (estimated) | not modelled | agent rebases |
| Regressions and policy violations | failed queue anchor runs; post-merge regressions not recorded by source | scheduler invariant violations | correctness checks from Git and the journal |
| Fairness | p95/p50 ratio, final queue wait | max wait, per-seed p50 spread, guardrail trips | longest slot wait |

Throughput on both sides is bound by arrivals, not by capacity, so
integrations per hour describes the load more than either system.

## Criteria

`verdict::criteria` evaluates four criteria over the least-compressed matrix
run, the one where uncompressed host overhead distorts latency the least:

| Criterion | Rule | Why |
|---|---|---|
| correctness | an exact-source run of the corrected #923 matrix covers every shape and fault and passes every check; no #923 trial fails in any run; no #922 run breaks a scheduler invariant | the minimum for touching a real repository at all |
| overhead | fault-free latency p50 at most 2x the zero-overhead estimate on the same workload | Converge's own cost should not dominate the gate time it orchestrates |
| tail latency | fault-free latency p95 at most the merge queue's observed p95 | descriptive pairing by name only; not a causal comparison |
| redundant work | fault-free redundant validations per change at most 1.0 | at most one stale revalidation per change, at most double the queue's one anchor run per PR |

Correctness has three outcomes: met, not met (something failed) and
insufficient (nothing failed, but the evidence it needs is absent).
Insufficient is not a pass. The timing thresholds were set after reading the
published #923 rows at 0.5 and 2 ms per workload second, and before the 10 ms
run below was taken.

## Recommendation

`verdict::stages` maps the criteria to three stages:

1. **Shadow.** Read-only on Rusty Mill: import PRs, plan and validate in
   Converge's own worktrees, and record what it would have done beside the
   merge queue. No ref writes and no board moves. Needs correctness met.
2. **Promoting pilot.** A named PR subset lands through the #916 GitHub
   native merge path with exact-head evidence. Needs every criterion and every
   precondition below, each confirmed by a person. The report can only say
   `GO IF`: a stage that writes refs is never a plain go.
3. **Autonomous Level 3, or replacing Git.** Not proposed. No M5 evidence
   bears on it, and `continuum-authority` refuses Level 3.

Preconditions for stage 2, which no offline data can show:

- stage 1 results on real Rusty Mill PRs at real time scale meet the same
  criteria;
- a strict required-checks ruleset on the target branch, so the #916 merge
  path is not held at `Hold::BaseUnenforced`;
- Nano's explicit permission for the pilot, its repository, branch, PR subset
  and duration;
- the GitHub merge queue stays the rollback path, and the only path for PRs
  outside the subset;
- authority stays at Level 2 or below.

## Results (`fixtures/report.txt`)

**Section 1, the merge queue (deterministic, observed).** 208 merged PRs in
168 h. Integration latency p50 598 s (95% 577 to 642), p95 18 784 s (95%
7 384 to 32 158), max 538 093 s. 1.24 merges per hour on average, 11 in the
busiest hour. 0.11 queue anchor runs beyond the first per PR. 768 734
runner-seconds of first-attempt CI execution over 957 runs. Rework: head
rewrites in 5 PRs, commits after review in 104, 87 queue ejections in 67.
12 failed anchor runs in 11 PRs were caught before merge.

**Section 2, policy simulation (deterministic, estimated).** As #922
reported: no realistic treatment passed every guardrail, so the #920
baseline stays. `cost-oracle` is a candidate only because it knows exact
costs: it bounds what a cost predictor could gain (a 12% to 21% lower
stressed median on synthetic workloads, nothing on the real cohort).
`speculative` and `footprint-first` are rolled back. No run broke a scheduler
invariant.

**Section 3, the matrix (experimental, observed).** This thread added a third
run, at 10 ms per workload second (`… -- 923 12 2 10000`, about 75 minutes on
an otherwise idle 4-CPU cloud container, 2026-12-20). There the host overhead
reads as about 27 workload s per validation and 32 per promotion, against
about 600 and 700 at 0.5 ms.

| Scale | Trials reporting all (pre-correction) checks passed | Fault-free latency p50 obs / est (s) | Fault-free p95 (s) | Redundant validations per change |
|---|---|---|---|---|
| 0.5 ms | 12/12 | 6490, 4965 / 584 | 16 521, 21 303 | 1.75, 1.75 |
| 2 ms | 12/12 | 1465, 988 / 584 | 5555, 4395 | 1.08, 1.00 |
| 10 ms | 12/12 | 824, 837 / 584 | 1996, 2025 | 0.67, 0.67 |

(Disjoint first, then overlapping.) As compression falls, observed latency
approaches the zero-overhead estimate, which is what a fixed overhead does.
Redundant validation falls too, because fewer bases move while a validation
runs. It is still about six times the merge queue's 0.11 extra anchor runs
per PR. Those 36 trials report every check passing, but the checks predate
#59's corrections, so they are not correctness evidence (see Inputs).

**The exact-source run (correctness evidence).** The corrected matrix at main
`7837370` (`… -- 923 12 2 500`, about 5 minutes, 2026-12-21). All 12 trials
integrate every change and pass the full corrected predicate set: 10 checks
for `none` and `repeated-delivery`, 11 for `stale-ref`, `partition` and
`lost-lease`, 12 for `restart`. Its fault-free latencies (p50 3642 and
5841 s) fall within the historical 0.5 ms run's range. Its `restart` rows are
much slower (p50 about 21 to 27 thousand s, 92% utilization, about 23
thousand s of slot wait), because the corrected restart lands while an
attempt is executing and that lease must expire with #59's larger headroom.
That is a fault row, so it enters no timing criterion.

**Criteria.** Correctness is met from the exact-source run: 12 of 12
shape-fault cells, no failed trial in any run, no #922 invariant violation.
Overhead, tail latency and redundant work are met on the historical 10 ms
timings. As Nano asked, only the decision condition was remeasured; the
timings come from the pre-correction matrix code, with its smaller lease
headroom. The tail-latency pairing is by name only: the
matrix p95 is the largest of 12 values on a resampled workload, and the merge
queue's is over 208 real PRs.

**Recommendation.**

- **Stage 1, shadow: GO.** Correctness evidence from the corrected matrix
  holds, and the stage writes nothing.
- **Stage 2, promoting pilot: GO IF** every precondition above is confirmed
  by a person, the first being stage 1 results on real Rusty Mill PRs at real
  time scale. The criteria are met only on synthetic, time-compressed runs on
  one host.
- **Stage 3: NO-GO.** Not proposed.

The regression `the_historical_fixtures_cannot_produce_go` keeps the old
runs from ever giving GO by themselves.

Nothing here activates anything live.

## Limits

1. **No causal claim.** The matrix workload resamples the cohort's sizes,
   costs and arrivals. It is not the cohort's PRs, and the host, time scale
   and policy all differ from GitHub's. The nine #919 declared confounders
   apply to every pairing.
2. **No claim that Converge can replace Git or the merge queue.** Git stays
   the source authority, and every stage keeps the merge queue as the
   rollback path.
3. **Fixed host overhead.** About 0.3 s per validation prepare and about
   0.35 s per promotion is not time-compressed in the matrix (#923). At
   0.5 ms per workload second it reads as about 600 and 700 workload seconds,
   at 10 ms as about 30 and 35, so compressed latencies overstate it.
4. **Single runs.** Each matrix cell is one run of 12 changes on one 4-CPU
   cloud host, so its p95 is its largest value. Fault rows differ within
   run-to-run spread, and no interval is given for them.
5. **The simulation is a model.** #922 has no contention model and only
   validation jobs.
6. **Compute cost** is runner and slot time only. Neither source records CPU,
   memory or money.
7. **Regressions.** The GitHub sources do not record post-merge regressions.
   The matrix checks content and history, not semantic correctness.

## Files

| Path | Role |
|---|---|
| `crates/continuum-report/src/baseline.rs` | per-record cohort figures, percentiles and intervals |
| `crates/continuum-report/src/experiment.rs` | #922 holdout per condition and arm |
| `crates/continuum-report/src/matrix.rs` | pinned #923 report parser |
| `crates/continuum-report/src/verdict.rs` | criteria, stages, preconditions |
| `crates/continuum-report/src/render.rs` | the text report and its limits |
| `crates/continuum-report/fixtures/` | pinned matrix runs and `report.txt` |

**Root edits for owner reconciliation:** the workspace `members` line in
`Cargo.toml` gains `crates/continuum-report`, and `Cargo.lock` gains its
entry. Nothing else at the root.
