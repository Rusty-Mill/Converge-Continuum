# Bounded scheduling policy experiments v1

Mill Board #922 (M5). Offline A/B trials of history-informed priority and
parallelism policies against the deterministic #920 scheduler, measured
against the #919 frozen baseline. Code: `crates/continuum-experiment`.

Nothing here changes production scheduling, the worker pool (#1900), authority
or any policy in use. A verdict is a line in a report. A live experiment needs
its own permission.

## Reproduce

From the workspace root:

```bash
cargo run --locked -q -p continuum-experiment -- report | diff - crates/continuum-experiment/fixtures/report.txt
cargo test --locked -p continuum-experiment
```

The run is deterministic (under 2 s in a debug build on a 4-core cloud container). The test
`report_reproduces_its_pinned_fixture` checks the same bytes.

## Method

`sim::simulate` drives the real `continuum_scheduler::Scheduler` in simulated
time. Every job is a one-slot validation run, so the treatment is the only
thing that changes:

- **Arrivals and costs** come from the workload. A run takes its gate cost
  whatever else is running: this report uses **no contention model**. #1933
  added one as an explicit setting and reran every arm with it; see
  [contention-model-v1.md](contention-model-v1.md) for what changes.
- **Overlap.** In `Locked` mode each footprint key is an exclusive scheduler
  lock, so overlapping jobs never run at the same time. In `Speculative` mode
  there are no locks. When a job passes, every running job that shares a key
  with it was validated against a stale base, so it is aborted
  (`Finished::Aborted`) and queued again. Its run time counts as waste.
- **Correctness is checked on every run.** Each job passes exactly once, the
  slot budget holds, locked runs never overlap, no pass is stale, and nothing
  is left waiting. A broken invariant fails the correctness guardrail.

## Protocol (fixed before the first holdout run)

| Item | Value |
|---|---|
| Baseline policy | `continuum-scheduler` v1, 2 validation slots, aging step 600 000 ms, starvation 7 200 000 ms, equal priority, exclusive lock per footprint key |
| Arms | `baseline`; `cost-oracle` (priority 3 minus the job's quartile among observed gate costs, using the exact cost: an oracle); `footprint-first` (the same rule over observed footprints: a predictor known before running); `speculative` (no locks; stale runs abort) |
| Cut points | Quartiles of the frozen history: gate cost (s) and replayed single-change footprint (paths) |
| Synthetic workloads | #919 matched pairs (`disjoint`, `overlapping`), 48 changes, 2 shared paths, pinned by their sha256 |
| Design seeds | 92101, 92102. Used while building the harness, reported, never used in a verdict |
| Holdout seeds | 92201 to 92208 |
| Historical workload | All 208 cohort PRs. Arrival is the final merge-queue entry. Cost is the longest first-attempt `merge_group` execution anchored on the PR after that entry. Footprint is the replayed single change. Keys are one token per overlapping pair the #992 replay recorded (18 pairs, sampled by the replay) |
| Loads | Arrival gaps as observed (x1) and divided by 4 (x4, a stress load) |

Pairing: in each condition, every arm runs the same workloads, and each
treatment is judged against the baseline on the same workload.

Guardrails, checked on every paired workload (thresholds in
`protocol::thresholds`):

| Guardrail | Trips when |
|---|---|
| correctness | any invariant above is broken |
| fairness: p90 latency | treatment > 110% of baseline + 60 s |
| fairness: max wait | treatment > 125% of baseline + 60 s |
| efficiency: waste | aborted run time > 5% of passing run time |

Rollback: **any trip disables the treatment** in that condition and overall,
and the baseline stays. A paired workload is a *win* when the treatment's p50
latency is at least 1% lower. A treatment is a *candidate* in a condition when
nothing trips and it wins on at least 75% of the workloads. Being a candidate
only makes a policy eligible to ask for a live trial.

## Results (holdout, `fixtures/report.txt`)

Pooled p50 latency in seconds, from arrival to passing evidence. Baseline
first, then each treatment's verdict:

| Condition | baseline | cost-oracle | footprint-first | speculative |
|---|---|---|---|---|
| disjoint x1 | 579 | 575, no effect (4/8) | 575, **disabled** (max wait) | 579, no effect (identical) |
| disjoint x4 | 1115 | 981, candidate (6/8) | 1075, **disabled** (p90) | 1115, no effect (identical) |
| overlapping x1 | 1263 | 1080, no effect (5/8) | 1242, **disabled** (p90, max wait) | 784, **disabled** (waste 56%, max wait, p90) |
| overlapping x4 | 4874 | 3842, candidate (6/8) | 4616, no effect (3/8) | 3258, **disabled** (waste 77%, max wait) |
| historical x1 | 554 | 554, no effect | 554, no effect | 555, **disabled** (p90 +50%, max wait) |
| historical x4 | 6521 | 6521, no effect | 6261, candidate (1/1) | 6555, **disabled** (waste 6.5%) |

Overall verdicts:

- **speculative: disabled.** It wins the median whenever work overlaps, but it
  wastes 34% to 90% of its run time on the synthetic overlapping workloads and
  stretches the worst wait up to almost four times the baseline's. It is
  exactly the baseline when nothing overlaps. On the real cohort it gains no
  median and worsens the tail.
- **footprint-first: disabled.** It is the only history-informed predictor
  actually available before a run. It trips the fairness guardrails on 3 of
  its 32 paired synthetic workloads. Its
  one candidate condition is the single stressed historical workload. In the
  synthetic workloads footprint and cost are drawn independently (#919), so
  footprint carries no cost signal there by construction.
- **cost-oracle: candidate, not deployable.** It knows each run's cost in
  advance. It shows that shortest-cost-first could cut the stressed median by
  12% to 21% on synthetic workloads without tripping fairness. On the real
  cohort it gains nothing. A likely cause, not checked: the 600 s aging step
  soon outweighs its three priority steps. This sets an upper bound on what building a cost
  predictor could gain. It is not a policy.
- **baseline: retained.** No realistic treatment passed every guardrail.

The report also sets the simulated historical baseline beside
`Frozen::series` with `continuum_bench::compare`. Both share the cohort pin,
and neither carries a workload pin, so the comparison runs. The simulated
`sim_*` metrics are *estimated* and the frozen ones are *observed*, so they
never pair: each is shown absent on the other side, and every differing
condition is listed. Synthetic conditions carry a workload pin
(`continuum-experiment/holdout <shape> x<n> seeds ...`, the sha256 of the
seeds' workload digests). The historical-only frozen baseline refuses them,
so each treatment is compared with its own baseline arm on the same pin. In
those comparisons the only differing condition is the policy key under trial.

## Limits and confounders

On top of the nine #919 declared confounders:

1. **No contention model.** Run cost does not depend on concurrency, so
   speculative parallelism is judged only on waste and fairness, never on
   slowed runs. With measured contention its median win on overlapping work
   disappears when each validation uses every core
   ([contention-model-v1.md](contention-model-v1.md)).
2. **Overlap in the historical workload is sampled.** Only the 18 pairs the
   #992 replay tested as `overlapping` become keys. Other real overlaps are
   invisible, so speculation's historical waste is a lower bound.
3. **Validation only.** There are no failures, retries, prerequisites or
   evidence reuse. Every job passes on its first fresh run.
4. **Arrival compression is a manipulation,** not an observed load.
5. **One historical workload.** Its win counts are 0/1 or 1/1, so it is not a
   distribution.
6. **The policy constants are untuned.** Slots, aging and starvation are one
   point. Another point could change the ranking.

## Follow-ups (not carded)

- A cost predictor, learned from pre-run features, evaluated against the
  `cost-oracle` bound with this protocol. Done in #1932: no effect, see
  [cost-predictor-v1.md](cost-predictor-v1.md).
- A contention model measured on the local worker pool, before any further
  parallelism trial. Done in #1933, for one host:
  [contention-model-v1.md](contention-model-v1.md).
- A live A/B trial of any candidate, which needs its own explicit permission.
