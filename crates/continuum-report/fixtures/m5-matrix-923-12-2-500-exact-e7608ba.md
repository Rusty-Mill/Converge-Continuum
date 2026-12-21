# M5 matrix

- command: `cargo run --locked --release -p continuum-slice --example m5_matrix -- 923 12 2 500`
- source: e7608ba366d905ef6a4adbda075aa72e5d782529
- build: release
- git: git version 2.43.0
- host: linux x86_64, 4 CPUs
- workers: 2 local threads, one process
- workload workload:923-12-2/disjoint sha256 9135d67f2f4c8cf0
- workload workload:923-12-2/overlapping sha256 9135d67f2f4c8cf0

| shape | fault | integrated | latency p50/p95 obs | est | queue p50/p95 obs | est | exec p50/p95 obs | est | validations (redundant) | rebases | attempts | util % | max wait | correct | makespan | host ms per validation: prepare / per integration: promote |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| disjoint | none | 12/12 | 7718/17720 | 584/1284 | 8/1872 | 0/709 | 970/2238 | 482/711 | 33 (21) | 0 | passed 33 | 46 | 1872 | 11/11 | 21.8 s | 288 / 361 |
| disjoint | restart | 12/12 | 27288/55984 | 584/1284 | 526/24242 | 0/709 | 1006/2832 | 482/711 | 56 (44) | 0 | passed 56 | 91 | 24242 | 13/13 | 31.7 s | 269 / 362 |
| disjoint | lost-lease | 12/12 | 4487/27517 | 584/1284 | 12/1558 | 0/709 | 788/1982 | 482/711 | 29 (17) | 0 | aborted 1, passed 29 | 62 | 1558 | 12/12 | 21.6 s | 282 / 351 |
| disjoint | stale-ref | 12/12 | 7279/13275 | 584/1284 | 8/494 | 0/709 | 906/2006 | 482/711 | 38 (26) | 0 | passed 38 | 52 | 494 | 12/12 | 21.6 s | 253 / 379 |
| disjoint | partition | 12/12 | 3439/13200 | 584/1284 | 6/688 | 0/709 | 950/2040 | 482/711 | 32 (20) | 0 | passed 32 | 43 | 688 | 12/12 | 21.4 s | 285 / 367 |
| disjoint | repeated-delivery | 12/12 | 6335/15008 | 584/1284 | 10/852 | 0/709 | 1004/2548 | 482/711 | 34 (22) | 0 | passed 34 | 51 | 852 | 11/11 | 21.6 s | 310 / 358 |
| overlapping | none | 12/12 | 4503/22572 | 584/1284 | 10/810 | 0/709 | 1350/2566 | 482/711 | 32 (20) | 20 | passed 32 | 54 | 810 | 11/11 | 22.4 s | 398 / 359 |
| overlapping | restart | 12/12 | 33996/71781 | 584/1284 | 858/24022 | 0/709 | 1724/2018 | 482/711 | 57 (45) | 45 | passed 57 | 90 | 24022 | 13/13 | 40.2 s | 424 / 360 |
| overlapping | lost-lease | 12/12 | 5627/27679 | 584/1284 | 8/1596 | 0/709 | 920/1964 | 482/711 | 29 (17) | 17 | aborted 1, passed 29 | 61 | 1596 | 12/12 | 22.6 s | 399 / 357 |
| overlapping | stale-ref | 12/12 | 8775/24332 | 584/1284 | 8/1310 | 0/709 | 946/2018 | 482/711 | 39 (27) | 23 | passed 39 | 65 | 1310 | 12/12 | 22.6 s | 378 / 399 |
| overlapping | partition | 12/12 | 7863/16430 | 584/1284 | 6/2390 | 0/709 | 808/1774 | 482/711 | 35 (23) | 23 | passed 35 | 51 | 2390 | 12/12 | 22.0 s | 351 / 360 |
| overlapping | repeated-delivery | 12/12 | 6998/20821 | 584/1284 | 6/986 | 0/709 | 1554/3364 | 482/711 | 34 (22) | 22 | passed 34 | 61 | 986 | 11/11 | 22.3 s | 432 / 364 |
- disjoint restart: restart: 2 attempts executing, 3 validations resubmitted
- disjoint stale-ref: stale-ref: external commit pushed to the remote
- disjoint stale-ref: T-4 diverged: remote at 43fe1dc1192a; followed it and revalidated
- disjoint partition: partition: update 2 lands, its reply is lost, the next 3 remote reads fail
- disjoint partition: recovered 582b5a26ec17 as Confirmed from the remote, nothing resent
- overlapping restart: restart: 2 attempts executing, 3 validations resubmitted
- overlapping stale-ref: stale-ref: external commit pushed to the remote
- overlapping stale-ref: T-3 diverged: remote at 86cad002bae5; followed it and revalidated
- overlapping partition: partition: update 2 lands, its reply is lost, the next 3 remote reads fail
- overlapping partition: recovered e07b5574e391 as Confirmed from the remote, nothing resent

