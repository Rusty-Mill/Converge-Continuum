# M5 matrix

- command: `cargo run --locked --release -p continuum-slice --example m5_matrix -- 923 12 2 500`
- source: 34fe0d6019aa0f44736f00e204849ca9114112a6
- build: release
- git: git version 2.43.0
- host: linux x86_64, 4 CPUs
- workers: 2 local threads, one process
- workload workload:923-12-2/disjoint sha256 9135d67f2f4c8cf0
- workload workload:923-12-2/overlapping sha256 9135d67f2f4c8cf0

| shape | fault | integrated | latency p50/p95 obs | est | queue p50/p95 obs | est | exec p50/p95 obs | est | validations (redundant) | rebases | attempts | util % | max wait | correct | makespan | host ms per validation: prepare / per integration: promote |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| disjoint | none | 12/12 | 7092/17958 | 584/1284 | 8/1812 | 0/709 | 928/1760 | 482/711 | 33 (21) | 0 | passed 33 | 46 | 1812 | 11/11 | 21.5 s | 284 / 360 |
| disjoint | restart | 12/12 | 28598/54603 | 584/1284 | 628/24296 | 0/709 | 1056/2914 | 482/711 | 57 (45) | 0 | passed 57 | 92 | 24296 | 13/13 | 32.7 s | 283 / 362 |
| disjoint | lost-lease | 12/12 | 4369/27472 | 584/1284 | 10/1838 | 0/709 | 824/1828 | 482/711 | 30 (18) | 0 | aborted 1, passed 30 | 63 | 1838 | 12/12 | 21.5 s | 290 / 361 |
| disjoint | stale-ref | 12/12 | 7061/19579 | 584/1284 | 6/1416 | 0/709 | 994/1602 | 482/711 | 38 (26) | 0 | passed 38 | 55 | 1416 | 12/12 | 21.2 s | 280 / 395 |
| disjoint | partition | 12/12 | 4791/17836 | 584/1284 | 6/654 | 0/709 | 1000/1922 | 482/711 | 33 (21) | 0 | passed 33 | 46 | 654 | 12/12 | 21.3 s | 279 / 370 |
| disjoint | repeated-delivery | 12/12 | 6145/15452 | 584/1284 | 8/1040 | 0/709 | 1058/2988 | 482/711 | 34 (22) | 0 | passed 34 | 52 | 1040 | 11/11 | 21.5 s | 325 / 365 |
| overlapping | none | 12/12 | 8678/20945 | 584/1284 | 8/928 | 0/709 | 1062/3122 | 482/711 | 35 (23) | 23 | passed 35 | 62 | 928 | 11/11 | 22.6 s | 424 / 366 |
| overlapping | restart | 12/12 | 40969/67071 | 584/1284 | 1692/24008 | 0/709 | 1716/1904 | 482/711 | 57 (45) | 45 | passed 57 | 88 | 24008 | 13/13 | 40.3 s | 426 / 362 |
| overlapping | lost-lease | 12/12 | 5226/27577 | 584/1284 | 8/1790 | 0/709 | 838/1884 | 482/711 | 30 (18) | 18 | aborted 1, passed 30 | 62 | 1790 | 12/12 | 22.4 s | 398 / 357 |
| overlapping | stale-ref | 12/12 | 8614/22782 | 584/1284 | 8/918 | 0/709 | 956/1888 | 482/711 | 40 (28) | 23 | passed 40 | 67 | 918 | 12/12 | 22.5 s | 379 / 393 |
| overlapping | partition | 12/12 | 6849/19713 | 584/1284 | 6/1822 | 0/709 | 1046/2360 | 482/711 | 34 (22) | 22 | passed 34 | 59 | 1822 | 12/12 | 22.1 s | 413 / 371 |
| overlapping | repeated-delivery | 12/12 | 7222/20008 | 584/1284 | 6/892 | 0/709 | 1542/3472 | 482/711 | 34 (22) | 22 | passed 34 | 60 | 892 | 11/11 | 22.4 s | 424 / 360 |
- disjoint restart: restart: 2 attempts executing, 3 validations resubmitted
- disjoint stale-ref: stale-ref: external commit pushed to the remote
- disjoint stale-ref: T-3 diverged: remote at 43fe1dc1192a; followed it and revalidated
- disjoint partition: partition: update 2 lands, its reply is lost, the next 3 remote reads fail
- disjoint partition: recovered a6b3ac99d4c0 as Confirmed from the remote, nothing resent
- overlapping restart: restart: 2 attempts executing, 3 validations resubmitted
- overlapping stale-ref: stale-ref: external commit pushed to the remote
- overlapping stale-ref: T-3 diverged: remote at 86cad002bae5; followed it and revalidated
- overlapping partition: partition: update 2 lands, its reply is lost, the next 3 remote reads fail
- overlapping partition: recovered e2f537f028f5 as Confirmed from the remote, nothing resent

