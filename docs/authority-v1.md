# Promotion authorization, version 1

Implementation contract for Mill Board #988. It applies the v0.4 "Autonomy and
Authority Model" addendum (readiness and authorization are separate; three
levels, start with 1 and 2; least-privilege, time-bounded, revocable permissions
enforced at the integration boundary; every attempt audited; no self-granted
authority) and the v1.0 rule that authorization is evaluated before integration
intent is recorded. It amends no approved decision.

## Scope

In: one policy per repository, explicit manual grants for one exact promotion,
approvals recorded by approvers, revocation, a pure decision function, an audit
record for every attempt, and a second check at the promotion boundary.
Everything is stored as `authority.*` events in the shared #985 journal.

Out, as the addendum leaves them open: risk tiers, a default permission matrix,
the approval mechanism and its UI, emergency rollback authority, Level 3
eligibility, an identity provider. Integration intent and the conditional ref
update are #910. Readiness is #909.

## Crate

`crates/continuum-authority`, depending on `continuum-ports` (`AuthContext`,
`Permission::Promote`, `Principal`, `RepositoryId`, `EvidenceRef`,
`GroupDefinition`), `continuum-journal` and `continuum-kernel`.

- `evaluate(auth, policy, grant, request, now)` is the decision: no I/O, no
  clock. Time is the caller's `Millis`.
- `Authority` is the journal projection plus the commands below.

## Levels

`Level::Analysis` (1) promotes nothing, even with a grant. `Level::Preparation`
(2) promotes only under an explicit manual grant. `Level::Integration` (3) is
representable, so a request for it can be named and refused, but `install` and
`change_policy` refuse it (`LevelThreeUnavailable`). `Policy::initial(admins)` is
Level 2 with no branches and no approvers: nothing can be promoted until an admin
names both.

## Policy

`Policy { level, branches, approvers, min_approvals, admins }`, versioned from 1
per repository. `install` writes version 1 and is operator configuration: it
needs no principal and is refused once a policy exists. `change_policy` needs a
current admin and the expected version (`PolicyConflict` otherwise). A change
that broadens authority (higher level, fewer approvals, or any new branch,
approver or admin) may not add its own author to `approvers` or `admins`
(`SelfElevation`). An admin may name someone else; that is the explicit,
authorized action the addendum requires. Every grant names the policy version
it was issued under, so any policy change makes older grants stale.

## Grants and approvals

A `Grant` authorizes one promotion: repository, branch, expected base, candidate,
the exact group (transaction versions), one actor, the policy version, and a
validity window `[not_before, expires)`. Its id is the SHA-256 of its encoding.
Only a current approver or admin may issue one. Each approver records its own
approval with an `EvidenceRef` (the reviewer's record); the actor cannot approve
its own grant. The grant's actor, an approver or an admin may revoke it.

## Decision

Checked in this order; the first failure is the denial:

1. `AuthContext` holds `Promote` on the repository (`MissingPromoteGrant`).
2. A policy exists (`NoPolicy`) at Level 2 (`LevelForbids`).
3. The request names a grant (`NoAuthorization`) that was issued
   (`UnknownAuthorization`), is not revoked, and `now` is in its window
   (`NotYetValid`, `Expired`).
4. The grant's policy version is current (`StalePolicy`).
5. Repository, branch, base, candidate and group equal the grant's, the branch is
   in the policy, and the caller is the grant's actor (`WrongScope(field)`).
6. At least `min_approvals` approvals from current approvers other than the actor
   (`InsufficientApprovals`).

Validation evidence in the request is recorded but is never an input to the
verdict: a ready candidate with no grant is denied.

## Audit and the promotion boundary

`authorize` decides at `Stage::Prepare`. `recheck(permit)` decides the same
request again at `Stage::Promote` against current state, so a revocation, expiry
or policy change between preparing and promoting is caught. A `Permit` comes only
from an allowed `authorize`. #910 must call `recheck` immediately before the ref
update and promote only on an allowed result.

Every decision, allowed or denied, is appended as an `authority.decision` event:
stage, target, actor, validation evidence, grant id, policy version, the approval
references that counted, time and verdict. Its id is the SHA-256 of that
encoding; the journal's hash chain makes the history tamper-evident.
`Authority::decisions` lists them. The resulting authoritative revision is
recorded by #910's outcome events, which reference the decision id.

## Storage

| Stream | Events |
| --- | --- |
| `authority/policy/<sha256(repo)>` | `authority.policy`, expected versions exact |
| `authority/grant/<grant id>` | `authority.grant`, `.approval`, `.revocation` |
| `authority/decisions/<sha256(repo)>` | `authority.decision` |

Payload schema 1: big endian, length-prefixed, strict (no trailing bytes,
duplicate set members or unknown tags). Command keys are derived from content,
so a retried command replays instead of duplicating. `Authority` catches up from
its last cursor before every call and skips events of other kinds, so it shares
the journal with other components.

## Validation

`crates/continuum-authority/tests/authority.rs`: allowed then re-checked;
ready-but-ungranted and missing `Promote` denied; unknown grant and missing
policy; each scope field; branch outside policy; revocation and expiry caught at
the promotion boundary; not-yet-valid; stale grants after a policy change; too
few, self and non-approver approvals; Level 1 denial and Level 3 refusal;
non-admin, self-elevating and stale policy changes refused; issuing and revoking
rights; the initial policy promotes nothing; every attempt audited and the state
rebuilt identically after restart with foreign events in the journal.

Limitations: principals are deterministic local names; authentication is the
`AuthContext` builder's job. A grant is not consumed by a promotion; #910's
expected-base check stops reuse after the branch moves.