## Correctness checks

### disjoint none

- pass: every change integrated
- pass: main gained exactly one commit per integration (13 on the chain)
- pass: one update sent per integration (none resent)
- pass: main holds each path's last integrated content
- pass: main replays the frozen workload: one commit per change in landing order, writing exactly its paths and its admitted revision's bytes
- pass: one integrated job per change
- pass: no inputs validated twice (one passing run per job)
- pass: replay after the run equals the live jobs
- pass: no promotion left unfinished
- pass: no journal event rejected on replay
- pass: journal verifies

### disjoint restart

- pass: every change integrated
- pass: main gained exactly one commit per integration (13 on the chain)
- pass: one update sent per integration (none resent)
- pass: main holds each path's last integrated content
- pass: main replays the frozen workload: one commit per change in landing order, writing exactly its paths and its admitted revision's bytes
- pass: one integrated job per change
- pass: no inputs validated twice (one passing run per job)
- pass: the restart interrupted executing attempts, and each was run again after it expired and verified
- pass: restart rebuilt the same jobs
- pass: replay after the run equals the live jobs
- pass: no promotion left unfinished
- pass: no journal event rejected on replay
- pass: journal verifies

### disjoint lost-lease

- pass: every change integrated
- pass: main gained exactly one commit per integration (13 on the chain)
- pass: one update sent per integration (none resent)
- pass: main holds each path's last integrated content
- pass: main replays the frozen workload: one commit per change in landing order, writing exactly its paths and its admitted revision's bytes
- pass: one integrated job per change
- pass: no inputs validated twice (one passing run per job)
- pass: worker-1's lease expired, its job ran again and the late result was discarded
- pass: replay after the run equals the live jobs
- pass: no promotion left unfinished
- pass: no journal event rejected on replay
- pass: journal verifies

### disjoint stale-ref

- pass: every change integrated
- pass: main gained exactly one commit per integration (14 on the chain)
- pass: one update sent per integration (none resent)
- pass: main holds each path's last integrated content
- pass: main replays the frozen workload: one commit per change in landing order, writing exactly its paths and its admitted revision's bytes
- pass: the external commit was kept, not overwritten
- pass: one integrated job per change
- pass: no inputs validated twice (one passing run per job)
- pass: replay after the run equals the live jobs
- pass: no promotion left unfinished
- pass: no journal event rejected on replay
- pass: journal verifies

### disjoint partition

- pass: every change integrated
- pass: main gained exactly one commit per integration (13 on the chain)
- pass: one update sent per integration (none resent)
- pass: main holds each path's last integrated content
- pass: main replays the frozen workload: one commit per change in landing order, writing exactly its paths and its admitted revision's bytes
- pass: one integrated job per change
- pass: no inputs validated twice (one passing run per job)
- pass: recovery met the unreadable remote after the send, then confirmed without resending
- pass: replay after the run equals the live jobs
- pass: no promotion left unfinished
- pass: no journal event rejected on replay
- pass: journal verifies

### disjoint repeated-delivery

- pass: every change integrated
- pass: main gained exactly one commit per integration (13 on the chain)
- pass: one update sent per integration (none resent)
- pass: main holds each path's last integrated content
- pass: main replays the frozen workload: one commit per change in landing order, writing exactly its paths and its admitted revision's bytes
- pass: one integrated job per change
- pass: no inputs validated twice (one passing run per job)
- pass: replay after the run equals the live jobs
- pass: no promotion left unfinished
- pass: no journal event rejected on replay
- pass: journal verifies