## Correctness checks

### disjoint none

- pass: every change integrated
- pass: main gained exactly one commit per integration (13 on the chain)
- pass: one update sent per integration (none resent)
- pass: main holds each path's last integrated content
- pass: main replays the frozen workload: one commit per change, writing exactly its paths and content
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
- pass: main replays the frozen workload: one commit per change, writing exactly its paths and content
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
- pass: main replays the frozen workload: one commit per change, writing exactly its paths and content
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
- pass: main replays the frozen workload: one commit per change, writing exactly its paths and content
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
- pass: main replays the frozen workload: one commit per change, writing exactly its paths and content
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
- pass: main replays the frozen workload: one commit per change, writing exactly its paths and content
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
- pass: main replays the frozen workload: one commit per change, writing exactly its paths and content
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
- pass: main replays the frozen workload: one commit per change, writing exactly its paths and content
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
- pass: main replays the frozen workload: one commit per change, writing exactly its paths and content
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
- pass: main replays the frozen workload: one commit per change, writing exactly its paths and content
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
- pass: main replays the frozen workload: one commit per change, writing exactly its paths and content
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
- pass: main replays the frozen workload: one commit per change, writing exactly its paths and content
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
  ci_execution                    s     12    0    0                          928    1396     528    1760  observed
  ci_execution                    s     12    0    0                          482     644     233     711  estimated (workload model: FIFO, eager revalidation, zero overhead)
  ci_queue                        s     12    0    0                            8     596       0    1812  observed
  ci_queue                        s     12    0    0                            0     575       0     709  estimated (workload model: FIFO, eager revalidation, zero overhead)
  integration_latency             s     12    0    0                         7092    9321    1951   17958  observed
  integration_latency             s     12    0    0                          584    1016     233    1284  estimated (workload model: FIFO, eager revalidation, zero overhead)
  validations_per_change          count 12    0    0                            3       4       1       7  observed
comparison m5-matrix disjoint none (trial) vs frozen-baseline rusty-mill-2026w50 (source of workload:923-12-2/disjoint) (baseline)
  metric                          unit   base50 trial50   delta50  provenance
  agent_rebases                   count  absent       0         -  observed
  ci_execution                    s         545     928       383  observed
  ci_execution                    s      absent     482         -  estimated (workload model: FIFO, eager revalidation, zero overhead)
  ci_queue                        s           0       8         8  observed
  ci_queue                        s      absent       0         -  estimated (workload model: FIFO, eager revalidation, zero overhead)
  commits_after_review            count       0  absent         -  observed
  failed_queue_anchor_runs        count       0  absent         -  observed
  final_queue_wait                s         585  absent         -  observed
  head_rewrites                   count       0  absent         -  observed
  integration_latency             s         598    7092      6494  observed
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
  ci_execution                    s         928    1056       128  observed
  ci_execution                    s         482     482         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  ci_queue                        s           8     628       620  observed
  ci_queue                        s           0       0         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  integration_latency             s        7092   28598     21506  observed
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
  ci_execution                    s         928     824      -104  observed
  ci_execution                    s         482     482         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  ci_queue                        s           8      10         2  observed
  ci_queue                        s           0       0         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  integration_latency             s        7092    4369     -2723  observed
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
  ci_execution                    s         928     994        66  observed
  ci_execution                    s         482     482         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  ci_queue                        s           8       6        -2  observed
  ci_queue                        s           0       0         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  integration_latency             s        7092    7061       -31  observed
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
  ci_execution                    s         928    1000        72  observed
  ci_execution                    s         482     482         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  ci_queue                        s           8       6        -2  observed
  ci_queue                        s           0       0         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  integration_latency             s        7092    4791     -2301  observed
  integration_latency             s         584     584         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  validations_per_change          count       3       2        -1  observed
differing conditions:
  treatment policy.fault: none -> partition
```

### disjoint repeated-delivery vs disjoint none

```text
comparison m5-matrix disjoint repeated-delivery (trial) vs m5-matrix disjoint none (baseline)
  metric                          unit   base50 trial50   delta50  provenance
  agent_rebases                   count       0       0         0  observed
  ci_execution                    s         928    1058       130  observed
  ci_execution                    s         482     482         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  ci_queue                        s           8       8         0  observed
  ci_queue                        s           0       0         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  integration_latency             s        7092    6145      -947  observed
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
  agent_rebases                   count 12    0    0                            2       4       0       5  observed
  ci_execution                    s     12    0    0                         1062    1978     530    3122  observed
  ci_execution                    s     12    0    0                          482     644     233     711  estimated (workload model: FIFO, eager revalidation, zero overhead)
  ci_queue                        s     12    0    0                            8     824       0     928  observed
  ci_queue                        s     12    0    0                            0     575       0     709  estimated (workload model: FIFO, eager revalidation, zero overhead)
  integration_latency             s     12    0    0                         8678   17921    2027   20945  observed
  integration_latency             s     12    0    0                          584    1016     233    1284  estimated (workload model: FIFO, eager revalidation, zero overhead)
  validations_per_change          count 12    0    0                            3       5       1       6  observed
