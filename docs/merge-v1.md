# Git review and merge path, version 1

Implementation contract for Mill Board #916 (M4). Code: `crates/continuum-merge`.
It applies the card's acceptance: Git first for branches, PRs, CI and merge
outcomes; independent review and approval enforced; no forced merge. It reuses
#988 (`continuum-authority`) and the #910/#911 conditional promotion and
reconciliation protocol (`continuum-promotion`) unchanged, and amends no
approved decision.

## Two adapters, two jobs

| Side | Port | Adapter | Writes |
| --- | --- | --- | --- |
| Git source and refs | `continuum_promotion::Remote` | `GitRemote` (unchanged) | one compare-and-swap ref update |
| Hosting (PRs, checks, reviews) | `continuum_merge::Hosting` | `GitHub<F: Fetch>`, `GhCli` | none |

The hosting port is read only. Converge never calls a provider merge endpoint:
GitHub's merge and update-ref APIs cannot carry the expected-base precondition
(see `promotion-v1.md`). The branch moves only by `GitRemote`'s leased,
fast-forward-only push of the pull request's exact head. A fast-forward of the
base to the head is also what GitHub records as the pull request being merged,
so the provider follows Git rather than the other way round.

`GitHub` issues only GETs (`pulls/{n}`, `commits/{sha}/check-runs`,
`pulls/{n}/reviews`, `per_page=100&page=N`, at most 50 pages) through a `Fetch`
port. `GhCli` uses whatever `gh` already holds; no credential handling changes.
Unknown review states, a completed check without a conclusion and missing
fields are refused, not guessed. Pending (unsubmitted) reviews are dropped.

## The gate

`assess(rules, target, observation)` is pure. `Rules` name at least one required
check (checks on the exact head are mandatory), each bound to the one producer
trusted to report it (`RequiredCheck { name, app }`, the GitHub App id), and a
minimum of approvals. The
candidate is ready only if all of these hold; otherwise every failing reason is
returned as a `Hold`:

- the pull request is open, not a draft, and targets `target.branch`;
- its head is exactly `target.candidate` (`StaleHead` otherwise);
- the remote branch still holds `target.expected_base` (`BaseMoved`);
- the provider reports its own merge rules satisfied (`Protected` otherwise):
  GitHub's `mergeable_state` is `clean`, `unstable` or `has_hooks`. That state is
  GitHub's evaluation of branch protection and rulesets (required reviews,
  code owners, required checks); `blocked`, `behind`, `dirty`, `draft`,
  `unknown` or a missing value all hold;
- no two records share an id with different contents (`Contradictory`), so the
  order evidence is read in can never decide;
- the latest run (highest id) of each required check, from its trusted producer,
  on the candidate succeeded;
  pending, failed, cancelled, neutral and skipped all hold, and runs on other
  commits never count;
- no reviewer's latest decisive review requests changes (comments do not change
  a reviewer's standing; a dismissal clears it);
- at least `min_approvals` reviewers other than the pull request's author
  approved the candidate commit itself. An approval of an earlier head is stale.

## Flow

1. `Merges::prepare` reads the provider and the remote (`observe`), runs the gate,
   then `Promotions::prepare`, which gates validation evidence, checks the
   candidate commit and asks the authority (`authorize`, Prepare stage). Only
   then is the link written. A hold, a failed read or a denial records nothing
   here; the authority audits its own decision.
2. `Merges::promote` reads again and re-runs the gate at the promotion boundary,
   so a pushed head, a moved base, a re-run check or a new change request since
   preparing holds with nothing sent and the operation left `Prepared`. Then
   `Promotions::promote` re-checks the grant and sends the compare-and-swap.
   If the remote already holds the candidate, the gate is skipped and the
   protocol runs over a confirm-only remote whose compare-and-swap is always
   `NotSent`: it confirms if the candidate is still there, and if the branch
   went back to the base before the protocol's own read, it records `Failed`
   with nothing sent. A write is never reachable without a passing gate.
3. Ambiguous outcomes are the promotion protocol's: `OutcomeUnknown` until
   `Promotions::reconcile` (or `recover` after a restart) reads the remote.
   The provider's own view never settles an outcome.

Independent approval is required twice, by design: on the provider (the gate)
and in the authority grant (`min_approvals` approvers other than the actor).
`review_evidence(repository, pull, review)` gives an approver the `EvidenceRef`
to record with its authority approval when that approval is a provider review.

## Traceability

| Stream | Event |
| --- | --- |
| `merge/<operation id>` | `merge.link`: coordinator `JobId`, pull request number, head |

Payload schema 1: job (32 bytes), pull number (u64 big endian), object format
byte, object id bytes; strict length. Written once with `NoStream` and key
`merge/<operation id>/link`; an identical retry replays, another job or pull
request for the same operation is `LinkConflict`. `Merges::trace` joins the link
with the promotion operation: job → pull request → operation → phase, and the
merged commit once `Confirmed`. A Mill Board card reaches the job through the
job's subject (`mill-board/card/<uuid>`, #915), so no card id is stored here.

## Validation

`crates/continuum-merge/tests/merge.rs` reuses the promotion fixture (a real
validated candidate, a real authority grant) with a scripted provider:

| Card case | Test |
| --- | --- |
| Traceable PR to merged commit | real bare remote confirms; trace survives restart |
| Stale head | held before preparing (nothing recorded) and at promote (nothing sent) |
| Changed base | held before preparing and at promote, nothing sent |
| Missing approval | none, author-only, stale-head approval; provider-approved but no authority approval is `Denied` |
| Failed checks | failed, missing on the head, re-run pending at promote |
| Ambiguous provider outcome | provider unreadable records nothing; lost update reply stays unmerged until reconcile confirms one update |

Also: a head already on the branch confirms without sending, and one reverted
before the protocol's read is refused unsent; unsatisfied provider protection
holds; a provider claiming
"merged" moves nothing; adapters for another repository are refused; one link
per operation. Unit tests cover the gate rules, the GitHub decoding and
pagination, and the link codec.

## Limitations

- `GitHub` is tested against canned responses, not the live API.
- Only check runs are read; legacy commit statuses are not. A required check
  reported only as a status reads as missing (fails closed).
- Provider protections are enforced through GitHub's own `mergeable_state`,
  read fresh at both gates, not by reading the protection settings (that needs
  admin access). Between that read and the push the rules could change; the push
  identity should therefore be one that cannot bypass branch protection, so the
  server re-enforces them at the update. Converge cannot verify that property.
- The `Fetch` port and `GhCli` duplicate `continuum-history`'s (about 20 lines);
  sharing them needs a home both crates can depend on.
- No Level 3: every promotion still needs a manual grant (#988).
