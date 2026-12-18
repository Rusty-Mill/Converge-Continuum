# M3 correctness proof, version 1

Deliverable for Mill Board #912, the M3 exit. It runs the six recovery cases of
the v1.0 specification (p. 24) across several agents' validated changes against
a real bare Git remote, and reports what each case did. It builds on
`promotion-v1.md` (#910) and `recovery-v1.md` (#911) and amends no approved
decision. No production code changed: the proof is a test slice and a demo.

```sh
cargo run --locked -p continuum-promotion --example m3_proof   # report
cargo test --locked -p continuum-promotion --test m3_proof     # same runs, asserted
```

## Files

| Path | Role |
| --- | --- |
| `crates/continuum-promotion/tests/m3/mod.rs` | Scenarios, fault-injecting remote, tally and report |
| `crates/continuum-promotion/tests/m3_proof.rs` | One test per case (CI) |
| `crates/continuum-promotion/examples/m3_proof.rs` | Bounded demo: runs every case, prints the table, asserts the invariants |
| `crates/continuum-promotion/tests/common/mod.rs` | Shared fixture; gains `Agent::validate`, `grant_for`, `prepare_as` |

No root `Cargo.toml`, `Cargo.lock` or CI change.

## Setup

Each case builds an isolated instance in its own temporary directory: a local
repository, a bare remote holding the base, a journal, an authority with a
scoped test policy (Level `Preparation`, approvers alice and bob, one approval)
and a promotion projection. No production Level 3 policy is installed.

Up to three agents (alpha, beta, gamma) each commit their own file on the base.
Each change is imported and published (`continuum-git`), resolved into a
closure, applied in its own candidate worktree, validated there
(`continuum-validation`), granted per agent and prepared (`continuum-promotion`).
Every agent's candidate expects the same base, so they compete for one branch.

Faults are injected by `Faulty`, a wrapper around the real `GitRemote`: it
crashes (panics) before sending, after the remote applied, or during the
read-back that confirms; or applies and then loses the reply. "Restart" drops
and reopens the journal and rebuilds every projection; recovery then runs
`Promotions::recover` and resumes what it allows with a fresh authorization.

## Cases

| Case | What happens | Expected |
| --- | --- | --- |
| 1 crash before durable intent | alpha authorized, no intent; beta's intent recorded; restart | only beta recovered and confirmed; alpha leaves nothing |
| 2 crash after intent, before update | three intents, restart | all resumable; one update confirms, two diverge without sending |
| 3 lost response after successful update | alpha applied, reply lost (`OutcomeUnknown`); beta pending; restart | alpha confirmed from one read, beta diverged, no resend |
| 4a competing promotions, one instance | three agents promoted in turn | one confirms, two diverge, one update sent |
| 4b competing promotions, two instances racing | two instances (own journal and authority) released by a barrier against one bare remote, 4 rounds | each round both send, the server lock admits one; one confirms, one diverges |
| 5 external unexpected ref change | beta crashes before send; external push; alpha promotes live; restart | both diverge with the external commit observed; nothing sent; the external commit stays |
| 6 crash during confirmation/projection | alpha applied, crash on the read-back; restart; then a replayed command and a duplicate outcome event | alpha confirmed without resend; replay adds nothing; duplicate refused on rebuild; projection unchanged |

## Measures

For every operation the tally compares its final phase with the remote ref and
with the updates the remote actually applied:

- **False success**: `Confirmed` while the remote does not hold the candidate.
- **False failure**: `Diverged`, `Failed` or `Canceled` while the remote holds or
  applied the candidate.
- **Duplicate promotion**: one candidate applied more than once; also applied
  updates must equal confirmations.
- **Explicit divergence**: every `Diverged` records the value it observed, and
  that value is still on the remote (nothing rolled back).
- **Source integrity**: each agent's change, re-imported from its Git commit,
  equals the published change byte for byte and re-verifies against its ID.
- **Recovery time**: wall time from the restart (journal reopen) until every
  operation is settled, including the resumed update where there is one.

## Report

One run on the cloud container (Linux, debug build, 2026-12-18):

| Case | Agents | Ops | Sent | Applied | Confirmed | Diverged | False success | False failure | Duplicate | Sources intact | Refused events | Recovery |
| --- | --: | --: | --: | --: | --: | --: | --: | --: | --: | --- | --: | --: |
| 1 crash before durable intent | 2 | 1 | 1 | 1 | 1 | 0 | 0 | 0 | 0 | yes | 0 | 407.8 ms |
| 2 crash after intent, before update | 3 | 3 | 1 | 1 | 1 | 2 | 0 | 0 | 0 | yes | 0 | 717.5 ms |
| 3 lost response after successful update | 2 | 2 | 1 | 1 | 1 | 1 | 0 | 0 | 0 | yes | 0 | 178.2 ms |
| 4a competing promotions, one instance | 3 | 3 | 1 | 1 | 1 | 2 | 0 | 0 | 0 | yes | 0 | n/a |
| 4b competing promotions, two instances racing | 2 | 8 | 8 | 4 | 4 | 4 | 0 | 0 | 0 | yes | 0 | n/a |
| 5 external unexpected ref change | 2 | 2 | 0 | 0 | 0 | 2 | 0 | 0 | 0 | yes | 0 | 95.7 ms |
| 6 crash during confirmation/projection | 2 | 2 | 1 | 1 | 1 | 1 | 0 | 0 | 0 | yes | 1 | 181.2 ms |

Across all cases: zero false successes, zero false failures, zero duplicate
promotions, every divergence explicit, every source change unchanged. The test
binary asserts the same invariants and the confirmed/diverged counts per case;
it passed 12 consecutive local runs (48 race rounds).

Recovery times are from a single run and are dominated by spawning `git`
(each restart re-reads the remote and, where resumed, pushes). They show the
order of magnitude on this fixture, not a cost model.

## Limitations

- Crashes are panics caught in-process plus a journal reopen, as in #911; a
  crash inside a journal append is covered by the journal's own recovery
  (`journal-v1.md`). No separate process is killed.
- The race (4b) exercises the Git server's ref lock between two instances over a
  local bare remote. Network faults of a real server are represented by the
  injected lost reply, not reproduced on a network.
- Agents' changes touch disjoint files on one base; overlapping changes are
  classified earlier by the planner (`integration-planner-v1.md`) and are not
  promoted together, so they are not re-proved here.
- Blocked recoveries (unreadable remote, retry limit, missing candidate) are
  covered by `tests/recovery.rs`, not by this report.