### overlapping none

- pass: every change integrated
- pass: main gained exactly one commit per integration (13 on the chain)
- pass: one update sent per integration (none resent)
- pass: main holds each path's last integrated content
- pass: main replays the frozen workload: one commit per change in landing order, writing exactly its paths and its admitted revision's bytes
- pass: one integrated job per change
- pass: no inputs validated twice (one passing run per job)
- pass: replay after the run equals the live jobs
- pass: no promotion left unfinished
- pass: no journal event rejected on replay
- pass: journal verifies

### overlapping restart

- pass: every change integrated
- pass: main gained exactly one commit per integration (13 on the chain)
- pass: one update sent per integration (none resent)
- pass: main holds each path's last integrated content
- pass: main replays the frozen workload: one commit per change in landing order, writing exactly its paths and its admitted revision's bytes
- pass: one integrated job per change
- pass: no inputs validated twice (one passing run per job)
- pass: the restart interrupted executing attempts, and each was run again after it expired and verified
- pass: restart rebuilt the same jobs
- pass: replay after the run equals the live jobs
- pass: no promotion left unfinished
- pass: no journal event rejected on replay
- pass: journal verifies

### overlapping lost-lease

- pass: every change integrated
- pass: main gained exactly one commit per integration (13 on the chain)
- pass: one update sent per integration (none resent)
- pass: main holds each path's last integrated content
- pass: main replays the frozen workload: one commit per change in landing order, writing exactly its paths and its admitted revision's bytes
- pass: one integrated job per change
- pass: no inputs validated twice (one passing run per job)
- pass: worker-1's lease expired, its job ran again and the late result was discarded
- pass: replay after the run equals the live jobs
- pass: no promotion left unfinished
- pass: no journal event rejected on replay
- pass: journal verifies

### overlapping stale-ref

- pass: every change integrated
- pass: main gained exactly one commit per integration (14 on the chain)
- pass: one update sent per integration (none resent)
- pass: main holds each path's last integrated content
- pass: main replays the frozen workload: one commit per change in landing order, writing exactly its paths and its admitted revision's bytes
- pass: the external commit was kept, not overwritten
- pass: one integrated job per change
- pass: no inputs validated twice (one passing run per job)
- pass: replay after the run equals the live jobs
- pass: no promotion left unfinished
- pass: no journal event rejected on replay
- pass: journal verifies

### overlapping partition

- pass: every change integrated
- pass: main gained exactly one commit per integration (13 on the chain)
- pass: one update sent per integration (none resent)
- pass: main holds each path's last integrated content
- pass: main replays the frozen workload: one commit per change in landing order, writing exactly its paths and its admitted revision's bytes
- pass: one integrated job per change
- pass: no inputs validated twice (one passing run per job)
- pass: recovery met the unreadable remote after the send, then confirmed without resending
- pass: replay after the run equals the live jobs
- pass: no promotion left unfinished
- pass: no journal event rejected on replay
- pass: journal verifies

### overlapping repeated-delivery

- pass: every change integrated
- pass: main gained exactly one commit per integration (13 on the chain)
- pass: one update sent per integration (none resent)
- pass: main holds each path's last integrated content
- pass: main replays the frozen workload: one commit per change in landing order, writing exactly its paths and its admitted revision's bytes
- pass: one integrated job per change
- pass: no inputs validated twice (one passing run per job)
- pass: replay after the run equals the live jobs
- pass: no promotion left unfinished
- pass: no journal event rejected on replay
- pass: journal verifies

## disjoint vs frozen baseline

