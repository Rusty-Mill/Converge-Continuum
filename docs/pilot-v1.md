# Stage 2 pilot, version 1

Mill Board #1984. The pilot is for Converge to land a few named pull requests
through GitHub's own merge, on a branch made for it. Code: `crates/continuum-pilot`.

Nano approved stage 2 on 2026-12-24 and chose the target the same day: the branch
`converge-pilot` of Rusty Mill, for at most five pull requests that Nano names,
over seven days, each with a passing required check and an independent approval.
Choosing it also accepted that redundant work was never measured on real pull
requests ([shadow-v1.md](shadow-v1.md)). Rusty Mill's `main` and its merge queue
stay as they are and remain the only way to `main`.

**No pull request has been landed yet.**

## The plan

```json
{
  "schema": "continuum-pilot/v3",
  "repository": "owner/name",
  "branch": "the-target-branch",
  "from": "the full id of the commit the branch started from",
  "pulls": [1, 2],
  "starts": 1798156800,
  "ends": 1798761600,
  "required_checks": [{ "name": "required-gate", "app": 15368 }],
  "min_approvals": 1,
  "approvers": ["a-github-login"],
  "signer": "another-github-login"
}
```

`starts` and `ends` are Unix seconds, and the end is not included. `app` is the
GitHub App trusted to report the check (15368 is GitHub Actions). `approvers` are
the accounts whose review may authorize a landing. `signer` is the
person who agreed to the plan. The plan started with two signers. Nano decided on
2026-12-24 that it is one, because there is no other person. The signer still
cannot be an approver, so a landing needs two accounts. If one person holds both,
the review is a separate step but not a second person's judgment.

Every field is required and an unknown one is refused, so a misspelled bound is
an error and not a missing bound. More than five pull requests or seven days is
refused too.

## Signing it

The signer signs the plan file itself with their own SSH key:

```bash
ssh-keygen -Y sign -n converge-pilot -f ~/.ssh/id_ed25519 plan.json
```

This writes `plan.json.sig`. The signature covers the exact bytes, so any later edit
needs a new one. It says more than a GitHub
approval or comment can: tools often act on GitHub under a person's login, and
a key with a passphrase or on a hardware token stays with the person.

Which key is the signer's is set on the machine that lands, by its administrator
and not by the plan, in `/etc/converge-pilot/allowed_signers`:

```
another-github-login ssh-ed25519 AAAA...
```

