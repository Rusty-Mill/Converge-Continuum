# M4 multi-agent vertical slice, version 1

Deliverable for Mill Board #918, the M4 exit. Independent build, test and
review roles produce overlapping changes; Converge imports them, plans them,
validates them on its local workers, has a person authorize one, promotes it
conditionally, reports on Mill Board and replays its journal. It builds on the
M4 crates (#914 coordinator, #925 workers, #1900 admission, #920 scheduler,
#989 evidence, #990 affected scopes, #915 board adapter, #921 telemetry) and the
M3 crates (transactions, groups, planner, validation, authority, promotion,
recovery). It amends no approved decision. No production code changed: the
slice is a test harness and a demo.

## Runbook

```sh
cargo run --locked -p continuum-slice --example m4_slice   # run once, print the report
cargo test --locked -p continuum-slice --test m4_slice     # the same run, asserted, plus recovery and prerequisites
```

Needs only the pinned toolchain and Git: the workspace under test is built
offline with path dependencies, the remote is a local bare repository and Mill
Board is a fixture MCP server. Each run lives in its own temporary directory
and removes it. A run takes about 5 s on the cloud container (debug build,
warm Cargo cache).

## Files

| Path | Role |
| --- | --- |
| `crates/continuum-slice/tests/slice/mod.rs` | Harness: the instance, the agents' desks, the main scenario (`run`) and its report |
| `crates/continuum-slice/tests/m4_slice.rs` | `the_vertical_slice_runs_end_to_end`, `a_lost_reply_is_recovered_from_the_remote_without_resending`, `prerequisites_gate_dependents_across_restart` |
| `crates/continuum-slice/examples/m4_slice.rs` | Prints the report of one run |
| `crates/continuum-slice/src/lib.rs` | Crate docs only |

The harness reuses `continuum-worktree/tests/support` (Git fixture) and
`continuum-board/tests/support/fixture.rs` (fixture Mill Board) by `#[path]`.

**Root edits for owner reconciliation:** the workspace `members` line gains
`crates/continuum-slice`, and `Cargo.lock` gains its package entry (dependencies
already locked). Nothing else at the root.

## Roles

| Role | Who | Does |
| --- | --- | --- |
| Builder | `agent:builder` | claims the feature card, commits `tool/src/lib.rs` (7 → 8) |
| Tester | `agent:tester` | commits `tool/tests/tool.rs`, a test that pins 8 |
| Rival | `agent:rival` | claims its own card, commits `tool/src/lib.rs` (7 → 9) and `NOTES.md` |
| Lead | `human:lead` | issues grants |
| Reviewer | `human:reviewer` | approves grants, independently of the agent |
| Converge | planner, pool, authority, promotions | imports, plans, validates, gates, promotes, reports |

Agents only commit to Git and work their cards; Converge never owns their
development environment. Its workers run in disposable candidate worktrees.

## Scenario

The repository holds a Cargo workspace (`kernel`, `app` depending on `kernel`,
`tool`). The pool has two workers and **one** validation slot.

1. **Board.** Builder and rival read, claim and start their cards (ready →
   building, re-claim: the move drops the claim, as on the live board).
2. **Import.** Each agent's commit is imported and published (`continuum-git`,
   `continuum-store`). `T-feature` carries the builder's and the tester's
   changes; `T-rival` the rival's. Both require the check `test:tool`.
3. **Plan.** `continuum-planner` makes one group per transaction and reports
   path contention on `tool/src/lib.rs`.
4. **Bind.** Each group is materialized (`continuum-group`), the candidate
   commit is the group's tree on the base, and `continuum-affected` plans checks
   from real `cargo metadata` at base and candidate: the feature touches only
   `tool` (`check:tool`, `test:tool`); the rival's `NOTES.md` belongs to no
   member, so it falls back to the full run (6 checks). Inputs bind the
   application, candidate and group (`Inputs::in_group`).
   The group and the application are recorded in the journal at submission.
5. **Admit and validate.** Both are submitted with `Admission::slot`. The
   scheduler admits the feature and defers the rival (`Capacity`, journaled
   once), then admits it when the slot is released. Workers run real
   `cargo check`/`cargo test`; evidence is recorded in the journal and each job
   is reported on its card.