```text
series m5-matrix disjoint none
  cohort history:rusty-mill-2026w50 sha256 f9257e7f528a6023279dc4b0d8b5211bae75f6322387ea66245639e62ad6f166
  workload workload:923-12-2/disjoint sha256 9135d67f2f4c8cf09effdac47c95c02017e20f8aa386975c830c70429edb771e
  policy.fault = none
  policy.integration = serial exact-head: validate on the head, promote by CAS, revalidate stale
  policy.max_attempts = 3
  policy.slots = 2
  environment.build = release
  environment.git = git version 2.43.0
  environment.host = linux x86_64, 4 CPUs
  environment.time_scale = 1 workload s = 500 us
  environment.workers = 2 local threads, one process
  command cargo run --locked --release -p continuum-slice --example m5_matrix -- 923 12 2 500
  metric                          unit  n     n/a  missing                    p50     p90     min     max  provenance
  agent_rebases                   count 12    0    0                            0       0       0       0  observed
  ci_execution                    s     12    0    0                          970    1336     510    2238  observed
  ci_execution                    s     12    0    0                          482     644     233     711  estimated (workload model: FIFO, eager revalidation, zero overhead)
  ci_queue                        s     12    0    0                            8     610       0    1872  observed
  ci_queue                        s     12    0    0                            0     575       0     709  estimated (workload model: FIFO, eager revalidation, zero overhead)
  integration_latency             s     12    0    0                         7718    9189    1894   17720  observed
  integration_latency             s     12    0    0                          584    1016     233    1284  estimated (workload model: FIFO, eager revalidation, zero overhead)
  validations_per_change          count 12    0    0                            3       4       1       7  observed
comparison m5-matrix disjoint none (trial) vs frozen-baseline rusty-mill-2026w50 (source of workload:923-12-2/disjoint) (baseline)
  metric                          unit   base50 trial50   delta50  provenance
  agent_rebases                   count  absent       0         -  observed
  ci_execution                    s         545     970       425  observed
  ci_execution                    s      absent     482         -  estimated (workload model: FIFO, eager revalidation, zero overhead)
  ci_queue                        s           0       8         8  observed
  ci_queue                        s      absent       0         -  estimated (workload model: FIFO, eager revalidation, zero overhead)
  commits_after_review            count       0  absent         -  observed
  failed_queue_anchor_runs        count       0  absent         -  observed
  final_queue_wait                s         585  absent         -  observed
  head_rewrites                   count       0  absent         -  observed
  integration_latency             s         598    7718      7120  observed
  integration_latency             s      absent     584         -  estimated (workload model: FIFO, eager revalidation, zero overhead)
  out_of_queue                    s           0  absent         -  observed
  pr_ci_reruns                    count       0  absent         -  observed
  pr_ci_runs                      count       3  absent         -  observed
  pr_elapsed                      s       10059  absent         -  observed
  queue_anchor_runs               count       1  absent         -  observed
  queue_ejections                 count       0  absent         -  observed
  queue_entries                   count       1  absent         -  observed
  resolution_paths_last_premerge  count       0  absent         -  estimated (continuum-replay exact-path, last pre-merge revision)
  review_ready_to_merge           s        9874  absent         -  observed
  validations_per_change          count  absent       3         -  observed
differing conditions:
  treatment policy.batching: not recorded by source -> unset
  treatment policy.fault: unset -> none
  treatment policy.integration: github merge queue (merge_group runs observed) -> serial exact-head: validate on the head, promote by CAS, revalidate stale
  treatment policy.max_attempts: unset -> 3
  treatment policy.required_checks: not recorded by source -> unset
  treatment policy.slots: unset -> 2
  confounder environment.build: unset -> release
  confounder environment.ci_runners: GitHub-hosted; type and load not recorded -> unset
  confounder environment.git: unset -> git version 2.43.0
  confounder environment.host: unset -> linux x86_64, 4 CPUs
  confounder environment.replay_git: git version 2.43.0 -> unset
  confounder environment.repository: Rusty-Mill/rusty_mill base main -> unset
  confounder environment.time_scale: unset -> 1 workload s = 500 us
  confounder environment.workers: unset -> 2 local threads, one process
  confounder commands: continuum-history capture Rusty-Mill/rusty_mill main <window> <cutoff> 3 rusty-mill-2026w50 ; continuum-replay run <history> <clone> <out> 6 2 -> cargo run --locked --release -p continuum-slice --example m5_matrix -- 923 12 2 500
declared confounders:
  - calendar: the enrichment covers one week (2026-12-07..14); M0 covers its own cutoff window
  - survivorship: both cohorts are merged PRs only; abandoned work is invisible
  - M0 sampling: the latest 20 merged PRs, not chosen for representativeness
  - policy drift: required checks and CI configuration were not captured per PR
  - runner variance: hosted-runner type, load, cache and cost are not recorded
  - event boundaries: PR elapsed time includes development and review; it is not integration latency
  - rework causes: head rewrites and queue ejections are observed, their causes are not
  - counterfactual replay: trials at revisions before a head was committed use content not yet written
  - synthetic workloads: generated changes resample observed sizes and costs; their paths are not real files
Descriptive only: deltas are differences of nearest-rank p50s, not speedup, cost or causal claims.
```

