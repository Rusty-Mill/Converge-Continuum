# Scale, failure and recovery matrix, version 1

Deliverable for Mill Board #923 (M5). A repeatable matrix that drives a frozen
matched workload (#919) through the M4 slice (#918) on local workers, injects
one fault per trial, checks correctness from Git and the journal, and reports
observed timings beside an estimate from the same workload. The policy is
deterministic and not adaptive: adaptive policies are #922's trials. It amends
no approved decision and changes no production code: the matrix is a test
harness and an example, plus a pairing helper in `continuum-bench`.

## Runbook

```sh
# The matrix, asserted on correctness (6 changes, 0.25 ms per workload second)
cargo test --locked -p continuum-slice --test m5_matrix
# Every fault on both shapes, timed, with the bench series and comparisons
cargo run --locked --release -p continuum-slice --example m5_matrix -- 923 12 2 500
```

The example's arguments are `seed changes shared_paths us_per_s` (defaults
`923 12 2 500`). Trials run one after another; the default takes about five
minutes on the cloud container. Needs only the pinned toolchain, Git and `sh`
(Git for Windows provides it on Windows CI). Each trial lives in its own
temporary directory and removes it.

## Files

| Path | Role |
| --- | --- |
| `crates/continuum-slice/tests/matrix/mod.rs` | Driver, faults, correctness checks, estimate, bench series |
| `crates/continuum-slice/tests/m5_matrix.rs` | One test per fault, correctness only; comparison test |
| `crates/continuum-slice/examples/m5_matrix.rs` | Runs the full matrix and prints the report |
| `crates/continuum-slice/tests/slice/mod.rs` | M4 harness, now with `Setup` (slots, attempts, allowance, worker wrapping), `validation_with` (caller-stated requirements) and `define_delivered` (identical request delivered n times) |
| `crates/continuum-bench/src/{workload,frozen}.rs` | `Matched::pin(shape)`, `Matched::get(shape)`, `Frozen::series_for(workload, shape)` |

**Root edits for owner reconciliation:** `Cargo.lock` gains `continuum-bench`
in `continuum-slice`'s dependency list. Nothing else at the root.

## Workload and time scale

`continuum-bench` generates the matched pair `workload <seed> <changes>
<shared>` from the frozen baseline (sizes, gate costs and arrival gaps
resampled from `rusty-mill-2026w50`). Each trial runs one shape; its series pins
`workload:<seed>-<changes>-<shared>/<shape>` with the pair's sha256, so the two
shapes never compare with each other.

Workload seconds are compressed: change *i* arrives at `arrival_s × us_per_s`
µs after the start, and its one required check (`gate`) verifies that its
content is in the candidate, then sleeps `gate_cost_s × us_per_s` µs. Observed
host durations are divided by the same factor and reported in workload seconds.
**Converge's own host overhead is not compressed**, so at 500 µs per second
every host millisecond reads as two workload seconds. The report therefore
also gives the overhead in host milliseconds per validation and per
integration.

Each workload path gets the content `change <i> rev <r>`. A change with no path
writes one marker file of its own (`c<i>/.marker`), which keeps the overlap of
the pair unchanged.

## Policy under trial

Serial exact-head integration, two validation slots on two local workers,
three attempts per job:

1. On arrival the agent commits its change on the branch as it stands; Converge
   imports it, defines `T-<i>` requiring `gate`, plans it, materializes its
   group, binds the inputs to the exact candidate and submits it to the pool.
2. A verified validation whose base is no longer the head goes round again:
   its transaction is redefined on the head with the same change; if the
   planner reports `Conflict` (a hot path moved), the agent rebases (a new
   commit) first.
3. One promotion at a time, earliest arrival first among those verified on the
   head: gate the recorded evidence, a grant from the lead, an independent
   approval, the intent, then compare-and-swap with read-back. `Confirmed`
   fetches the head and records the job integrated; `Diverged` fetches and
   revalidates; an unknown outcome is recovered from the remote.

## Faults