6. **Reuse.** Asked again for the same inputs, the store returns the passing
   evidence, the pool returns the same job, and nothing runs again.
7. **Authorize.** The lead issues a grant for the builder. The builder's own
   approval is refused (`SelfApproval`); preparing unapproved is denied
   (`InsufficientApprovals`); preparing with the rival's evidence is not ready
   (`Mismatch`). The reviewer approves; the intent is recorded. The rival is
   authorized for the same base too.
8. **Promote.** The feature's conditional update lands and is read back
   (`Confirmed`). The rival reads the moved branch first and diverges without
   sending. The coordinator records the job as integrated by the promotion; the
   builder hands the card off (building → v_and_ving) with a handoff comment.
   The rival's card gets a blocker.
9. **Conflict in meaning.** On the new base both old transactions are
   `StaleBase`. The rival rebases (a new commit) and redefines `T-rival`; its
   affected checks fail because the tester's test expects 8: `check:tool`
   passes, `test:tool` fails with the tester's assertion (`left: 9`,
   `right: 8`) in its recorded log. The job fails, its failed evidence is
   recorded and not reusable, the gate refuses it (`NotPassed` for
   `test:tool`), and the card gets a blocker.
10. **Telemetry** is observed from the journal of this first run.
11. **Replay.** The journal is reopened and every projection rebuilt; jobs,
    admission records and promotion phases equal the live ones, no event is
    rejected and the journal verifies.

The second test prepares the feature alone, loses the reply of an update that
landed (`OutcomeUnknown`), restarts, and recovers `Confirmed` from the remote
alone with no update resent; the job is then recorded as integrated.

Another test applies a change onto a base that moves meanwhile, then retries it
where it conflicts, both with real worktrees, and observes `stale_base` and
`conflicted` in telemetry.