### disjoint restart vs disjoint none

```text
comparison m5-matrix disjoint restart (trial) vs m5-matrix disjoint none (baseline)
  metric                          unit   base50 trial50   delta50  provenance
  agent_rebases                   count       0       0         0  observed
  ci_execution                    s         970    1006        36  observed
  ci_execution                    s         482     482         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  ci_queue                        s           8     526       518  observed
  ci_queue                        s           0       0         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  integration_latency             s        7718   27288     19570  observed
  integration_latency             s         584     584         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  validations_per_change          count       3       4         1  observed
differing conditions:
  treatment policy.fault: none -> restart
```

### disjoint lost-lease vs disjoint none

```text
comparison m5-matrix disjoint lost-lease (trial) vs m5-matrix disjoint none (baseline)
  metric                          unit   base50 trial50   delta50  provenance
  agent_rebases                   count       0       0         0  observed
  ci_execution                    s         970     788      -182  observed
  ci_execution                    s         482     482         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  ci_queue                        s           8      12         4  observed
  ci_queue                        s           0       0         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  integration_latency             s        7718    4487     -3231  observed
  integration_latency             s         584     584         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  validations_per_change          count       3       2        -1  observed
differing conditions:
  treatment policy.fault: none -> lost-lease
```

### disjoint stale-ref vs disjoint none

```text
comparison m5-matrix disjoint stale-ref (trial) vs m5-matrix disjoint none (baseline)
  metric                          unit   base50 trial50   delta50  provenance
  agent_rebases                   count       0       0         0  observed
  ci_execution                    s         970     906       -64  observed
  ci_execution                    s         482     482         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  ci_queue                        s           8       8         0  observed
  ci_queue                        s           0       0         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  integration_latency             s        7718    7279      -439  observed
  integration_latency             s         584     584         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  validations_per_change          count       3       3         0  observed
differing conditions:
  treatment policy.fault: none -> stale-ref
```

### disjoint partition vs disjoint none

```text
comparison m5-matrix disjoint partition (trial) vs m5-matrix disjoint none (baseline)
  metric                          unit   base50 trial50   delta50  provenance
  agent_rebases                   count       0       0         0  observed
  ci_execution                    s         970     950       -20  observed
  ci_execution                    s         482     482         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  ci_queue                        s           8       6        -2  observed
  ci_queue                        s           0       0         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  integration_latency             s        7718    3439     -4279  observed
  integration_latency             s         584     584         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  validations_per_change          count       3       1        -2  observed
differing conditions:
  treatment policy.fault: none -> partition
```

### disjoint repeated-delivery vs disjoint none

```text
comparison m5-matrix disjoint repeated-delivery (trial) vs m5-matrix disjoint none (baseline)
  metric                          unit   base50 trial50   delta50  provenance
  agent_rebases                   count       0       0         0  observed
  ci_execution                    s         970    1004        34  observed
  ci_execution                    s         482     482         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  ci_queue                        s           8      10         2  observed
  ci_queue                        s           0       0         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  integration_latency             s        7718    6335     -1383  observed
  integration_latency             s         584     584         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  validations_per_change          count       3       3         0  observed
differing conditions:
  treatment policy.fault: none -> repeated-delivery
```

## overlapping vs frozen baseline

