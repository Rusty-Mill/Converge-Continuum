# Runtime job coordinator, version 1

Implementation contract for Mill Board #914 (M4). It applies the approved
execution-architecture addendum (v0.5: one coordinator, a small local worker
pool, "prevent stale workers from promoting candidates", "support retries,
cancellation, timeout and cleanup without altering published changes") and the
scheduling addendum (v0.6: "keep scheduling decisions separate from merge
authorization"). It builds on the #985 journal and does not amend an approved
decision.

## Scope

In: the runtime job lifecycle, leases fenced by attempt, bounded retry, lease
expiry, cancellation, idempotent duplicate handling, restart by replay, and
replay-time re-validation of every stored transition.

Out: scheduling, priorities, fairness and resource budgets (later M4 cards), the
Mill Board adapter (#915), worker processes (#925), MCP/event subscriptions
(#917), retry backoff, and promotion itself (#910 `continuum-promotion` with
#988 `continuum-authority`).

## States

```
          submit            claim              start
  (none) -------> Queued ----------> Claimed ---------> Executing
                    ^  ^                |                 |   |
       attempts left|  |  fail/expire   |    expire       |   | succeed
                    |  +----------------+-----------------+   v
                    |                                       Verified --integrated--> Integrated
                    +-- no attempts left --> Failed
  any non-terminal --cancel--> Cancelled
```

`Integrated`, `Failed` and `Cancelled` are terminal. These are runtime job
states only: they are not transaction versions (#986), integration-group or
promotion states (#987/#910), or Mill Board columns, and no mapping between
them is implied.

- **Verified is not authorized.** `succeed` records worker evidence (an artifact
  already stored in the journal's artifact store, which the journal checks
  before the commit). `integrated` records, with an opaque `record` name such as
  a promotion receipt, that an integration authorized and performed elsewhere
  applied the result. The coordinator checks only that the job is verified.
- **No priorities.** `queued()` is in submission order and `claim` names the job;
  which job to run is the caller's choice, so Mill Board stays the work
  authority. A later scheduler card ranks jobs from Mill Board's priorities.

## Jobs, leases and fencing

A `JobSpec` is `(subject, work, max_attempts)`; its SHA-256 is the `JobId`, so
equal specs are one job and a resubmission is a duplicate. `max_attempts` is 1
to 16.

`claim(job, worker, ttl)` starts attempt `n + 1` and returns a `Lease` `(job,
attempt, worker, expires_at)`; `ttl` is 1 ms to one day. `(job, attempt)` is the
fencing token. A report (`start`, `renew`, `succeed`, `fail`) is accepted only
when its attempt is the live lease's, its worker is the lease's worker, and the
coordinator's clock reads before `expires_at`. So a worker whose lease ran out
is refused even before `expire` runs (`LeaseExpired`), and after a re-claim its
reports are `StaleFence { live: Some(n) }`.

A `claim` whose append outcome is unknown is not retried blindly: after
reopening, read `job(id)`; a retry while the job is claimed is `NotQueued`.

`expire()` ends every lease whose `expires_at` has passed. A failed or expired
attempt requeues the job while `attempts < max_attempts`, else the job fails.
Retry is immediate requeue; backoff belongs to the scheduler.

Times come from an injected `Clock`, never from a worker, and are stored in each
event. Event times per job never go back (`ClockRegressed`).

## Storage on the journal

There is no coordinator log: each job is the journal stream
`coordinator/job/<64 hex JobId>`, and each transition is one event of kind
`coordinator.{submitted,claimed,started,renewed,succeeded,failed,expired,cancelled,integrated}`,
payload schema 1 (big endian, u8-length names, u64 millisecond times, strict
decoding). Appends use `NoStream` or `Exact(stream version)`, so two writers on
one job cannot both succeed.

The command key is `co1:` plus SHA-256 of `converge.continuum/coordinator-key\0`,
the stream, a zero byte and the event's identity: its kind and fields without
clock readings (renewals keep their times). Before writing, a command looks the
key up; if the same transition is already recorded it returns
`Outcome::Duplicate` and writes nothing. A retried report after a crash or an
unknown append outcome is therefore safe. The same attempt reported with
different content is refused by the state rules.

## Replay and restart

`Coordinator::load` replays the whole journal; every command first replays from
its last cursor, so it sees other writers. Replay applies each `coordinator.*`
event with the same pure `step` function commands use. An event that fails (no
or wrong job stream, undecodable payload, artifact list not matching the
payload, or a rule break such as success without a start, an unissued attempt,
a second submission or a time regression) changes nothing and its sequence
number is listed by `rejected()`. Other kinds are skipped. Because times are in
the events and `step` reads no clock, replay is deterministic: a reloaded
coordinator equals the live one (tested).

## Validation

`crates/continuum-coordinator/tests/coordinator.rs` covers the full lifecycle
across restarts with rebuild equal to live state; verified not implying
integration and evidence required in the artifact store; duplicate submissions
and reports (also after restart) writing nothing; lease expiry, late reports,
stale fences after re-claim and wrong-worker leases; renewal bounds; bounded
retry ending in `Failed`; cancellation of queued and running jobs; submission
order without priorities; invalid specs and TTLs writing nothing; a second
coordinator on the same journal; forged events refused on replay; and clock
regression. Unit tests cover the payload codec round trip, strictness and key
identity.

Limitations: one process owns the journal (`&mut Journal`), as with
`continuum-authority`; the `Clock` trait duplicates the authority crate's
(merging them is a shared-contract change for a later card). No retention.