The prerequisites test submits a passing prerequisite A, a failing one B and a
dependent D1 needing A on two slots: D1 is admitted only after A's release.
After a restart, A and B are resubmitted and restored from the journal with
their outcomes (#56); a new dependent of B is blocked and cancelled, a new
dependent of A runs, and neither prerequisite is admitted or run again.

**Cargo target directories.** Each candidate tree gets its own
`CARGO_TARGET_DIR`. With one shared directory, two candidates of the same base
validated at once in separate worktrees looked fresh to Cargo's mtime
fingerprints, and the failing candidate's `test:tool` ran the passing one's
test binary and passed (reproduced with the prerequisites test). The directory is part
of the bound environment, so reuse still keys on it.

## Acceptance

| Card asks for | Where |
| --- | --- |
| Changes from existing agents; Converge workers validate without owning agent environments | steps 2, 5 |
| Exact transaction/group provenance | steps 3–4; asserted: every required check runs; `prepare` refuses a target or inputs of another group (#1923) |
| Conservative/affected checks | step 4 (affected `tool`; full on an unowned path) |
| Resource admission | step 5 (one slot, deferral journaled, every reservation released); prerequisites across restart (prerequisites test) |
| Evidence reuse | step 6 |
| Independent manual authorization | step 7 |
| Conditional promotion, remote read-back | step 8 |
| Recovery | lost-reply test; restored prerequisites (prerequisites test) |
| Event replay | step 11 |
| Telemetry from the first run | step 10 |
| Disjoint and conflicting workloads | disjoint paths inside `T-feature`; path conflict (step 8) and semantic conflict (step 9) |
| Mill Board updates | steps 1, 5, 8, 9 |
| Failure-handling tests | self-approval, unapproved, foreign evidence, divergence, stale base, failed checks, lost reply |

## Report

One run on the cloud container (Linux, debug build, 2026-12-20), abridged; the event and
observation counts are from 2026-12-22, when groups and applications were added.
Commit and tree ids are stable across runs (fixed fixture identity); job,
artifact and operation ids bind temporary paths and change per run.

```text
## Plan
- base 2b3ffea6b6d1cc16770926f8f7c8c0c6f5875547; 2 proposals, 0 blocked, 1 contention
- contention: groups 1a42f484656c and 435d5079b132 both change ["tool/src/lib.rs"]
## Validation
- feature: group 1a42f484656c (Compatible), 2 members, affected: tool; checks {"check:tool", "test:tool"}
- rival: group 435d5079b132 (Compatible), 1 members, full (NOTES.md is owned by no member); 6 checks
- rival rebased: group eff56c661eb8 (Compatible), 1 members, affected: tool; checks {"check:tool", "test:tool"}
- reuse: passing evidence found = true; runs recorded for the feature inputs = 1
## Admission
- +0 ms feature: admitted, 1 slot
- +0 ms rival: deferred: Capacity
- +451 ms feature: released: Passed
- +451 ms rival: admitted, 1 slot, waited 451 ms
- +1272 ms rival: released: Passed
- +2926 ms rival rebased: admitted
- +3278 ms rival rebased: released: Failed
## Authorization and promotion
- agent self-approval: Refused(SelfApproval)
- unapproved prepare: Denied(InsufficientApprovals { have: 0, need: 1 })
- prepare with the rival's evidence: NotReady(Mismatch(Application))
- feature: Confirmed; rival: Diverged (observed 2a5e5551a4d0c397d232d319b8965ce5c00891d7); remote main 2a5e5551…; updates sent 1
- re-plan: T-feature@1 and T-rival@1 blocked: StaleBase (defined on 2b3ffea6…)
- rebased rival: job Failed; prepare: NotReady(NotPassed { check: "test:tool", status: Failed { code: Some(101) } })
## Mill Board
- feature #1918: v_and_ving: [note] verified, [note] integrated by promotion:…, [handoff]
- rival #1919: building, claimed: [note] verified, [blocker] diverged, [blocker] failed after 1 attempts
## Replay
- 45 journal events; jobs equal; admissions 7 = 7; operations equal; rejected 0; integrity verified
## Telemetry
- 43 observations, 0 rejected; queue wait p50 2 ms / p90 394 ms; execution p50 391 ms;
  job outcomes failed=1, integrated=1, verified=1; integration lag 1 open; no findings (n < 5)
```

Times are from one run and show order of magnitude on this fixture, not a cost
model.

## Deferred, and why

- **Real agents and the live board.** Agent commits are made by the fixture and
  Mill Board is the fixture MCP server from #915 with the live board's claim,
  revision and gate rules. No live card is touched. The human sign-off move
  (v_and_ving → done) is a gate and is not attempted.
- **Hosted merge path.** The remote is a local bare repository updated by
  `GitRemote` compare-and-swap. The GitHub merge-API path (#916) needs a strict
  ruleset on a real repository; not exercised.
- **Evidence logs into `Promotions::prepare`.** `EvidenceStore::logs` borrows
  the journal while `prepare` needs it mutably, so the harness reads the
  evidence's logs out first; the gate still verifies every byte. An owned log
  view would remove the copy (follow-up card proposed).
- **Recording integration.** The pool owns its coordinator and has no
  integration call, so the harness records `integrated` through a second
  coordinator over the same journal; the pool replays it.
- **Pool behind `ExecutionPort` / MCP job tools.** Not used; resolving a task
  name to a pool task needs a decision (see #1887 notes).
- **Graph evidence.** The planner runs without a graph, so related-change
  contention is reported as unassessed; only path contention is shown.
- **Fetching.** After promotion the harness moves the local branch to the
  remote head, as a fetch would. Rebasing is the agent's work, not Converge's.
- **Coalescing in flight.** Reuse is shown through the store and job identity;
  `Coalescer` (concurrent identical requests) is covered by #989's tests.
- **Telemetry gaps.** Promotions are counted only; resource use and agent cost are not journaled (`telemetry-v1.md`).
- **Branch spelling.** Transactions and the planner name `refs/heads/main`;
  authority and promotion name `main`. The harness maps them.

## Limitations

- Restarts are in-process (journal reopen), as in M3; no process is killed.
- Checks run as the caller's user, unsandboxed (validation-v1 limits).
- Workers are threads in one process; one host.
