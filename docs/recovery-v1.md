# Restart recovery and rollback-safe failure handling, version 1

Implementation contract for Mill Board #911. It applies the v1.0 recovery
protocol (specification pp. 23–24) on top of the promotion protocol in
`promotion-v1.md` (#910) and amends no approved decision. No new phase, event
kind or payload schema: recovery records only the outcomes #910 already defines.

## Crate

`crates/continuum-promotion/src/recovery.rs`: `Promotions::recover`, with the
result types `Recovered`, `Disposition` and `Blocker`.

## Protocol

After a restart the caller opens the journal, calls `Promotions::load` (the
projection is rebuilt from the journal, never from a cache) and then
`recover(journal, remote, objects)` once per remote. For each unfinished
operation of that remote's repository, recovery reads the ref once:

| Phase before | Remote holds | Recorded | Disposition |
| --- | --- | --- | --- |
| any unfinished | candidate | `Confirmed` | `Settled(Confirmed)` |
| any unfinished | anything else, or no ref | `Diverged` | `Settled(Diverged)`: halt, replan |
| `Attempted`, `OutcomeUnknown` | expected base | `RetryEligible` | `Resume` or `Blocked` |
| `Prepared`, `RetryEligible` | expected base | nothing | `Resume` or `Blocked` |
| any unfinished | read fails | nothing | `Blocked(Unreadable)` |

`Resume { attempts }` means another attempt is allowed by the `RetryPolicy` and
the candidate commit is readable from the local object store. The caller then
re-authorizes `Intent::request()` and calls `promote`, which reads the remote
again, re-checks the permit and sends one compare-and-swap. Otherwise the
operation is `Blocked`: `RetryLimit` (cancel or replan) or `MissingCandidate`
(the commit cannot be sent again). `Unreadable` changes nothing; run recovery
again and escalate if it persists.

## Rollback safety

- Recovery only reads the remote. It never sends an update, never retries and
  never rewrites, deletes or reverts a ref, whoever moved it.
- Divergence is final for the operation: the external change stays, and the
  work is replanned against the new base.
- The intent and every recorded event stay as written; recovery appends at most
  one outcome per operation.
- Running recovery twice is harmless: the second run finds nothing to settle.
- Events that replay refuses are listed by `Promotions::rejected`, not applied.

## Failpoint matrix

`crates/continuum-promotion/tests/recovery.rs` stops a real prepared operation
at each failpoint, restarts (journal reopened, projections rebuilt) and recovers
against a scripted remote:

| Failpoint | Base unchanged | External change while down |
| --- | --- | --- |
| Before intent (authorized, not recorded) | nothing pending, no update | nothing pending, left in place |
| After intent | `Resume`, then one update confirms | `Diverged`, no update |
| After attempt, before send | `Resume`, then one update confirms | `Diverged`, no update |
| After the remote applied, before outcome | `Confirmed`, no resend | `Diverged`, left in place |
| Reply lost after apply (`OutcomeUnknown`) | `Confirmed`, no resend | `Diverged`, left in place |
| After outcome | nothing pending | nothing pending, left in place |

Every row asserts the update count and that a second recovery finds nothing.
Further tests: an unreadable remote blocks and records nothing until it answers;
an exhausted retry policy and a candidate missing from the local object store
block; operations of another repository are left out.

## Limitations

- Evidence logs are re-read by `prepare`, not by recovery: the intent holds the
  validation key, not the logs. A resumed operation relies on its immutable
  intent and a fresh authorization.
- Failpoints are injected at the remote port and by restarting the journal; a
  crash inside a journal append is covered by the journal's own recovery
  (`journal-v1.md`).
- Blocked operations are reported to the caller, not written to the board or
  the journal; escalation to a person is the caller's step.