| Fault | Injected | Expected |
| --- | --- | --- |
| `none` | nothing | reference row |
| `restart` | after the second integration, once an attempt is executing: journal reopened, pool and projections rebuilt, tasks resubmitted | same job ids; in-flight attempts wait out their lease and run again; jobs rebuilt equal the live ones |
| `lost-lease` | `worker-1` holds its first assignment past the lease, then returns late | lease expires, the job is aborted and runs on a worker again, the late result is discarded |
| `stale-ref` | after the first integration an external commit is pushed to the remote | the next promotion diverges, Converge follows the remote and revalidates; the external commit stays |
| `partition` | at the second promotion the update lands, the reply is lost, and the next 3 remote reads fail (counted, not timed, so it holds on any host) | recovery reads the remote back after it heals: `Confirmed`, nothing resent |
| `repeated-delivery` | every commit, definition, submission, pool step, promotion and integration record delivered twice | same change, version and job; a confirmed operation refuses a second send; the second integration record is a `Duplicate` |

## Correctness, checked on every trial

From Git, the journal and the admission log, not from the driver's own state:

- every change integrated, one integrated job per change;
- no inputs validated twice (one passing run per job); a validation that fails
  for good aborts the trial (equal inputs are one job, so it would only fail
  again);
- the remote branch gained exactly one first-parent commit per integration
  (plus the external one), and one update was sent per integration;
- each path on the final head holds the content of the change integrated last
  that wrote it;
- the result equals the frozen workload (#1907): read from Git alone, the
  branch is a serial replay of the workload's changes. Leaving out the root
  and the external commit, the k-th first-parent commit writes exactly the
  paths of the k-th change to land, each holding exactly the bytes of the
  revision admitted for it, and nothing else; every change lands once. The
  admitted revision is the one the promoted validation was submitted with, so
  a wrong revision is refused even when a later change overwrites it;
- `stale-ref`: the external commit is an ancestor of the final head;
- `restart`: it happens only once an attempt is executing (after the second
  integration); every interrupted job's lease expired and the job verified; the
  jobs rebuilt from the journal equal the live ones;
- `lost-lease`: `worker-1`'s first lease (from the pool's dispatch record)
  expired, its job got a later attempt and verified, and that first lease's
  result was settled as discarded (the driver keeps every step's progress,
  draining the pool after the last integration);
- `partition`: the outage starts at the send, recovery met the unreadable
  remote at least once, and it confirmed with no second send;
- the harness retries removing a candidate worktree only when `git worktree
  remove` fails reading another worktree's `commondir` (seen on Windows CI);
  any other removal failure fails the trial. This works around, and does not
  fix, the `continuum-worktree` race tracked as card #1903;
- after the run: a replay equals the live jobs, no promotion is left
  unfinished, no event is rejected and the journal verifies.

The example lists every check by name with its outcome for each trial, and
prints the source commit it was built from (`-dirty` when tracked files
differ), so a pinned run shows what was checked and by which code.

The tests assert these and the fault's own signal (rebases on overlapping,
none on disjoint; an aborted attempt for `lost-lease`; a divergence for
`stale-ref`; a recovery for `partition`; the resubmission for `restart`).
Timings are never asserted.

## Metrics

Per change, in workload seconds unless a count:

| Metric | Provenance | Definition |
| --- | --- | --- |
| `integration_latency` | observed | arrival (commit imported) to `Confirmed` and recorded |
| `ci_queue` | observed | submission to admission of the validation that landed (admission log) |
| `ci_execution` | observed | admission to release of that validation: candidate worktree, probe, check, recording |
| `validations_per_change` | observed | distinct validation inputs run; minus one is redundant work |
| `agent_rebases` | observed | new commits the agent made because its change no longer applied |
| `integration_latency`, `ci_queue` | estimated (`workload model: FIFO, eager revalidation, zero overhead`) | integrations in arrival order, each validated on the head the moment the previous one lands: `done_i = max(arrival_i, done_{i-1}) + cost_i` |
| `ci_execution` | estimated (same model) | the workload's gate cost |

