# Worker-pool contention model v1

Mill Board #1933, a follow-up of #922
([policy-experiments-v1.md](policy-experiments-v1.md)). The #922 simulator
assumed that parallel validations never slow each other. This measures how much
they do on the local worker pool, adds that to the simulator as an explicit
setting, and reruns the #922 arms with it.

Nothing here changes the policy in use.

## Result

On a 4-core host, contention depends on how many cores one validation asks for:

- **One core each** (`-j1`, one test thread, what the simulator's demand of
  1000 CPU millis per slot states): no slowdown up to 3 at once, 4% at 4, 2.04
  times at 8. At the baseline's 2 slots nothing in #922 changes.
- **Every core each** (Cargo's defaults): 2 at once are each 1.54 times
  slower, 3 are 2.20, 4 are 2.81 and 8 are 5.88. At 2 slots the #922 overall
  verdicts hold, but **speculative parallelism loses the median gain that was
  its only benefit**, and three per-condition verdicts of `footprint-first`
  change.

## Measurement

`crates/continuum-worker/examples/contention.rs`:

```bash
cargo run --locked --release -p continuum-worker --example contention > samples.tsv
```

- **Work.** Each job is a real validation on a real `Pool` of `n` `LocalWorker`s:
  its own candidate worktree and one check, a clean offline
  `cargo test --release` of `continuum-scheduler` (no dependencies) in its own
  target directory.
- **Aligned starts.** A check waits until all `n` checks of its batch are
  ready, then times only the build and test. Worktree preparation, tree checks
  and recording are outside the time.
- **Design.** Levels 1, 2, 3, 4 and 8, two profiles, 5 rounds. Every round runs
  every batch once, in an order that rotates by round, after one discarded
  warm-up batch per profile. That is 180 timed validations.
- **Host.** Linux x86_64 cloud VM, 4 CPUs (Intel Xeon 2.10 GHz), 16 GB, kernel
  6.18.44, rustc 1.99.1, otherwise idle. Other guests took 34 of 155 547 CPU
  ticks.

Raw samples, with the source commit and host in the header, are pinned in
`crates/continuum-experiment/fixtures/contention-samples.tsv`.

| Profile | At once | Runs | Median ms | Min to max ms | Slowdown | Round medians |
|---|---|---|---|---|---|---|
| one-core | 1 | 5 | 6398 | 6311 to 6502 | 1.000 | 0.986 to 1.016 |
| one-core | 2 | 10 | 6316 | 6173 to 6398 | 0.987 | 0.965 to 0.999 |
| one-core | 3 | 15 | 6375 | 6138 to 6490 | 0.996 | 0.964 to 1.002 |
| one-core | 4 | 20 | 6629 | 6446 to 6850 | 1.036 | 1.025 to 1.063 |
| one-core | 8 | 40 | 13068 | 12523 to 13470 | 2.043 | 1.996 to 2.066 |
| all-cores | 1 | 5 | 2298 | 2236 to 2343 | 1.000 | 0.973 to 1.020 |
| all-cores | 2 | 10 | 3540 | 3438 to 3652 | 1.540 | 1.496 to 1.556 |
| all-cores | 3 | 15 | 5044 | 4847 to 5221 | 2.195 | 2.132 to 2.244 |
| all-cores | 4 | 20 | 6453 | 6016 to 7094 | 2.808 | 2.739 to 3.003 |
| all-cores | 8 | 40 | 13503 | 12621 to 13956 | 5.876 | 5.842 to 5.968 |

Slowdown is the level's median over the median alone. "Round medians" gives the
same ratio for the fastest and slowest round, so it is the spread between
repeats. Slowdowns compare only within a profile: alone, an all-cores validation
is 2.8 times faster than a one-core one.

## Model

`continuum_experiment::contention`. With `n` validations running, each
progresses at `1 / slowdown(n)` of its speed alone. The workload's gate cost is
the time alone. Whenever a run starts, passes or is aborted, every run's speed
changes.

- **The setting is explicit.** `sim::simulate_with` and `run::run_with` take a
  `Contention`: `None` or `Measured(table)`. `simulate` and `run` still mean
  `None`, and the #922 report is byte for byte the same. A series names its
  setting in its metrics' estimation method and its `simulator` condition.
- **The table is the measured medians,** in thousandths, from 1 up to the first
  unmeasured level: here 1 to 4. A policy that reaches a level outside it is
  refused, not extrapolated. Level 8 is therefore reported but not used.
- **Noise never speeds a run up.** A measured slowdown below the previous level's
  is raised to it. This flattens one-core levels 2 and 3 (0.987 and 0.996) to
  1.000.

## The #922 arms with contention

```bash
cargo run --locked -q -p continuum-experiment -- contention | diff - crates/continuum-experiment/fixtures/contention-report.txt
```

Arms, workloads, guardrails and thresholds are #922's. The model comes from the
samples only, so no choice was made on simulated outcomes. The holdout seeds are
the ones #922 already used: this restates its conclusions and is not a fresh
holdout.

**one-core:** every number at 2 slots is identical to #922, because the slowdown
at 2 is 1.000. The #922 conclusions stand as written.

**all-cores:** pooled p50 latency in seconds, #922 then with contention:

| Condition | baseline | cost-oracle | footprint-first | speculative |
|---|---|---|---|---|
| disjoint x1 | 579, 881 | 575, 862: no effect | 575, 880: **no effect** (was disabled) | 579, 881: no effect |
| disjoint x4 | 1115, 2668 | 981, 2189: candidate | 1075, 2481: **candidate** (was disabled) | 1115, 2668: no effect |
| overlapping x1 | 1263, 1263 | 1080, 1080: no effect | 1242, 1242: disabled | 784, 1270: disabled |
| overlapping x4 | 4874, 4874 | 3842, 3842: candidate | 4616, 4616: no effect | 3258, 7342: disabled |
| historical x1 | 554, 1020 | 554, 1020: no effect | 554, 1020: no effect | 555, 1026: disabled |
| historical x4 | 6521, 24485 | 6521, 24437: no effect | 6261, 24489: **no effect** (was candidate) | 6555, 29733: disabled |

What that does to each #922 conclusion:

- **speculative: still disabled, and now without its upside.** #922 said it
  wins the median whenever work overlaps (8 of 8 workloads at both loads). With
  contention it wins 3 of 8 at x1 and 0 of 8 at x4, where its median is 51%
  worse than the baseline's. Waste rises from 56% to 61% and from 77% to 87%.
  The runs it adds slow the runs that would have passed. The baseline does not
  change on these workloads, because its locks never let two overlapping jobs
  run together.
- **footprint-first: still disabled overall,** by the fairness guardrails on
  overlapping x1. Its other verdicts are not stable: disjoint x1 and x4 no longer
  trip, disjoint x4 becomes a candidate (6 of 8), and its only #922 candidate
  condition, historical x4, becomes no effect. A verdict that flips with the
  cost model is weak evidence either way.
- **cost-oracle: still a candidate, still not deployable.** Its stressed-median
  gain on disjoint work grows from 12% to 18% (8 of 8). On overlapping work it is
  unchanged at 21%, and on the real cohort it still gains almost nothing.
- **baseline: retained.** No realistic treatment passed every guardrail.

#922's absolute latencies were also too low wherever unlocked work queues: with
all-cores contention the baseline's historical x4 median is 3.8 times higher.
These remain estimates.

## Limits

1. **One host, one workload.** A 4-core cloud VM running a small, CPU-bound
   build. Validations limited by memory, disk or network, or a host with other
   cores, need their own samples. The samples do not say how a run as long as an
   observed gate (minutes) behaves.
2. **Observed gate costs come from GitHub-hosted runners,** one machine per run,
   whose type was not recorded. Applying a local slowdown to them asks "what if
   these ran on one local pool"; it is not a claim about the cohort.
3. **Uniform.** All runs at a level share one slowdown. Mixed profiles are not
   measured.
4. **Two profiles, not a prediction of which applies.** The pool does not limit
   a check's cores, so a check using Cargo's defaults behaves as all-cores
   whatever demand it states.
5. **Preparation is left out,** including the lock that serializes candidate
   worktrees. The host overhead per validation is in
   [scale-matrix-v1.md](scale-matrix-v1.md).
