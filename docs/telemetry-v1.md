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
cargo run --locked -p continuum-telemetry -- observations (journal|history) <dir>
cargo run --locked -p continuum-telemetry -- correlate <journal_dir> <dataset_dir>
```

`journal` opens the journal like any reader, so it takes the journal's lock
and runs the journal's normal open-time recovery. Run it while no coordinator
holds the directory. `observations` prints one JSON line per observation, with
its index, which is what findings cite.

## Observations

An observation is one metric of one subject with:

- **value**: `measured` (milliseconds or a count), `class` (such as
  `succeeded`), `not_applicable` (the activity did not happen), or `missing`
  with its reason. Missing is never counted as zero. `open` means the interval
  had not ended at the basis; history gaps keep their #991 labels
  (`before_run_window`, `later_attempt`, ...).
- **source**: the journal stream and every event used, each by sequence number,
  kind and payload schema; or the history file and record (`prs.jsonl` by PR
  number, `runs.jsonl` by run id).
- **clock**: `coordinator` (the injected clock stored in each event) or
  `github` (API timestamps, whole seconds). Counts no clock timed carry none.
- **revision**: the exact input it is about: a job's subject (for example
  `group/<id>@<version>`) or a PR's or run's head SHA.

Each metric has a role (wait, work, integration, rework, churn, volume,
fairness, outcome), so different sources can be compared by role.

### Live metrics

Only `coordinator.*`, `application.*` and `group.*` events that their owning
crate accepts on replay are observed. `Coordinator::load`, `Applications::load`
and `Groups::load` re-check every event; the refused ones are listed in the
snapshot's `rejected` and never observed.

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
| `promotion_attempts`, `merge_landings` | stream | `promotion.attempt` and `merge.landed` events |
| `application_outcome` | stream | how the attempt ended: `applied`, `conflicted`, `failed` or `stale_base` |
| `application_retry` | stream | 1 when the attempt retries another, citing both events, else 0; directly observed rework |
| `group_transactions`, `group_changes` | stream | transactions the group pins and changes it carries |

An application's or group's subject is its journal stream, which names its
identity; the revision is the application's closure or the group itself. The
conflict and stale-base rates are the class counts of `application_outcome`.
These events carry no time, so nothing here times an application.

Attempt subjects name the worker that held the lease, which gives fairness
(claims per worker) and, with `bypassed`, how often callers took work out of
readiness order. The coordinator has no priorities by design; Mill Board
remains the work authority, so `bypassed` describes callers' choices.

Failure reasons, canceller names, application actors, conflicting paths,
integration record names and evidence artifacts are never copied: reasons are free text and could carry secrets.
History records already hold only identities, times and outcomes (no bodies,
logins or logs).

### Historical metrics

Every metric of `continuum_history::metrics` with its #991 definition and
missingness, seconds converted to milliseconds. The basis records the
dataset and the SHA-256 of its `manifest.json`; `history::load` refuses a
dataset whose record files differ from the manifest's pins.

## Coverage

Each snapshot lists what it observes and what it cannot, so an absent measure
reads as absent rather than zero:

- Observed: coordinator jobs and attempts; application attempts and integration
  groups, as far as the host records them (`application-v1.md`,
  `integration-group-v1.md`); PRs, merge queue and CI runs.
- Counted only: promotions (`promotion.attempt` per stream; the payload codec
  is private to `continuum-promotion`) and merge landings.
- Not recorded by any source: resource use, model and agent cost, and correctness after integration. Recording them needs new events
  from their owners, under their own cards.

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

Rules other than `bypassed` and `expiry_over_failure` need `min_n` values.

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

- Live coverage is what the journal holds today: coordinator jobs fully,
  application attempts and groups that the host recorded, promotions and merges
  by count. An attempt the host did not record is not seen, so a rate is over
  recorded attempts.
- Promotion outcomes are not classified until `continuum-promotion` exposes
  its codec (a shared-contract change for a later card).
- Resource use, model/agent cost and post-integration correctness have no
  source yet.
- Times are the sources' clocks. Coordinator times are trustworthy within one
  journal; GitHub times are whole seconds.
