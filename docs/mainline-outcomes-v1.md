# Mainline outcomes after integration, version 1

Mill Board #1930. Telemetry (#921) and the M5 report know whether a change was
correct only up to the moment it was integrated. This adds the source for what
came after: mainline CI on the integrated revision, reverts, and how a red
mainline turned green again. `continuum_history::mainline` captures it from
GitHub into a pinned dataset and `continuum_telemetry::mainline` turns it into
observations. It only reads. It reverts nothing, and no policy reads it.

## Run

```bash
cargo run --locked -p continuum-history -- mainline \
  Rusty-Mill/Converge-Continuum main 2026-12-14T00:00:00Z 3 \
  converge-continuum-2026w51 <out_dir> [raw_dir]
cargo run --locked -p continuum-telemetry -- mainline <out_dir>
cargo run --locked -p continuum-telemetry -- observations mainline <out_dir>
```

Arguments of the capture: repository, branch, window start, follow-up days,
dataset id, output directory and optionally a directory for the raw responses.
The observation ends when the capture runs. `gh` must be signed in; the tool
only runs `gh api -X GET`.

## What is captured

- **Landings.** Every first-parent commit of the branch since the window start,
  whoever put it there: a person, a merge queue or Converge. The landing's SHA
  is the **integrated revision**. It equals `merge_commit_sha` of a merged PR in
  a [history dataset](history-ingest-v1.md), and the commit a `merge.landed`
  event records on the Converge side ([merge-v1.md](merge-v1.md)), so either
  side can be joined to its outcome. Each landing also lists the commits it
  brought in. The capture fails if the listing has a hole in the mainline.
- **Runs.** The branch's `push` runs, latest attempt. For a run that concluded
  `failure`, its jobs are read too, only to learn whether any step failed.
- **Reverts.** Commit messages are searched for the three forms Git and GitHub
  write, then dropped: `This reverts commit <sha>` (full or abbreviated),
  `Reverts #N` or `Reverts owner/repo#N`, and a `Revert "…"` title that names no
  target.

| File | Content |
|---|---|
| `manifest.json` | Schema, dataset id, repository, branch, tip, window start, capture time, follow-up days, count of runs on no landing, every GET path with its response's SHA-256, and the SHA-256 of each record file |
| `landings.jsonl` | One landing per line, oldest first: SHA, first parent, landing time, PR number from the title, contained commits, reverts |
| `main_runs.jsonl` | One run per line: id, workflow, landing SHA, attempt, times, conclusion, whether a step failed |

No message, name, login, URL or log is kept. Loading refuses a record file whose
digest differs from the manifest, landings that are not one first-parent chain
to the tip, and a run on no landing.

## Signals

One observation of each metric per landing. All carry the integrated revision
and cite the landing records by SHA and the run records by id. `recovery` and
`time_to_passing_landing` cite every landing from the failure to the one that passed, or to
the last one while it is still red.

| Metric | Value |
|---|---|
| `mainline.main_ci` | `passed`, `passed_on_rerun` (a later attempt of the same revision passed) or `failed` (a step failed in any run) |
| `mainline.ci_break` | `new_failure` when it failed and its predecessor passed, `already_red` when both failed; n/a when it passed. Cites both landings |
| `mainline.recovery` | For a new failure, how the first later landing that passed came about: `revert` when a landing up to it reverted this one, otherwise `fix_forward` |
| `mainline.time_to_passing_landing` | For a new failure, that landing's committer date minus this one's. A gap between landings, not the time CI took to turn green |
| `mainline.reverts` | Reverts of this landing, or of a commit it brought in, by later landings. A commit that names one landing twice, by SHA and by PR, counts once |
| `mainline.unlinked_reverts` | Reverts this landing carries whose target is not in the dataset, or is ambiguous |

A revert of a commit in the same landing is not a regression: that commit never
reached the mainline on its own.

`time_to_passing_landing` never uses run times. In the pinned dataset, PR 45's
failure and PR 46's pass landed 478 s apart, while their runs were last updated
935 s apart. A run's `updated_at` is not its completion time either, so how long
CI took to turn green is listed in the coverage as not recorded. Observing it
needs completion receipts for each run. The clock is `git_committer`: GitHub's
for a merge made there, the committer's own for a pushed commit.

### Missing is not "no regression"

| Reason | When |
|---|---|
| `no_run` | No `push` run did any work on the revision, for example because several commits were pushed at once |
| `run_unfinished` | A run had not finished at the capture |
| `no_step_failed` | A run concluded `failure` but no step failed: its jobs never started, or the runner was lost |
| `inconclusive` | A run was cancelled, timed out or ended in another way that proves nothing |
| `predecessor_unobserved` | It failed, but whether the mainline was already red is unknown |
| `still_red` | No later landing had passed at the capture |
| `follow_up_open` | No revert was seen, but the landing was watched for less than the follow-up days |

### Causes are hypotheses

The metrics say what happened, never why. Telemetry reports `main_broken` and
`reverted` as **observed** findings that name the integrated revisions, and
always pairs each with a **hypothesis** (`main_broken_cause`, `reverted_cause`)
over the same evidence. A red mainline can come from a defect, a flaky test or
the environment. A revert can undo a sound change. `fix_forward` likewise says
only that a later landing passed without a revert.

## Pinned dataset `converge-continuum-2026w51`

This repository's own `main` from 2026-12-14 to the capture on 2026-12-22: 59
landings and 59 runs. The rendered snapshot is
`crates/continuum-telemetry/fixtures/converge-continuum-2026w51/report.txt`, and
a test regenerates it.

- 50 landings passed, 7 failed and 2 are missing. In one of those two the jobs
  never started; the other was still running.
- 5 landings turned `main` red and 2 more landed while it was red. All 5
  recovered without a revert, after 8 minutes to 23 h 44 min between the two landings.
- Two reverts exist, both inside the PR that also carried the reverted commit,
  so no landing was reverted. That is missing, not zero, for the 12 landings
  watched for under 3 days.

## Limits

- One window of one repository with one `push` workflow. It is evidence about
  `main` after a push, not about a protected merge group. It is descriptive and
  supports no comparison with a merge queue: Rusty Mill's `main` has not been captured.
- A defect that CI does not check, or that was fixed without turning `main` red
  and without a revert, is not seen. Zero reverts and a green run do not prove a
  revision correct.
- Only `push` runs count. Scheduled and manually started runs are ignored. A
  repository that does not run CI on push reads as `no_run`.
- `passed_on_rerun` says an earlier attempt did not pass, not how it ended.
- A side-branch commit with a committer date before the window start is not
  listed, so a revert in it, or of it, is unseen or unlinked. Start the window
  early enough.
- A `Revert` found only in a PR's title or description, not in a commit message,
  is unseen.
- An unlinked revert may target any earlier landing, so read `reverts` together
  with `unlinked_reverts`.
