# Development-intelligence telemetry, version 1

Implementation contract for Mill Board #921 (M5). `crates/continuum-telemetry`
turns the authoritative journal and pinned #991 history datasets into typed
metric observations with reviewable provenance, and derives advisory
bottleneck findings from them. It is a read-only projection: it writes no
event, reads no artifact or log, and changes no policy. It amends no approved
decision and edits no other crate.

## Run

```bash
cargo run --locked -p continuum-telemetry -- history crates/continuum-history/fixtures/rusty-mill-2026w50
cargo run --locked -p continuum-telemetry -- journal <journal_dir>
cargo run --locked -p continuum-telemetry -- mainline <mainline_dataset_dir>
cargo run --locked -p continuum-telemetry -- observations (journal|history|mainline) <dir>
cargo run --locked -p continuum-telemetry -- correlate <journal_dir> <dataset_dir>
```

`journal` opens the journal like any reader, so it takes the journal's lock
and runs the journal's normal open-time recovery. Run it while no coordinator
holds the directory. `observations` prints one JSON line per observation, with
its index, which is what findings cite.

## Observations

An observation is one metric of one subject with:

- **value**: `measured` (milliseconds or a count), `reported` (a number an agent
  stated about itself, unchecked), `class` (such as
  `succeeded`), `not_applicable` (the activity did not happen), or `missing`
  with its reason. Memory is bytes. Missing is never counted as zero. `open` means the interval
  had not ended at the basis; history gaps keep their #991 labels
  (`before_run_window`, `later_attempt`, ...).
- **source**: the journal stream and every event used, each by sequence number,
  kind and payload schema; or the history file and record (`prs.jsonl` by PR
  number, `runs.jsonl` by run id); or the mainline landings by SHA and runs by id.
- **clock**: `coordinator` or `promotion` (the injected clock each stores in
  its journal events), `github` (API timestamps, whole seconds), `git_committer`
  (commit dates, whole seconds) or `process_cpu` (CPU time the runner's system
  accounted to a check). Counts and sizes carry none.
- **revision**: the exact input it is about: a job's subject (for example
  `group/<id>@<version>`), a promotion's candidate commit, a check's validation
  key, a change ID, a PR's or run's head SHA, or the integrated revision.

Each metric has a role (wait, work, integration, rework, churn, volume,
fairness, cost, outcome), so different sources can be compared by role.

### Live metrics

Only events that their owning crate accepts are observed. `Coordinator::load`
re-checks every `coordinator.*` transition and
`continuum_promotion::Timelines::read` every `promotion.*` one;
`Applications::load` and `Groups::load` re-check every `application.*` and
`group.*` event. Resource use
comes from the `validation.evidence` events that `EvidenceStore` accepts. The
refused or unreadable ones are listed in the snapshot's `rejected` and never
observed.

| Metric | Subject | Definition |
|---|---|---|
| `queue_wait` | attempt | ready (submission, or the failed or expired previous attempt) to claim; `open` while queued |
| `start_delay` | attempt | claim to start; n/a when the attempt ended before starting |
| `execution` | attempt | start to success, failure report or expiry (validation time for `validate` work) |
| `attempt_end` | attempt | `succeeded`, `failed`, `expired`, `cancelled` or `open` |
| `bypassed` | attempt | jobs ready earlier and still queued when this one was claimed |
| `attempts`, `failed_attempts`, `expired_attempts` | job | claims; directly observed rework |
| `integration_lag` | job | success to the `integrated` record |
| `job_outcome` | job | the coordinator's phase at the basis, citing the event that set it |
| `check_cpu` | check of one recorded run | user and kernel CPU time, rounded up to 1 ms |
| `check_peak_resident` | check of one recorded run | largest resident set of any one process; n/a for a Windows runner |
| `check_peak_committed` | check of one recorded run | most memory all its processes had committed at once; n/a for a Linux runner |
| `promotion_outcome` | promotion | `prepared`, `attempted`, `outcome_unknown`, `retry_eligible`, `confirmed`, `diverged`, `failed` or `cancelled` at the basis, citing the event that set it |
| `promotion_attempts` | promotion | conditional ref updates recorded, citing the intent and each attempt |
| `intent_to_outcome` | promotion | intent to the final outcome, citing both and the events that time them; `open` until one is recorded, `untimed` for events written before promotion stored times, `clock_order` if its clock went back |
| `merge_landings` | stream | `merge.landed` events |
| `application_outcome` | stream | how the attempt ended: `applied`, `conflicted`, `failed` or `stale_base` |
| `application_retry` | stream | 1 when the attempt retries another, citing both events, else 0; directly observed rework |
| `group_transactions`, `group_changes` | stream | transactions the group pins and changes it carries |
| `reported_input_tokens`, `reported_output_tokens`, `reported_cache_read_tokens`, `reported_cache_write_tokens`, `reported_cost` | change, purpose and model | what agents reported spending ([agent-cost-v1.md](agent-cost-v1.md)); `not_reported` for a transaction's member without a report |

A promotion's subject is its journal stream, `promotion/<operation id>`, and
its revision is the candidate commit. The outcome is what promotion's own
replay concludes (`promotion-v1.md`, "Phases"); a promotion confirmed with zero
attempts was found already landed.

An application's or group's subject is its journal stream, which names its
identity; the revision is the application's closure or the group itself. The
conflict and stale-base rates are the class counts of `application_outcome`.
These events carry no time, so nothing here times an application.

