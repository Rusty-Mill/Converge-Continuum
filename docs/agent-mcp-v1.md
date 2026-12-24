# Agent event streams over MCP, version 1

Implementation contract for Mill Board #917 (M4). It extends the read-only MCP
surface of #904 (`continuum-intel-mcp`) with scoped event streams that agents
read, follow and write, on the #913 `EventPort` contract (served by the #985
journal through `JournalEventPort`). It does not amend an approved decision.

## Scope

In: permission-scoped reads, snapshots and fenced publication on event streams;
cursor gap, duplicate and rewind detection; snapshot recovery after cursor
expiry; stale-revision rejection; per-principal quotas; bounded cached reads
while the store is unreachable; MCP tools and subscribable stream resources;
`GET /status` and MCP over Streamable HTTP.

Also in (#1887): job commands, `jobs_submit` and `job_get`, over any
`continuum_ports::ExecutionPort`, sharing the event tools' quotas. The real one
is `continuum-worker`'s `PoolPort` (#1931), which runs only tasks its host
registered ([worker-v1.md](worker-v1.md#serving-executionport)).

Out: cancellation (not in the port contract), job state notifications, distributed
worker transport, promotion of any kind, and credential verification (the host's job,
behind `Authenticate`).

"Controlled publication/resolution" is read as: publication is an append fenced
on the head the agent saw, under an idempotency key; resolution of a lost race is
re-read, then decide again at the new head. Nothing is merged or overwritten.

## Layers

`crates/continuum-agent-mcp`:

- `Follower` (pure): the reader's cursor. `admit(position)` takes the next
  position, drops one at or before the cursor (duplicate), refuses one further
  on (`Gap`). `check_head(head)` refuses a head behind the cursor (`Rewound`).
- `Quota` (pure): a fixed window per principal and class (read, write);
  defaults 600 reads and 60 writes a minute. Over budget is `quota_exceeded`
  with `retry_after_ms`; nothing was done.
- `Cache` (pure): the newest events of recently read streams, filled only by
  live reads that passed every check (default 256 events, 64 streams, 5 min).
- `Gateway<P: EventPort>`: `read`, `snapshot`, `publish`. The port authorizes
  every live call. The gateway checks each live page against a `Follower` from
  the request cursor, so a port that skips or repeats positions is refused
  (`gap`) and nothing reaches the cache.
- `Jobs`: `submit` / `job` over a boxed `ExecutionPort`. Built only by
  `Gateway::jobs(port)`, which binds it to that gateway's clock and quota, so a
  principal has one read budget and one write budget across every tool; there
  is no public way to pair job tools with another meter. Nothing is cached: an
  unreachable port is always `unavailable`.
- `server(gateway, jobs, auth, changes)`: the MCP server; `jobs` is an optional
  boxed `ExecutionPort` that the server binds through `gateway.jobs` (job tools
  only when given); `Http`: the HTTP routes.

## Rules

- **Permissions.** Reads and snapshots need `ReadEvents` on the stream's
  repository, publication needs `AppendEvents`. A cached read is served only
  when the caller holds `ReadEvents` there now (the gateway checks, as the port
  cannot be asked).
- **Freshness.** Every read and snapshot says `live` or `cached` with `as_of_ms`
  (the gateway clock when the copy was read). A copy older than the policy, or
  one that does not cover the cursor, is not served: the call fails
  `unavailable`.
- **Writes are never offline.** Publication goes to the port or fails
  (`unavailable`, with `applied` `no` or `unknown`). With `unknown`, retry with
  the same key: the port replays the first outcome.
- **Fencing.** `events_publish` requires `expect`, the head the agent saw (0 for
  an empty stream). A moved stream is `stale_revision` with the current head,
  and nothing is written. A retry under the same key returns the first position
  with `replayed: true`, even after the stream moved; the same key for another
  command is `idempotency_conflict`. Keys are scoped per principal.
- **Reconnect.** A reader resumes with `after` = its cursor. A cursor past the
  head is `stale_cursor` (it belongs to other history). A cursor before the
  oldest retained event is `cursor_expired` with `oldest`. In both cases the
  reader rebuilds its state from the source of truth, takes `events_snapshot`
  and resumes after its `head`. Snapshots of a stream whose start is no longer
  retained read the head from the oldest retained position.
- **Subscriptions are hints.** Each stream is the resource
  `continuum-events:///<repository>/<stream>` (names percent-encoded). After a
  new (not replayed) publication the server sends `notifications/resources/updated`
  for it. A subscription is granted only for streams the caller may read
  (`ResourceSource::knows`), so no update leaks to anyone else. A notification
  carries no data: the reader calls `events_read` from its cursor, and the
  `Follower` drops anything delivered twice.

## Wire contract

All answers carry `contract` (the ports contract, `2.0`), `uri`, `repository`
and `stream`. Only stable names and numbers cross the wire, never Rust debug
output.

| Tool | Arguments | Answer |
| --- | --- | --- |
| `events_read` | `repository`, `stream`, `after` (0/absent: start), `limit` (1 to 256, default 64) | `events` [`position`, `kind`, `schema`, `payload` (UTF-8) or `payload_hex`], `head`, `cursor`, `caught_up`, `freshness` |
| `events_snapshot` | `repository`, `stream` | `head`, `freshness` |
| `events_publish` | `repository`, `stream`, `kind`, `payload` (text), `schema` (default 1), `key`, `expect` | `position`, `replayed` |
| `jobs_submit` | `repository`, `revision` (40 or 64 lowercase hex), `task`, `cpu_seconds`, `memory_mib` (each at least 1), `key` | `job`, `replayed` |
| `job_get` | `job` | `job`, `repository`, `revision`, `task`, `limits`, `state` (`queued`, `running`, `finished` with `verdict` and `evidence`) |

Job permissions: `jobs_submit` needs `SubmitJobs` on the repository, `job_get`
needs `ReadJobs` on the job's repository; a job the caller may not read answers
exactly like an unknown one (`not_found`). A same-key retry returns the first
job with `replayed: true`; the same key for another spec is
`idempotency_conflict`. Keys are scoped per principal by the port.

Refusals are tool results with `isError` and `{error, message, ...}`; codes:
`unauthenticated`, `invalid_arguments`, `invalid`, `forbidden`, `not_found`,
`quota_exceeded` (`retry_after_ms`), `stale_cursor` (`head`), `stale_revision`
(`head`), `cursor_expired` (`oldest`), `gap`, `idempotency_conflict`,
`unavailable` (`applied`), `unsupported`, `refused`, `not_offered`. Reading a stream resource
returns the snapshot JSON.

## Transports and authentication

The host decides who a caller is through `Authenticate::authenticate(&Caller)`.
`Fixed(AuthContext)` serves a stdio server that its launcher already
authenticated. Over HTTP, `Http` authenticates each request before MCP sees it
(`401 unauthenticated` otherwise) and binds MCP sessions and resumable streams
to the principal. `GET /status` answers `{service, version, contract, status}`
with no stream data and no authentication. TLS is terminated in front.

## Validation

`tests/gateway.rs` (journal port with injected faults): reconnect from a cursor
with redelivered batches dropped; stale cursor past the head (also on an empty
stream); cursor expiry recovered through a snapshot; skipped and repeated
positions refused and kept out of the cache; stale head refused, same-key retry
replayed, key reuse refused; cached reads while down (marked, age-bounded,
permission-checked) with writes refused; quotas per principal and class with
window reset; grants checked per call. `tests/agents.rs` (real stdio loop and the
HTTP handler): two agents with read/append grants on one repository coordinate a
claim race (stale view refused, re-read, claim at the new head, lost-reply retry
replayed); an outsider's subscription is dropped and it hears nothing while the
follower gets one hint per publication; refusals (forbidden, stale cursor,
malformed arguments, unauthenticated) are readable; cached read and refused
publish over MCP; HTTP status, 401 without or with a bad token, an authenticated
call, 404 elsewhere. Job tools (`tests/agents.rs`, in-memory port following the contract): submit,
same-key replay, key conflict, read-only agent forbidden to submit, finished
verdict and evidence, cross-repository job hidden as `not_found`, malformed
arguments, an outage with `applied: unknown`, no job tools without a port, one
budget shared across job and event tools, and `job_get` over HTTP. `continuum-slice`'s `tests/agent_jobs.rs` runs
the job tools over the real worker pool. Unit tests
cover the follower, quota, cache and URI codec.

Limitations: quotas and the cache are in-process (one gateway); notifications
reach listeners of the same process; `Clock` is the coordinator's (one more
reason to merge it with the authority crate's later).