Per run: attempts by ending, utilization (busy slot time over slots ×
makespan, from the admission log), longest slot wait (starvation), and host
milliseconds spent preparing each validation and promoting each integration.

The bench `Series` carries p50 and p90 (the comparator's nearest-rank); the
report table gives p50 and p95 computed the same way.

## Comparison with the frozen baseline

`compare` refuses a trial whose workload pin differs from the baseline's, and
the historical series ran no workload. `Frozen::series_for(workload, shape)`
returns `Frozen::series` unchanged except for the workload pin, and only for a
workload generated from this baseline (its source must be the cohort pin), so a
foreign workload never borrows it. The pin is a pairing key, not a claim that
the historical cohort ran the workload. Observed rows pair with observed rows
of the same name (`integration_latency`, `ci_queue`, `ci_execution`); the
estimates never pair with observed history. Fault rows are compared with the
`none` row of the same shape: the fault is the treatment.

## Results

Two runs of the full matrix on the cloud container (Linux x86_64, 4 CPUs,
release build, git 2.43.0, 2026-12-20), workload `923 12 2` (sha256
`9135d67f…`), one after the other on an otherwise idle host. Every one of the
24 trials passed every correctness check. Each cell is one run: the numbers show
order of magnitude on this host, not a cost model. Differences between fault
rows of one run are within run-to-run spread: an earlier run of the same
`500` command (before a behaviour-neutral refactor of the driver) gave
latency p50 6974 s for `disjoint none` (6490 here) and 5570 s for
`disjoint repeated-delivery` (3768 here).

The partition in these runs was timed and began when it was armed, before
the update was sent, so those runs show the lost reply recovered without a
resend but not necessarily an unreadable remote after the send; it is now
counted in reads from the send, and checked. These runs also used a 0.5 s
lease allowance, a 1 s probe timeout and check timeouts
of twice the cost plus 1 s. The code now uses 2 s, 5 s and twice the cost plus
5 s, so the slower Windows runners don't expire healthy attempts. Only the lease
lengths change: restart and lost-lease rows wait longer for an expired lease,
and nothing else moves. Latency, queue and execution are workload
seconds; "host ms" is wall time per validation (prepare) and per integration
(promote).

**`… 923 12 2 500`** (1 workload s = 0.5 ms; about five minutes):

| shape | fault | integrated | latency p50/p95 obs | est | queue p50/p95 obs | est | exec p50/p95 obs | est | validations (redundant) | rebases | attempts | util % | max wait | correct | host ms prepare / promote |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| disjoint | none | 12/12 | 6490/16521 | 584/1284 | 6/1442 | 0/709 | 888/1654 | 482/711 | 33 (21) | 0 | passed 33 | 44 | 1442 | 9/9 | 247 / 343 |
| disjoint | restart | 12/12 | 7319/19056 | 584/1284 | 10/5196 | 0/709 | 848/1922 | 482/711 | 32 (20) | 0 | passed 32 | 53 | 5196 | 10/10 | 265 / 355 |
| disjoint | lost-lease | 12/12 | 6195/17218 | 584/1284 | 8/1230 | 0/709 | 828/1700 | 482/711 | 35 (23) | 0 | aborted 1, passed 35 | 53 | 1230 | 9/9 | 263 / 350 |
| disjoint | stale-ref | 12/12 | 5671/12223 | 584/1284 | 8/446 | 0/709 | 880/1884 | 482/711 | 38 (26) | 0 | passed 38 | 49 | 446 | 10/10 | 228 / 369 |
| disjoint | partition | 12/12 | 7512/12010 | 584/1284 | 8/1866 | 0/709 | 878/2092 | 482/711 | 33 (21) | 0 | passed 33 | 41 | 1866 | 9/9 | 257 / 347 |
| disjoint | repeated-delivery | 12/12 | 3768/18517 | 584/1284 | 6/770 | 0/709 | 1002/1682 | 482/711 | 32 (20) | 0 | passed 32 | 48 | 770 | 9/9 | 302 / 362 |
| overlapping | none | 12/12 | 4965/21303 | 584/1284 | 8/832 | 0/709 | 984/2194 | 482/711 | 33 (21) | 21 | passed 33 | 53 | 832 | 9/9 | 359 / 352 |
| overlapping | restart | 12/12 | 7128/26093 | 584/1284 | 8/4816 | 0/709 | 852/1968 | 482/711 | 32 (20) | 20 | passed 32 | 56 | 4816 | 10/10 | 383 / 354 |
| overlapping | lost-lease | 12/12 | 5199/20685 | 584/1284 | 10/1600 | 0/709 | 864/1806 | 482/711 | 32 (20) | 20 | aborted 1, passed 32 | 51 | 1600 | 9/9 | 377 / 356 |
| overlapping | stale-ref | 12/12 | 8603/23524 | 584/1284 | 6/816 | 0/709 | 924/2034 | 482/711 | 39 (27) | 23 | passed 39 | 61 | 816 | 10/10 | 353 / 387 |
| overlapping | partition | 12/12 | 8136/17621 | 584/1284 | 8/2470 | 0/709 | 826/2662 | 482/711 | 35 (23) | 23 | passed 35 | 55 | 2470 | 9/9 | 370 / 350 |
| overlapping | repeated-delivery | 12/12 | 6173/21759 | 584/1284 | 6/704 | 0/709 | 1430/2450 | 482/711 | 33 (21) | 21 | passed 33 | 54 | 704 | 9/9 | 380 / 350 |

**`… 923 12 2 2000`** (1 workload s = 2 ms; about fifteen minutes):

| shape | fault | integrated | latency p50/p95 obs | est | queue p50/p95 obs | est | exec p50/p95 obs | est | validations (redundant) | rebases | attempts | util % | max wait | correct | host ms prepare / promote |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| disjoint | none | 12/12 | 1465/5555 | 584/1284 | 1/3 | 0/709 | 610/801 | 482/711 | 25 (13) | 0 | passed 25 | 21 | 3 | 9/9 | 278 / 357 |
| disjoint | restart | 12/12 | 1151/4755 | 584/1284 | 0/1 | 0/709 | 541/786 | 482/711 | 20 (8) | 0 | passed 20 | 18 | 1 | 10/10 | 273 / 343 |
| disjoint | lost-lease | 12/12 | 1105/4626 | 584/1284 | 1/11 | 0/709 | 574/779 | 482/711 | 23 (11) | 0 | aborted 1, passed 23 | 21 | 11 | 9/9 | 264 / 349 |
| disjoint | stale-ref | 12/12 | 2059/5304 | 584/1284 | 1/661 | 0/709 | 547/796 | 482/711 | 31 (19) | 0 | passed 31 | 26 | 661 | 10/10 | 259 / 386 |
| disjoint | partition | 12/12 | 1611/4563 | 584/1284 | 1/2 | 0/709 | 605/785 | 482/711 | 26 (14) | 0 | passed 26 | 21 | 2 | 9/9 | 257 / 346 |
| disjoint | repeated-delivery | 12/12 | 1297/4000 | 584/1284 | 1/2 | 0/709 | 555/780 | 482/711 | 23 (11) | 0 | passed 23 | 19 | 2 | 9/9 | 303 / 352 |
| overlapping | none | 12/12 | 988/4395 | 584/1284 | 1/2 | 0/709 | 601/772 | 482/711 | 24 (12) | 12 | passed 24 | 20 | 2 | 9/9 | 346 / 352 |
| overlapping | restart | 12/12 | 2254/10759 | 584/1284 | 1/2516 | 0/709 | 634/775 | 482/711 | 29 (17) | 17 | passed 29 | 31 | 2516 | 10/10 | 374 / 354 |
| overlapping | lost-lease | 12/12 | 1783/6256 | 584/1284 | 1/319 | 0/709 | 557/855 | 482/711 | 27 (15) | 15 | aborted 1, passed 27 | 25 | 319 | 9/9 | 378 / 356 |
| overlapping | stale-ref | 12/12 | 2041/5380 | 584/1284 | 1/637 | 0/709 | 541/772 | 482/711 | 31 (19) | 16 | passed 31 | 26 | 637 | 10/10 | 325 / 375 |
| overlapping | partition | 12/12 | 2384/5041 | 584/1284 | 1/180 | 0/709 | 598/790 | 482/711 | 27 (15) | 15 | passed 27 | 23 | 180 | 9/9 | 374 / 356 |
| overlapping | repeated-delivery | 12/12 | 991/5514 | 584/1284 | 1/60 | 0/709 | 600/773 | 482/711 | 24 (12) | 12 | passed 24 | 20 | 60 | 9/9 | 369 / 352 |

What the runs show, and only that:

- **Correctness held under every fault.** Restart lost no job and rebuilt the
  same jobs; the lost lease was aborted once and its late result was not
  recorded; the stale ref diverged once, the external commit was kept and
  nothing was overwritten; the partitioned update was recovered as `Confirmed`
  with no second send; duplicates of every request produced one change, one
  version, one job, one update and one integration record each.
- **Observed vs estimated.** The estimate's latency p50 is 584 s. Observed p50
  is 3.8 to 8.6 thousand s at 0.5 ms per second and 1.0 to 2.4 thousand s at
  2 ms per second: the gap shrank about fourfold when the compression did,
  which is what an uncompressed fixed overhead does. That overhead is measured
  directly: about 230 to 380 host ms to prepare each validation (import,
  define, plan, materialize, bind; more on overlapping, which rebases) and about
  340 to 390 ms per promotion (gate, grant, approval, intent, CAS, read-back,
  journal replays). In the `none` rows execution p50 exceeds the gate cost by
  about 400 workload s at 0.5 ms and about 130 at 2 ms, the same fixed cost (candidate worktree,
  probe, recording) seen through two scales.
- **Redundant validation is the policy's main cost.** Serial exact-head
  revalidates every change whose base moved: 20 to 27 redundant validations for
  12 changes at 0.5 ms, 8 to 19 at 2 ms. Overlapping changes add one agent
  rebase per redundant validation (their hot paths always conflict on a moved
  head), except after the external push in `stale-ref`, which touches no
  workload path; disjoint changes never rebase.
- **Starvation.** No change starved: every change integrated. The longest
  slot waits came from restarts, where in-flight attempts wait out their lease
  (about 5 thousand workload s at 0.5 ms; 2.5 thousand for `overlapping` at
  2 ms). Utilization of the two slots was 41 to 61 % at
  0.5 ms and 18 to 31 % at 2 ms: one integration at a time leaves slots idle.
- **Against the frozen baseline** (`disjoint`, `none`): observed
  `integration_latency` p50 6490 s (0.5 ms) and 1465 s (2 ms) against 598 s for
  the GitHub merge queue; `ci_execution` 888 s and 610 s against 545 s. These
  pair by name only; the time scale, host and policy all differ and are listed
  as such by the comparator, together with its nine declared confounders.

The bench series, the comparison with `Frozen::series_for` and the fault-vs-
`none` comparisons are printed in full by the example.

## Deferred, and why

- **Adaptive policies** (batching, speculation, eager cancellation of stale
  validations) are #922's trials. This matrix fixes the reference policy they
  are measured against.
- **Mill Board**: no card is touched in the matrix; the M4 slice covers board
  reporting with the fixture board.
- **Large graph updates**: the planner runs without a graph, as in the M4
  slice; graph-scale numbers are #905's benchmark.
- **Conflict-in-meaning storms**: checks verify the change's own content only;
  semantic conflicts are covered by the M4 slice.
- **Restarts are in-process** (journal reopen), not a killed process; one host;
  workers are threads.
- **Cost**: CPU, memory and runner cost are not measured; utilization is slot
  time, and the host overhead is wall time of the driver's calls.