```text
series m5-matrix overlapping none
  cohort history:rusty-mill-2026w50 sha256 f9257e7f528a6023279dc4b0d8b5211bae75f6322387ea66245639e62ad6f166
  workload workload:923-12-2/overlapping sha256 9135d67f2f4c8cf09effdac47c95c02017e20f8aa386975c830c70429edb771e
  policy.fault = none
  policy.integration = serial exact-head: validate on the head, promote by CAS, revalidate stale
  policy.max_attempts = 3
  policy.slots = 2
  environment.build = release
  environment.git = git version 2.43.0
  environment.host = linux x86_64, 4 CPUs
  environment.time_scale = 1 workload s = 500 us
  environment.workers = 2 local threads, one process
  command cargo run --locked --release -p continuum-slice --example m5_matrix -- 923 12 2 500
  metric                          unit  n     n/a  missing                    p50     p90     min     max  provenance
  agent_rebases                   count 12    0    0                            0       4       0       6  observed
  ci_execution                    s     12    0    0                         1350    1950     526    2566  observed
  ci_execution                    s     12    0    0                          482     644     233     711  estimated (workload model: FIFO, eager revalidation, zero overhead)
  ci_queue                        s     12    0    0                           10     646       0     810  observed
  ci_queue                        s     12    0    0                            0     575       0     709  estimated (workload model: FIFO, eager revalidation, zero overhead)
  integration_latency             s     12    0    0                         4503   17580    1929   22572  observed
  integration_latency             s     12    0    0                          584    1016     233    1284  estimated (workload model: FIFO, eager revalidation, zero overhead)
  validations_per_change          count 12    0    0                            1       5       1       7  observed
comparison m5-matrix overlapping none (trial) vs frozen-baseline rusty-mill-2026w50 (source of workload:923-12-2/overlapping) (baseline)
  metric                          unit   base50 trial50   delta50  provenance
  agent_rebases                   count  absent       0         -  observed
  ci_execution                    s         545    1350       805  observed
  ci_execution                    s      absent     482         -  estimated (workload model: FIFO, eager revalidation, zero overhead)
  ci_queue                        s           0      10        10  observed
  ci_queue                        s      absent       0         -  estimated (workload model: FIFO, eager revalidation, zero overhead)
  commits_after_review            count       0  absent         -  observed
  failed_queue_anchor_runs        count       0  absent         -  observed
  final_queue_wait                s         585  absent         -  observed
  head_rewrites                   count       0  absent         -  observed
  integration_latency             s         598    4503      3905  observed
  integration_latency             s      absent     584         -  estimated (workload model: FIFO, eager revalidation, zero overhead)
  out_of_queue                    s           0  absent         -  observed
  pr_ci_reruns                    count       0  absent         -  observed
  pr_ci_runs                      count       3  absent         -  observed
  pr_elapsed                      s       10059  absent         -  observed
  queue_anchor_runs               count       1  absent         -  observed
  queue_ejections                 count       0  absent         -  observed
  queue_entries                   count       1  absent         -  observed
  resolution_paths_last_premerge  count       0  absent         -  estimated (continuum-replay exact-path, last pre-merge revision)
  review_ready_to_merge           s        9874  absent         -  observed
  validations_per_change          count  absent       1         -  observed
differing conditions:
  treatment policy.batching: not recorded by source -> unset
  treatment policy.fault: unset -> none
  treatment policy.integration: github merge queue (merge_group runs observed) -> serial exact-head: validate on the head, promote by CAS, revalidate stale
  treatment policy.max_attempts: unset -> 3
  treatment policy.required_checks: not recorded by source -> unset
  treatment policy.slots: unset -> 2
  confounder environment.build: unset -> release
  confounder environment.ci_runners: GitHub-hosted; type and load not recorded -> unset
  confounder environment.git: unset -> git version 2.43.0
  confounder environment.host: unset -> linux x86_64, 4 CPUs
  confounder environment.replay_git: git version 2.43.0 -> unset
  confounder environment.repository: Rusty-Mill/rusty_mill base main -> unset
  confounder environment.time_scale: unset -> 1 workload s = 500 us
  confounder environment.workers: unset -> 2 local threads, one process
  confounder commands: continuum-history capture Rusty-Mill/rusty_mill main <window> <cutoff> 3 rusty-mill-2026w50 ; continuum-replay run <history> <clone> <out> 6 2 -> cargo run --locked --release -p continuum-slice --example m5_matrix -- 923 12 2 500
declared confounders:
  - calendar: the enrichment covers one week (2026-12-07..14); M0 covers its own cutoff window
  - survivorship: both cohorts are merged PRs only; abandoned work is invisible
  - M0 sampling: the latest 20 merged PRs, not chosen for representativeness
  - policy drift: required checks and CI configuration were not captured per PR
  - runner variance: hosted-runner type, load, cache and cost are not recorded
  - event boundaries: PR elapsed time includes development and review; it is not integration latency
  - rework causes: head rewrites and queue ejections are observed, their causes are not
  - counterfactual replay: trials at revisions before a head was committed use content not yet written
  - synthetic workloads: generated changes resample observed sizes and costs; their paths are not real files
Descriptive only: deltas are differences of nearest-rank p50s, not speedup, cost or causal claims.
```

