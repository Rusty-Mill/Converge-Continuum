# Integration-throughput scheduler, version 1

Implementation contract for Mill Board #920 (M5). It applies the approved
scheduling addendum (Change Model Specification v0.6, "Intelligent Scheduling
and Resource Allocation"): optimize sustained successful integration throughput
rather than any single transaction; dependency- and resource-aware
deterministic scheduling; consolidate equivalent validations; age queued work
and reserve capacity for independent workstreams; record rationale; keep
scheduling separate from merge authorization. It amends no approved decision.
The addendum leaves weights, reservation percentages, resource estimation,
cancellation policy and service targets open until measured, so this crate
makes them caller-supplied `Policy` values and fixes none.

Code: `crates/continuum-scheduler`.

## Scope

In: a pure scheduling core. Admission against explicit per-class budgets,
prerequisites, exclusive locks, ranking by priority, aging, unblocking value
and wait, a starvation bound, a per-workstream share, backpressure, reuse and
in-flight coalescing of identical evidence keys, and release of reservations
on every ending.

Out: I/O, persistence, clocks and threads (the #925 `Pool` wiring is #1900);
resource estimation (callers state each demand); predictive or learned
scheduling; any authorization, review, gate or policy change. The scheduler
never edits its `Policy`. No dependency at all.

## Inputs

A `Request` is `(id, workstream, class, priority, demand, needs, locks,
evidence)`:

| Field | Meaning |
| --- | --- |
| `id` | the 32 bytes of the coordinator `JobId` it schedules |
| `workstream` | an independent line of work (a Mill Board card or project), 1 to 128 bytes, no control characters |
| `class` | `Validation` or `Development`; each has its own budget and they never borrow from each other |
| `priority` | `Priority(u8)`, higher is more urgent; the caller maps Mill Board priority onto it |
| `demand` | CPU (millicores), memory and disk (MiB) and worker slots (at least 1), reserved in full on admission |
| `needs` | requests that must pass first; each must already be submitted, so the prerequisites form a DAG by construction |
| `locks` | exclusive names (a target branch, a contended path set); two requests sharing one never run at once |
| `evidence` | the `ValidationKey` bytes, if the run produces reusable evidence |

`Policy` holds both class budgets, `aging_step_ms`, `starvation_ms`,
`workstream_slots` and `max_waiting`.

`submit(request, now)` refuses, changing nothing: a duplicate id, no slots,
an unknown prerequisite, a demand exceeding the whole class budget
(`Unserved`: it could never run), and, as backpressure, a submission while
`max_waiting` requests are already queued or following (`Saturated`).

`restore(request, settled, now)` records a request that ended before this
scheduler existed (a job verified before a restart), with the same checks
except backpressure. It never runs, reserves nothing and does not wait; a
passing one satisfies dependents (and its key becomes reusable), any other
blocks them.

Readiness covers prerequisites only. Gates, review and authorization stay with
#909, #988 and #910: the caller submits work its gates allow and promotes only
through them. Admission is not permission.

## A pass

`decide(now)` returns decisions in this order:

1. **Blocked.** A queued request whose prerequisite ended without passing
   (failed, cancelled, blocked, or shared a failed result) is settled
   `Blocked { prerequisite }`. Submission order settles a chain in one pass.
2. **Reused.** A ready request whose key has passing evidence settles
   `Reused { from }`; nothing runs. Failed evidence is never reused, as in
   #989.
3. **Ranked admission.** Ready requests are ranked by the key below and taken
   in order. Each, in turn:
   - follows (`Coalesced { leader }`) a running or just-admitted request with
     the identical key;
   - is `Deferred { Locked { lock, by } }` if a running request holds a lock,
     or `Deferred { HeldFor(starving) }` if a starving request holds it back;
   - is `Deferred { WorkstreamShare }` if its workstream already holds some
     slots of the class, another workstream has ready work in the class, and
     taking it would exceed `workstream_slots`;
   - is `Admitted { reserved }` if its demand fits the class's free budget
     less any capacity held for a starving request;
   - otherwise is `Deferred { Capacity }`, or `Deferred { HeldFor(starving) }`
     when it would have fitted without the hold.

The ranking key, compared in order:

1. starving first (waited at least `starvation_ms`), longest wait first;
2. effective priority, `priority + waited / aging_step_ms`, descending;
3. unblocking value: how many unsettled requests directly need it, descending
   (actual demand, not position in the crate graph);
4. wait, descending;
5. submission order.

Every `Admitted` and `Deferred` carries its `Rank`: position, priority,
effective priority, unblocking value, wait and whether it was starving. That
is the recorded rationale; the caller journals the decisions it acts on.

## Fairness and starvation

- **Aging.** Each `aging_step_ms` waited adds one priority step, so low
  priority work overtakes newer urgent work eventually.
- **Starvation hold.** The highest-ranked starving request that cannot start,
  whether short of capacity or waiting on a running request's lock, holds its
  demand and its locks back from lower-ranked requests (at most one hold per
  class per pass). So a smaller request cannot take the lock or the capacity
  it is waiting for. Capacity drains as running work finishes, and it
  is admitted once it fits. A large low-priority request is therefore not
  starved by a stream of small urgent ones.
- **Workstream share.** While another workstream has ready work, one
  workstream holds at most `workstream_slots` slots per class. The share is
  work-conserving: a workstream alone may use the whole budget, and one
  holding nothing may always start a request, however large. There is no
  preemption: a newcomer takes the next slot that frees.
- **Class separation.** Development and validation draw on separate budgets.

## Endings

`finish(id, Passed | Failed | Aborted)` applies only to a running request and
releases its reservation:

| Ending | Request | Followers |
| --- | --- | --- |
| `Passed` | `Passed`; its key becomes reusable | `Shared { passed: true }` |
| `Failed` | `Failed` (recorded, never reused) | `Shared { passed: false }` |
| `Aborted` (no evidence: crash, expiry, retry) | queued again, keeping its wait | queued again |

This mirrors the #989 `Coalescer`: waiters share a recorded result whether it
passed or failed, and run again themselves when the leader recorded nothing.
`cancel(id)` settles any unsettled request `Cancelled`, releasing a
reservation; a cancelled leader's followers queue again. Retry limits stay
with the coordinator (`max_attempts`); the caller cancels a request whose job
failed for good.

## Determinism

There is no clock, randomness or hash-ordered collection: state is in
`BTreeMap`s keyed by submission sequence and id, and `now` is an argument. The
same calls give the same decisions, so outcomes are reproducible from a seed.

## Validation

`crates/continuum-scheduler/tests/scheduler.rs`: reservation before admission
and release on pass, fail, abort and cancel; separate class budgets;
backpressure and unserved demands; invalid input and policies changing
nothing; prerequisite readiness and blocked chains; reuse only of passing
evidence with an identical key; in-flight coalescing (one run for three
requests) with shared failure; followers requeued after an aborted or
cancelled leader; locks; the workstream share and its solo exemption; rank
rationale (aging over priority, unblocking as tie-break); the starvation
hold; identical calls giving identical decisions.

`tests/simulation.rs` drives seeded discrete-event workloads (SplitMix64 in
`tests/support`, 120 jobs over 5 workstreams, mixed classes, sizes,
prerequisites, shared keys, locks, failures and aborted runs) and asserts
after every pass that no class is over budget:

- the same seed reproduces the full decision log and every measure, over six
  seeds; different seeds differ;
- every workload finishes with no submission refused, reuses evidence at
  least once, and keeps every wait under 40 s;
- every workstream with work passes some of it;
- a whole-budget low-priority job among 200 urgent small jobs is admitted
  within the starvation bound plus 2 s (two runs), and with the bound and aging
  disabled it waits until the stream ends;
- a flooding workstream does not delay another past the next free slot;
- development work starts while validation is saturated.

Unit tests cover resource arithmetic and name bounds.

## Limits

- Wired into the #925 `Pool` by #1900 (see
  [worker-v1.md](worker-v1.md#admission)): `Admitted` → `claim`, each decision
  acted on journaled. Pool requests carry no evidence key, so reuse and
  coalescing are not exercised there.
- Demands are stated by callers; nothing estimates them or checks them
  against the usage each validation check records
  ([resource-usage-v1.md](resource-usage-v1.md)), and CPU and memory are not
  enforced on processes (validation-v1 limits).
- Settled requests are kept in memory for prerequisite lookups; there is no
  retention.
- Each pass is linear in the number of requests; fine for a local pool.