comparison m5-matrix overlapping none (trial) vs frozen-baseline rusty-mill-2026w50 (source of workload:923-12-2/overlapping) (baseline)
  metric                          unit   base50 trial50   delta50  provenance
  agent_rebases                   count  absent       2         -  observed
  ci_execution                    s         545    1062       517  observed
  ci_execution                    s      absent     482         -  estimated (workload model: FIFO, eager revalidation, zero overhead)
  ci_queue                        s           0       8         8  observed
  ci_queue                        s      absent       0         -  estimated (workload model: FIFO, eager revalidation, zero overhead)
  commits_after_review            count       0  absent         -  observed
  failed_queue_anchor_runs        count       0  absent         -  observed
  final_queue_wait                s         585  absent         -  observed
  head_rewrites                   count       0  absent         -  observed
  integration_latency             s         598    8678      8080  observed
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

### overlapping restart vs overlapping none

```text
comparison m5-matrix overlapping restart (trial) vs m5-matrix overlapping none (baseline)
  metric                          unit   base50 trial50   delta50  provenance
  agent_rebases                   count       2       4         2  observed
  ci_execution                    s        1062    1716       654  observed
  ci_execution                    s         482     482         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  ci_queue                        s           8    1692      1684  observed
  ci_queue                        s           0       0         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  integration_latency             s        8678   40969     32291  observed
  integration_latency             s         584     584         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  validations_per_change          count       3       5         2  observed
differing conditions:
  treatment policy.fault: none -> restart
```

### overlapping lost-lease vs overlapping none

```text
comparison m5-matrix overlapping lost-lease (trial) vs m5-matrix overlapping none (baseline)
  metric                          unit   base50 trial50   delta50  provenance
  agent_rebases                   count       2       1        -1  observed
  ci_execution                    s        1062     838      -224  observed
  ci_execution                    s         482     482         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  ci_queue                        s           8       8         0  observed
  ci_queue                        s           0       0         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  integration_latency             s        8678    5226     -3452  observed
  integration_latency             s         584     584         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  validations_per_change          count       3       2        -1  observed
differing conditions:
  treatment policy.fault: none -> lost-lease
```

### overlapping stale-ref vs overlapping none

```text
comparison m5-matrix overlapping stale-ref (trial) vs m5-matrix overlapping none (baseline)
  metric                          unit   base50 trial50   delta50  provenance
  agent_rebases                   count       2       2         0  observed
  ci_execution                    s        1062     956      -106  observed
  ci_execution                    s         482     482         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  ci_queue                        s           8       8         0  observed
  ci_queue                        s           0       0         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  integration_latency             s        8678    8614       -64  observed
  integration_latency             s         584     584         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  validations_per_change          count       3       3         0  observed
differing conditions:
  treatment policy.fault: none -> stale-ref
```

### overlapping partition vs overlapping none

```text
comparison m5-matrix overlapping partition (trial) vs m5-matrix overlapping none (baseline)
  metric                          unit   base50 trial50   delta50  provenance
  agent_rebases                   count       2       2         0  observed
  ci_execution                    s        1062    1046       -16  observed
  ci_execution                    s         482     482         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  ci_queue                        s           8       6        -2  observed
  ci_queue                        s           0       0         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  integration_latency             s        8678    6849     -1829  observed
  integration_latency             s         584     584         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  validations_per_change          count       3       3         0  observed
differing conditions:
  treatment policy.fault: none -> partition
```

### overlapping repeated-delivery vs overlapping none

```text
comparison m5-matrix overlapping repeated-delivery (trial) vs m5-matrix overlapping none (baseline)
  metric                          unit   base50 trial50   delta50  provenance
  agent_rebases                   count       2       2         0  observed
  ci_execution                    s        1062    1542       480  observed
  ci_execution                    s         482     482         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  ci_queue                        s           8       6        -2  observed
  ci_queue                        s           0       0         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  integration_latency             s        8678    7222     -1456  observed
  integration_latency             s         584     584         0  estimated (workload model: FIFO, eager revalidation, zero overhead)
  validations_per_change          count       3       3         0  observed
differing conditions:
  treatment policy.fault: none -> repeated-delivery
```

