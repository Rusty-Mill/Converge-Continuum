# Stage 2 pilot preflight, version 1

Mill Board #1984. Before Converge merges anything, this lists what holds each
pull request a person named for the pilot. It only reads. Code:
`crates/continuum-pilot`.

Nano approved stage 2 on 2026-12-24. The approval did not name a repository,
branch, pull requests or duration, which
[m5-comparison-v1.md](m5-comparison-v1.md) requires, so no pilot can run yet.
This crate cannot merge.

## Run

```bash
cargo run --locked -p continuum-pilot -- preflight plan.json
```

```json
{
  "schema": "continuum-pilot/v1",
  "repository": "owner/name",
  "branch": "the-target-branch",
  "pulls": [1, 2],
  "starts": 1798156800,
  "ends": 1798761600,
  "required_checks": [{ "name": "required-gate", "app": 15368 }],
  "min_approvals": 1
}
```

`starts` and `ends` are Unix seconds, and the end is not included. `app` is the
GitHub App trusted to report the check (15368 is GitHub Actions). Every field is
required and an unknown one is refused, so a misspelled bound is an error and
not a missing bound.

## What holds a pull request

- the time is outside the plan's window;
- the branch does not exist, or only accepts its merge queue;
- anything the merge gate in [merge-v1.md](merge-v1.md) holds: its checks,
  independent approvals of the exact head, GitHub's own merge state, and whether
  the branch requires heads to be up to date.

Every hold is listed, not only the first. An answer that cannot be read is an
error and never a pass. GitHub works out a merge state when it is first asked,
so `unknown` can clear on a second run.

`ReadOnly` refuses the GitHub adapter's one write before it is sent. The crate
has no journal, grant or permit to promote with.

## First run, 2026-12-24

Six open pull requests against `main` of Rusty Mill, the GitHub adapter's first
use on the live API: none could land. The branch only accepts its merge queue,
it does not require heads to be up to date, and none had an approval of its
current head.

## Limits

- A ready result is a preflight. A landing needs validation evidence, a grant for
  that pull request, and the gate again at the merge.
- The merge queue is read from rulesets. One set by classic branch protection is
  not seen.
- Nothing here lands a pull request. That needs the target and limits first.

## Root edits for owner reconciliation

The root `Cargo.toml` gains the `crates/continuum-pilot` member and `Cargo.lock`
its entry. Both files belong to the sibling project.