A check's subject is the journal sequence of its evidence record and its name.
A reading the runner could not take is `missing` with the reason in
[resource-usage-v1.md](resource-usage-v1.md); both peaks are missing when the
record does not say which kind applies. CPU time is not elapsed time, so these
metrics have the role `cost` and are never compared with waiting or work.

Attempt subjects name the worker that held the lease, which gives fairness
(claims per worker) and, with `bypassed`, how often callers took work out of
readiness order. The coordinator has no priorities by design; Mill Board
remains the work authority, so `bypassed` describes callers' choices.

Failure and unknown-outcome reasons, canceller names, application actors,
conflicting paths, integration record names and evidence artifacts are never copied: reasons are free text and could carry secrets.
History records already hold only identities, times and outcomes (no bodies,
logins or logs).

### Historical metrics

Every metric of `continuum_history::metrics` with its #991 definition and
missingness, seconds converted to milliseconds. The basis records the
dataset and the SHA-256 of its `manifest.json`; `history::load` refuses a
dataset whose record files differ from the manifest's pins.

### Mainline metrics

What happened to each integrated revision after it landed: mainline CI, reverts
and recovery, from a pinned mainline dataset (#1930). Definitions, reasons for
missing values and limits are in
[mainline-outcomes-v1.md](mainline-outcomes-v1.md).

## Coverage

Each snapshot lists what it observes and what it cannot, so an absent measure
reads as absent rather than zero:

- Observed: coordinator jobs and attempts; promotion operations; application
  attempts and integration groups, as far as the host records them
  (`application-v1.md`, `integration-group-v1.md`); CPU and memory
  of recorded validation checks; PRs, merge queue and CI runs.
- Reported only: model and agent cost, by the agents themselves.
- Counted only: merge landings.
- In its own source only: correctness after integration. Neither the journal nor
  a history dataset records it, so their snapshots still list it as not
  recorded; a mainline snapshot observes it.

## Snapshots

A snapshot holds its basis (journal sequence and chained digest, or dataset
and manifest digest), the analyzer name and version, the full `Config` and its
SHA-256, the observations, the `rejected` events and the coverage. It keeps at
most `max_observations` (default 100,000) and counts the rest in `dropped`, in
deterministic order. Observing the same basis twice gives equal snapshots, and
reopening the journal changes nothing (tested).

The pinned historical snapshot is
`crates/continuum-telemetry/fixtures/rusty-mill-2026w50/report.txt`; the test
`pinned_snapshot_reproduces_its_report` regenerates it from the #991 fixture.

## Findings

`findings::findings` applies fixed rules whose thresholds are in `Config`.
Each finding cites up to `max_support` observation indexes and the total
count. `observed` findings restate what values show; `hypothesis` findings
name a possible cause the snapshot cannot establish.

| Rule | Kind | When |
|---|---|---|
| `missing_share` | observed | at least `missing_pct`% of a metric's values are missing |
| `long_tail` | observed | a time metric's p90 is at least `tail_ratio` times its p50 |
| `repeat_share` | observed | at least `share_pct`% of subjects had rework or churn |
| `churn_cause` | hypothesis | churn whose cause the source does not record |
| `wait_over_work` | observed + hypothesis | a wait metric's p50 is at least `wait_over_work` times a work metric's p50; cites both populations |
| `expiry_over_failure` | hypothesis | more lease expiries than failure reports |
| `worker_share` | observed | one worker took at least `fairness_ratio` times another's claims |
| `bypassed` | observed | claims passed over earlier-ready jobs |
| `main_broken` | observed + hypothesis (`main_broken_cause`) | a landing turned the mainline red |
| `reverted` | observed + hypothesis (`reverted_cause`) | a later landing reverted one |

Rules other than `bypassed`, `expiry_over_failure`, `main_broken` and `reverted`
need `min_n` values.

On rusty-mill-2026w50 the rules report long tails in PR elapsed, review-ready
to merge, integration latency and final queue wait; queue ejections in 32% of
PRs (cause not recorded, so a hypothesis); and commits after review in 50%.
Review-ready to merge spans development, CI and queue time, so it is an
integration (end-to-end) measure and is never compared as waiting. These are
descriptive. No speedup, cost or causal claim follows from them.

**Quality scores stay advisory.** Nothing reads a snapshot or finding to
change scheduling, validation, authority or promotion policy, and this crate
has no write path to any of them.

## Correlation

`report::correlate` puts the wait, work and integration p50s of two
snapshots side by side, for roles both time. Sources differ in clock, policy
and population, so the table is descriptive only.

## Limitations

- Live coverage is what the journal holds today: coordinator jobs and
  promotions fully, merges by count. An application attempt or group the host did not record
  is not seen, so a rate is over recorded attempts.
- Earlier builds stored no `promotion.time` events, so `intent_to_outcome` is
  `untimed` for an operation whose intent or outcome one of them wrote.
- CPU and memory cover recorded validation checks only: a canceled run leaves
  no record, and history datasets have no such data. A reused record is one run,
  observed once however many jobs reused it.
- Agent cost is only as good as what agents report. Correctness after integration
  is limited to what mainline CI and reverts show.
- Times are the sources' clocks. Coordinator times are trustworthy within one
  journal; GitHub times are whole seconds.
