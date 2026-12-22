# Local validation workers, version 1

Implementation contract for Mill Board #925 (M4). It applies the execution
architecture addendum (v0.5: one coordinator and a small local worker pool,
"prevent stale workers from promoting candidates", retries, cancellation,
timeout and cleanup without altering published changes) on top of the #914
coordinator ([coordinator-v1.md](coordinator-v1.md)), the #908 candidate
worktrees ([worktree-v1.md](worktree-v1.md)), the #909 runner
([validation-v1.md](validation-v1.md)) and the #989 evidence store
([validation-evidence-v1.md](validation-evidence-v1.md)). It amends no
approved decision.

Code: `crates/continuum-worker`.

## Scope

In: a replaceable `Worker` interface, `LocalWorker`, and a `Pool` that runs one
coordinator with 1 to 16 workers on local threads: admission by capability,
leases sized to the task, isolated disposable workspaces, settlement of results
into recorded evidence and coordinator transitions, expiry, cancellation,
crash handling and restart.

Since #1900, admission goes through the #920 scheduler
([scheduler-v1.md](scheduler-v1.md)); see [Admission](#admission).

Out: distributed transport and remote workers, the Mill Board adapter (#915), event subscriptions
(#917), affected-scope selection (#990), evidence reuse before dispatch, and
promotion (#910). No new third-party dependency.

## Roles

| Component | Holds | Does |
| --- | --- | --- |
| `Pool` | the coordinator, the evidence store, `&mut Journal` per call | claims, records, reports, marks integrated; the only writer |
| `Worker` | its name, capabilities and (local) a repository path | runs one `Assignment`, returns `Evidence` or an error |

A worker gets an `Assignment` (lease, task, workspace, logs directory) and a
cancel flag. It gets no journal, coordinator, evidence store, ref-update or
promotion handle, so it cannot record, report, verify or promote anything. The
lease in the assignment is informational; the coordinator checks the fence.

## Tasks and jobs

A `Task` is a `continuum-closure` closure plus `continuum-validation` `Inputs`
bound to that closure's exact candidate. The pool submits it as the coordinator
job `JobSpec { subject: "validation/<validation key hex>", work: "validate",
max_attempts }`. The validation key binds the exact revision (applied attempt,
repository, base, closure, members, tree, group) and every other input, so
equal tasks are one job and resubmitting after a restart finds the same job.

The pool keeps tasks in memory only. After a restart the caller submits them
again; the coordinator reports a duplicate and the pool can dispatch them.

## Capabilities and lease length

`Capabilities { max_checks, max_process, max_log_bytes }`. A worker admits a
task when the task has at most `max_checks` checks, no probe or check timeout
above `max_process`, and a log limit at most `max_log_bytes`. `submit` refuses
a task no worker admits (`Unserved`), writing nothing; dispatch gives a job only
to a worker that admits it.

The lease is the task's bound (toolchain probe, tool probes and checks, each at
its timeout) plus the pool's `allowance` for preparing the candidate, tree
checks and recording. A lease over the coordinator's one-day limit is refused
(`TooLong`), writing nothing. Leases are not renewed: the bound covers the run.

## Dispatch

`step(journal)`:

1. **Expire.** `Coordinator::expire`. Every running attempt that is no longer
   the job's live lease (expired, superseded, cancelled) has its cancel flag
   set; the runner kills its process group at the next poll.
2. **Settle** every attempt whose thread has finished (below).
3. **Release** the reservation of every admitted job whose attempt ended
   (below). Tasks of terminal jobs are dropped.
4. **Admit.** One scheduler pass, `decide(now)`, at the coordinator's clock.
5. **Dispatch.** Each admitted job, in admission order, whose coordinator job
   is queued goes to the first idle worker that admits its task: `claim`,
   `start`, a new directory `<scratch>/attempt-<job hex>-<attempt>`, and a
   thread running `Worker::execute`. An admitted job no idle worker admits
   waits, keeping its reservation.

`step` never waits for a worker.

## Admission

`submit(journal, task, admission)` takes an `Admission { workstream, priority,
demand, needs, locks }` and submits a scheduler `Request` with the job's id,
class `Validation`, and no evidence key (one job per validation key, so there
is never an identical request to reuse or follow; reuse stays with the
evidence store). The scheduler is tried on a copy first, so a refusal from it
(`Saturated` backpressure, `Unserved` demand, unknown prerequisite) or from
the coordinator writes nothing. Resubmitting a job this pool already scheduled
changes nothing. Resubmitting a job that already ended (after a restart) uses
`Scheduler::restore` with its outcome: verified or integrated passes, failed
fails, cancelled cancels. So its dependents are satisfied or blocked by it,
and it never runs again. `Config::policy` is the scheduler `Policy`; the pool draws
only on `policy.validation` and never on `policy.development`, the agent
development budget.

A reservation follows the job's live lease, not the worker thread: it is held
from `Admitted` until the job's attempt ends, then released by the coordinator
phase that attempt left:

| Phase after the attempt | Scheduler | Record |
| --- | --- | --- |
| `Verified` / `Integrated` | `finish(Passed)` | `Released(Passed)` |
| `Failed` (no attempts left) | `finish(Failed)` | `Released(Failed)` |
| `Queued` (failed with attempts left, expired, crashed) | `finish(Aborted)`: queued again, keeping its wait | `Released(Aborted)` |
| `Cancelled` | `cancel` | `Released(Cancelled)` |

A job cancelled while it waits leaves the queue at the next step
(`Released(Cancelled)`). A job whose prerequisite ended without verifying is
`Blocked`: the pool cancels its coordinator job (by `scheduler`).

Each decision the pool acts on is journaled, one stream per job
(`scheduler/job/<job hex>`, kinds `scheduler.admitted`, `scheduler.deferred`,
`scheduler.blocked`, `scheduler.released`, schema 1, big endian, strict):
the coordinator time, then the reservation and `Rank` for an admission, the
`Deferral` and `Rank` for a deferral, the prerequisite for a block, the ending
for a release. A deferral is journaled only when its reason changes, not on
every pass. `records(journal)` reads them back in journal order: the
admission log. `Progress::recorded` lists those a step wrote.

## Settling an attempt

If the attempt is no longer the live lease, its result is **discarded**:
nothing is recorded or reported. Otherwise:

| Thread result | Settlement |
| --- | --- |
| panicked | `fail("worker-crashed")` |
| `WorkerError` | `fail(reason)`: `prepare-failed`, `canceled`, `tree-changed`, `input-mismatch`, `run-failed`, `cleanup-failed`, `workspace-io` |
| evidence for other inputs (any byte) | `fail("evidence-mismatch")`, not recorded |
| evidence, recording refused as incomplete | `fail("evidence-incomplete")` |
| evidence, a log missing, corrupt or unreadable | `fail("evidence-corrupt")`, not recorded |
| recorded, some check not passed | `fail("checks-failed")` (recorded, never reused) |
| recorded, every check passed | `succeed(report)` |

Recording is `EvidenceStore::record`: each log is read back from the
attempt's logs directory, must hold the bytes and length the evidence names,
and is stored in the journal's artifacts before the `validation.evidence` event.
The `report` is a journal artifact, the `WorkerReport` (domain
`converge.continuum/worker-report\0`, schema 1, job id, attempt, u8-length
worker name, validation key), stored before `succeeded` references it. A
verified job is technical readiness only: the gate (#909), authorization
(#988) and promotion (#910) still decide integration.

If the coordinator refuses the report because the lease ran out meanwhile, the
attempt is discarded (its evidence may already be recorded; records are keyed by
inputs, so that is harmless). Finally the workspace is deleted.

Failed attempts requeue while attempts remain, as the coordinator decides; a
requeued job may be dispatched to another worker while the old thread still
runs, in another workspace.

## Recording integration

`integrated(journal, job, record)` records, through `Coordinator::integrated`,
that a promotion performed elsewhere applied a verified job's result. `record`
is an opaque name for that promotion, such as its operation id. The pool
promotes nothing and does not check the promotion; the caller calls this once
the promotion is confirmed.

| Job | Result |
| --- | --- |
| `Verified` | `Integrated { evidence, record }`, `Outcome::Committed` |
| `Integrated` by the same `record` | `Outcome::Duplicate`, nothing written |
| `Integrated` by another `record` | `AlreadyIntegrated { by }`, nothing written |
| not verified, failed, cancelled or unknown | refused by the coordinator, nothing written |

The scheduler is not involved: verifying already released the reservation and
satisfied the job's dependents.

## Isolation

Each attempt has a new directory. `LocalWorker` creates its FsArtifacts log
directory there, prepares the candidate with `continuum_worktree::prepare`
(a detached worktree; refs, the main work tree and its index are never
touched), runs `continuum_validation::run`, and removes the worktree. The
runner checks the exact tree before, between and after processes, clears the
environment to the bound one, and bounds each process by its timeout and the
log limit (see [validation-v1.md](validation-v1.md#running)).

## Restart

The coordinator rebuilds from the journal. A new pool deletes `attempt-*`
directories left in its scratch directory. One that a process of the old pool
still has open (Windows refuses to delete it) does not stop the pool: it is
listed by `Pool::leftovers()` and each step tries again, as for the workspace of
any settled attempt. The list means deferred deletion, not proof of an open
handle: Windows reports a permanent permission problem the same way. Attempt numbers only grow, so a leftover is never reused. A job a dead pool left `Claimed` or
`Executing` keeps its lease until it runs out; then `expire` requeues it and a
worker runs the next attempt. A dropped pool sets every running attempt's
cancel flag and does not join threads.

## Validation

`crates/continuum-worker/tests/pool.rs` uses a real journal, real candidate
worktrees and real processes, with test workers wrapping `LocalWorker`:

- two workers verify two jobs at once; reports bind job, attempt, worker and
  validation key; passing evidence recorded for the exact inputs; workspaces
  and candidate worktrees removed; reload equals live state;
- failing checks recorded and retried until attempts run out;
- a check past its timeout killed and the attempt failed;
- capabilities: assignment only to an admitting worker; too many checks, too
  long a process, too large a log limit and too long a lease refused with
  nothing written;
- lease expiry and duplicate results: an unresponsive worker's attempt expires,
  another worker verifies the job, the late result is discarded and not
  recorded;
- cancellation kills the running check and discards the result;
- a panicking worker fails its attempt and the slot runs the next one;
- restart: a new pool clears the leftover workspace, waits for the old lease,
  then completes the job; on Windows, a leftover held open is cleared by the
  first step after it is released;
- tampered logs refused and not recorded; evidence for other inputs refused;
- every exit path journals its release (passed, failed for good, aborted then
  retried, expired, crashed, cancelled running or waiting) and the validation
  budget is whole afterwards; after expiry the reservation is released while
  the unresponsive thread still runs;
- one validation slot runs one job at a time with two idle workers, defers the
  rest (`Capacity`, journaled once) and never touches development capacity;
- backpressure (`Saturated`), oversized demands and unknown prerequisites are
  refused with nothing written, and a submission is accepted once admission
  makes room;
- a shared lock keeps two jobs apart (`Locked`);
- a failed prerequisite blocks and cancels its dependent; a verified one
  releases its dependent;
- a verified job is recorded as integrated once; queued, failed and unknown jobs
  and a second promotion are refused, a repeat writes nothing, and a restarted
  pool holds equal jobs and answers repeats the same;
- seeded workloads (SplitMix64): admission order is the scheduler's (priority,
  then submission order, at a fixed clock), the same seed reproduces it, and
  another seed reorders it.

`src/report.rs` and `src/record.rs` unit tests cover the codec round trips and
strictness.

## Limits

- Workers are threads in the coordinator's process. A worker that ignores its
  cancel flag keeps its thread until it returns; its result is discarded.
- Not a sandbox: checks run as the caller's user with network and file-system
  access, and CPU and memory are not bounded (validation-v1 limits).
- A crashed pool can leave a Git worktree registration whose directory the next
  pool deletes; `git worktree prune` clears it.
- The coordinator and evidence store each replay the journal on every call;
  fine for a small pool, not tuned for large ones.
- After expiry or cancellation a run's reservation is released before its
  thread stops (at most one runner poll for a cooperative worker), so the
  budget can be briefly over-committed by work that is being killed.
- Scheduler state is in memory: a restarted pool starts it afresh from the
  tasks resubmitted to it, and keeps settled requests for prerequisite lookups
  with no retention. Demands are stated by the caller; nothing measures them.