### overlapping restart vs overlapping none

```text
comparison m5-matrix overlapping restart (trial) vs m5-matrix overlapping none (baseline)
  metric                          unit   base50 trial50   delta50  provenance
  agent_rebases                   count       0       3         3  observed
  ci_execution                    s        1350    1724       374  observed
  ci_execution                    s         482     482         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  ci_queue                        s          10     858       848  observed
  ci_queue                        s           0       0         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  integration_latency             s        4503   33996     29493  observed
  integration_latency             s         584     584         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  validations_per_change          count       1       4         3  observed
differing conditions:
  treatment policy.fault: none -> restart
```

### overlapping lost-lease vs overlapping none

```text
comparison m5-matrix overlapping lost-lease (trial) vs m5-matrix overlapping none (baseline)
  metric                          unit   base50 trial50   delta50  provenance
  agent_rebases                   count       0       1         1  observed
  ci_execution                    s        1350     920      -430  observed
  ci_execution                    s         482     482         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  ci_queue                        s          10       8        -2  observed
  ci_queue                        s           0       0         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  integration_latency             s        4503    5627      1124  observed
  integration_latency             s         584     584         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  validations_per_change          count       1       2         1  observed
differing conditions:
  treatment policy.fault: none -> lost-lease
```

### overlapping stale-ref vs overlapping none

```text
comparison m5-matrix overlapping stale-ref (trial) vs m5-matrix overlapping none (baseline)
  metric                          unit   base50 trial50   delta50  provenance
  agent_rebases                   count       0       2         2  observed
  ci_execution                    s        1350     946      -404  observed
  ci_execution                    s         482     482         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  ci_queue                        s          10       8        -2  observed
  ci_queue                        s           0       0         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  integration_latency             s        4503    8775      4272  observed
  integration_latency             s         584     584         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  validations_per_change          count       1       3         2  observed
differing conditions:
  treatment policy.fault: none -> stale-ref
```

### overlapping partition vs overlapping none

```text
comparison m5-matrix overlapping partition (trial) vs m5-matrix overlapping none (baseline)
  metric                          unit   base50 trial50   delta50  provenance
  agent_rebases                   count       0       2         2  observed
  ci_execution                    s        1350     808      -542  observed
  ci_execution                    s         482     482         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  ci_queue                        s          10       6        -4  observed
  ci_queue                        s           0       0         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  integration_latency             s        4503    7863      3360  observed
  integration_latency             s         584     584         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  validations_per_change          count       1       3         2  observed
differing conditions:
  treatment policy.fault: none -> partition
```

### overlapping repeated-delivery vs overlapping none

```text
comparison m5-matrix overlapping repeated-delivery (trial) vs m5-matrix overlapping none (baseline)
  metric                          unit   base50 trial50   delta50  provenance
  agent_rebases                   count       0       2         2  observed
  ci_execution                    s        1350    1554       204  observed
  ci_execution                    s         482     482         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  ci_queue                        s          10       6        -4  observed
  ci_queue                        s           0       0         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  integration_latency             s        4503    6998      2495  observed
  integration_latency             s         584     584         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  validations_per_change          count       1       3         2  observed
differing conditions:
  treatment policy.fault: none -> repeated-delivery
```