That file, `/usr/bin/ssh-keygen`, which checks the signature, and every directory
above both must belong to root and be writable by nobody else. The runner must not
run as root. The name is the plan's `signer` in lower case. `continuum-pilot
verify` checks all of this, except who runs it, and prints the plan as the program
reads it.

## Switching it on

A signature agrees to a plan. It does not start the pilot. That is a separate step
by the machine's administrator, for one exact plan file:

```bash
sha256sum plan.json | sudo tee /etc/converge-pilot/active
```

`land` refuses while that file is missing or holds another digest, is not a regular
file, or could be changed by anybody but root. It checks all of that when it starts,
after validation, and as the last thing before it sends the merge request. A stop at
that last check is recorded as not sent, so it holds nothing up later.

`sudo rm /etc/converge-pilot/active` stops the pilot. It cannot call back a request
that has left: one in flight, or one whose answer was lost, may still merge. Its
outcome is not read until the plan is switched on again.

## Run

```bash
continuum-pilot verify plan.json
continuum-pilot preflight plan.json
continuum-pilot dry-run plan.json <pull> <head> <work> <toolchain_bin> [seed_target_dir]
continuum-pilot land plan.json <pull> <head> <work>
```

`preflight` lists everything that holds each pull request, and only reads.

`dry-run` takes one pull request at the exact head a person names, checks it,
validates that head and checks it again. It merges nothing.

**`land` merges.** It does the same for one pull request and then asks GitHub to
merge exactly that head into the plan's branch. It holds the branch's journal from
start to end. It reports success only when the branch holds the merge; otherwise it
fails, and the next run reads the outcome first.

`land` takes neither a toolchain nor a seed, because both decide what counts as
validated. Its `cargo` and `rustc` come from
`/usr/local/lib/converge-pilot/toolchain/bin`. That toolchain and everything in it
must belong to root, be writable by nobody else and hold no links. Every landing
builds from nothing, so it takes longer than a rehearsal with a seed. Only root and
the account that runs the program may be able to write `<work>` or replace a
directory above it.

## What holds a pull request

- the time is outside the plan's window;
- the branch does not exist, or only accepts its merge queue;
- the head's first parent is not the branch tip. Then the tree that was validated
  is the tree that lands. Each landing moves the tip, so the next pull request has
  to be updated, checked and approved again;
- the branch already holds as many commits since `from` as the plan names pull
  requests. They are counted on GitHub, so a restart or a lost journal does not
  reset the count, and anybody's commit counts;
- anything the merge gate in [merge-v1.md](merge-v1.md) holds: its checks,
  independent approvals of the exact head, GitHub's own merge state, and whether
  the branch requires heads to be up to date.

Every hold is listed, not only the first. An answer that cannot be read is an
error and never a pass. GitHub works out a merge state when it is first asked,
so `unknown` can clear on a second run.

## How one lands

Only a signed plan can land. `land` takes the branch's journal and no plan. The
journal is opened only from a plan whose signature was checked, holds that plan
and lies on the site that checked it. Outside the crate, a site can only be the
operator's fixed places below, so a caller cannot bring its own keys or journal.

Each branch has one journal, under `/var/lib/converge-pilot`, in a directory named
from the repository and the branch. No argument moves it, so a second run meets
the first one's lock and its unfinished merge. The administrator creates
`/var/lib/converge-pilot` for the runner's account; the program never does, so a
missing one stops it. So does a link in its place or one that others can write. Once the journal has recorded anything, it serves only that
plan: a longer window or other pull requests are refused.

1. **Settle.** An earlier merge request with no recorded outcome is read from
   GitHub. If the branch holds its landing, that is recorded. If not, and the pull
   request is open or reads as merged, nothing else lands: an unmoved branch does
   not show that a delayed request will not still take effect. It is given up only
   when GitHub refused it, or when the pull request is closed unmerged, because
   then it cannot merge any more. No request is repeated to find out.
2. **Check.** Everything above.
3. **Validate** with the shadow engine and its sandbox (policy `shadow@3`,
   leaving no file out), on the branch tip. GitHub's `required-gate` must also have passed on the same
   head, so a pull request needs both.
4. **Authorize.** The plan becomes the policy: one branch, Level 2, its approvers.
   Only their reviews count, here and at the merge. Each approver's review of this exact head is recorded as their approval of one
   grant, for this head on this base. The grant lasts ten minutes and never
   longer than the plan.
5. **Merge.** Everything is read again, then again at the moment of the merge.
   The one write is GitHub's merge with the head pinned, sent at most once per
   operation. It is recorded as landed only when the branch holds a merge commit
   whose parents are exactly the validated base and head.

The journal links the validation job, pull request, grant, decision and merge
commit. Validation records go to `<work>/records.jsonl`, in shadow mode's format,
for the comparison with the M5 criteria.

## Which pull requests to name

Rusty Mill deletes a pull request's branch when it merges. Landing an original
on the pilot branch would delete the branch that its pull request to `main`
needs. So the plan names copies: a new branch whose one commit on the pilot tip
merges the original's head.

To undo the pilot, close the copies and delete `converge-pilot`.

## First preflight, 2026-12-24

Six open pull requests against `main` of Rusty Mill, the GitHub adapter's first
use on the live API: none could land. The branch only accepts its merge queue,
it does not require heads to be up to date, and none had an approval of its
current head.

## If a merge request is delayed

Take a request that was sent, got no answer, and takes effect later.

- With the same journal, nothing is sent until it is seen to land or its pull
  request is closed. The tests cover both.
- With another journal, nothing knows of it. GitHub still merges a pull
  request once, so asking again for the same one cannot land it twice. For
  another one, the late landing moves the tip, and the branch's strict rule then
  makes GitHub refuse a head that lacks it. This rests on GitHub enforcing that
  rule at the merge. It is not tested live.

## Before the first real landing

The program enforces these. `land` refuses without them:

- the machine's fixed places, set up by its administrator, and an account that is
  not root;
- the signature on the exact plan, and the switch above for the same bytes;
- everything under "What holds a pull request", and validation in the sandbox.

The program cannot tell whether these are true. The person who switches it on
decides:

- **One machine.** The journal is local: a second machine has its own and does not
  see the first one's unfinished merge.
- **Live evidence.** All evidence for the merge step is synthetic. The first landing
  is the first one ever, so start with one pull request and look at the result.

## Limits

- The merge request has only been tested against a stand-in for GitHub's API over
  a real local repository, never against GitHub.
- The checks run in the sandbox without credentials. `gh`, which can merge, runs
  outside it, as the operator, with whatever access the operator's login has.
- The signature covers the plan. The runner then writes the policy and the
  approvals into the journal in those people's names, and reviews are what
  GitHub's API says. Whoever can write the journal can change it.
- The program and `ssh-keygen` are trusted. Somebody who replaces either on the
  machine can skip the signature. A site only passes on Linux: Windows has no
  check of who may write a file, and macOS links `/etc` and `/var`.
- `required-gate` on a pull request runs Linux and Windows clippy. Windows tests
  run in Rusty Mill's merge queue, which the pilot branch does not have.
- The merge queue is read from rulesets. One set by classic branch protection is
  not seen.
- If the process stops between confirming a landing and recording its merge
  commit, the landing is confirmed but the journal has no commit id for it.

## Root edits for owner reconciliation

The root `Cargo.toml` gained the `crates/continuum-pilot` member and `Cargo.lock`
its entry, which now lists more workspace crates and `sha2`. Both files belong to
the sibling project. No new third-party package was added: `sha2` was already
locked.
