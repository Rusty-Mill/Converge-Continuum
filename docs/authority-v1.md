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
  clock.
- `Authority` is the journal projection plus the commands below. It reads
  decision times from an injected `Clock` (`SystemClock` in production), never
  from the party being authorized, and refuses a reading earlier than the last
  decision recorded for the repository (`ClockRegressed`).

## Levels

`Level::Analysis` (1) promotes nothing, even with a grant. `Level::Preparation`
(2) promotes only under an explicit manual grant. `Level::Integration` (3) is
representable, so a request for it can be named and refused, but `install` and
`change_policy` refuse it (`LevelThreeUnavailable`). `Policy::initial(admins)` is
Level 2 with no branches and no approvers: nothing can be promoted until an admin
names both.

## Policy

`Policy { level, branches, approvers, min_approvals, admins }`, versioned per
repository by its position in the policy stream. `install(admins)` is operator
configuration: it writes only `Policy::initial(admins)`, which promotes nothing,
and is refused once a policy exists. `change_policy` needs a current admin and
the expected version (`PolicyConflict` otherwise, also when another writer got
there first). A narrowing change needs one admin. A change that broadens
authority (higher level, fewer approvals, or any new branch, approver or admin)
needs a cosigner, a different current admin (`NeedsCosigner`), and may add
neither of them to `approvers` or `admins` (`SelfElevation`). So two admins
cannot elevate each other. The exception is a repository installed with one admin
whose admins never changed: nobody could cosign, so that admin may broaden alone,
but still not in their own favour. Any change of admins, also replacing the one
with another, ends the exception for good.
The two `AuthContext`s must come from separate authentications; building them
is the adapter's job, as everywhere in `continuum-ports`. Every grant names the
policy version it was issued under, so any policy change makes older grants stale.

## Grants and approvals

A `Grant` authorizes one promotion: repository, branch, expected base, candidate,
the exact group (transaction versions), one actor, the policy version, and a
validity window `[not_before, expires)`. Its id is the SHA-256 of its encoding.
Only a current approver or admin may issue one, under the current policy
version. Each approver records its own approval with an `EvidenceRef` (the
reviewer's record) while the grant is live (not revoked, not expired, not
stale); the actor cannot approve its own grant. The grant's actor, an approver
or an admin may revoke it. Repeating an identical issue, approval or revocation
returns success without writing, after the same permission checks.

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
request again at `Stage::Promote` against current state and the clock's time,
so a revocation, expiry or policy change between preparing and promoting is
caught. A `Permit` comes only
from an allowed `authorize`. #910 must call `recheck` immediately before the ref
update and promote only on an allowed result.

Every decision, allowed or denied, is appended as its own `authority.decision`
event, keyed by its position in the repository's decision stream, so identical
attempts are each recorded: stage, target, actor, validation evidence, grant id,
policy version, the approvals that counted (approver and evidence reference),
time and verdict. Its id is the SHA-256 of that
encoding; the journal's hash chain makes the history tamper-evident.
`Authority::decisions` lists the accepted ones. The resulting authoritative revision is
recorded by #910's outcome events, which reference the decision id.

## Storage

| Stream | Events |
| --- | --- |
| `authority/policy/<sha256(repo)>` | `authority.policy`, expected versions exact |
| `authority/grant/<grant id>` | `authority.grant`, `.approval`, `.revocation` |
| `authority/decisions/<sha256(repo)>` | `authority.decision` |

Payload schema 1: big endian, length-prefixed, strict (no trailing bytes,
unknown tags, or set members out of strictly increasing order), so each value
has one encoding. Policy and decision commands are keyed by stream position;
grant, approval and revocation commands by content, so a retry replays.

`Authority` catches up from its last cursor before every call. It applies the
new events to a copy of its state and keeps the copy only if replay completes,
so a read failure leaves state and cursor unchanged. Each `authority.*` event is
checked again against the rules of the command that writes it, on that
command's stream. An event that fails (a direct journal write that skipped the
rules, a malformed payload, a wrong stream or schema) confers nothing and is
listed by `Authority::rejected`; it never stops the journal from loading. A
decision event must be one the replayed state would have produced at its own
time: the same verdict, counted approvals and policy version, re-derived with
`evaluate` (the record's verdict says whether the actor held `Promote`), and not
dated before the repository's previous decision. So a written-in decision cannot
claim an impossible `Allowed`. Its time is not compared with the clock, so the
accepted history does not depend on when it is loaded: a decision dated after
the clock (a clock that ran back across a restart) is kept and blocks new
decisions with `ClockRegressed` until the clock passes it. That fails closed: a
direct journal writer can deny service this way but cannot gain authority.
`Authority::decisions` lists only accepted decisions.
Events of other kinds are skipped, so the journal is shared with other
components. Time-dependent rules (expiry at approval) are checked by the
command only.

## Validation

`crates/continuum-authority/tests/authority.rs`: allowed then re-checked;
ready-but-ungranted and missing `Promote` denied; unknown grant and missing
policy; each scope field; branch outside policy; revocation and expiry caught at
the promotion boundary; not-yet-valid; a clock running backwards refused; stale
grants after a policy change; too few, self, non-approver and stale approvals;
Level 1 denial and Level 3 refusal; non-admin, lone-admin, self-elevating,
mutually elevating and stale policy changes refused; install limited to the
initial policy; issuing and revoking rights; identical attempts each audited;
state rebuilt after restart with foreign kinds skipped and malformed or
off-stream authority events rejected; a forged policy event by a non-admin
written straight to the policy stream confers nothing; written-in decisions
the state could not have produced rejected without moving the clock mark;
history dated after a regressed clock kept, failing closed after restart;
branch name rules.

Limitations: principals are deterministic local names; authentication is the
`AuthContext` builder's job. A grant is not consumed by a promotion, so a permit
can be re-checked more than once; #910's expected-base check stops reuse after
the branch moves, and #910 may record a consuming outcome event.
