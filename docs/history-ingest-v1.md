# Historical PR and CI ingestion v1

`crates/continuum-history` reads Rusty Mill's GitHub history (pull requests,
merge-queue events and Actions runs) into a pinned dataset, and reports
descriptive metrics with explicit gaps. It only reads from GitHub. The M0
20-PR baseline cohort ([rusty-mill-baseline.md](rusty-mill-baseline.md)) and
its raw bundle are untouched: each dataset here is a separate enrichment with
its own id.

## Capture

```bash
cargo run --locked -p continuum-history -- capture \
  Rusty-Mill/rusty_mill main 2026-12-07T00:00:00Z 2026-12-14T00:00:00Z 3 \
  rusty-mill-2026w50 crates/continuum-history/fixtures/rusty-mill-2026w50 /tmp/raw
```

Arguments: repository, base branch, window start, cutoff, run lookback in
days, dataset id, output directory, and optionally a directory for the raw
responses. `gh` must be signed in; the tool only runs `gh api -X GET`.

- **Cohort.** PRs merged into the base branch at or after the window start and
  before the cutoff. They are listed from `pulls?state=closed&sort=updated`,
  newest first, until a page reaches updates older than the window. If a page
  shifts during the capture, the duplicate with the newer `updated_at` wins.
  The search API counts the same cohort independently. The capture fails if the
  two counts differ.
- **Timelines.** The full issue timeline of each cohort PR.
- **Runs.** `pull_request` and `merge_group` runs created from `lookback` days
  before the window start up to the cutoff. Runs are fetched with one query per
  trigger and UTC day. A query that reports 1,000 or more results would be
  truncated by the API, so the capture fails instead. It also fails when paging
  ends before the reported total. Each linked run records how it was
  attributed (`attribution`):
  - `queue_anchor`: a merge-group run goes to the PR named by `pr-N` in its
    queue branch. That PR is only the group's anchor. A group can test other PRs
    too, and the API does not say which ones, so membership is not recorded.
  - `pull_requests`: a run whose `pull_requests` field names exactly one PR.
    That PR must be in the cohort. A run that explicitly names an out-of-cohort
    PR stays unlinked, even if its head SHA is also a cohort commit.
  - `head_sha`: only a run that names no PR (for example from a fork) falls
    back to its head SHA. The SHA must be a timeline commit of exactly one
    cohort PR.

  Runs that can't be attributed this way are not linked. The manifest counts
  them by reason: `outside_cohort` or `ambiguous`.
- **Failure is total.** Any failed request, unexpected shape or check aborts the
  capture. Nothing is written.
- **Offline re-projection.** `reproject <dataset_dir> <raw_dir> <out_dir>`
  replays a capture from its kept raw responses, using the same request and
  capture time. Before reading anything, it checks that every pinned digest is
  64 lower-case hex characters and that no path is pinned twice with different
  digests. It then serves only pinned paths, only from regular files that
  resolve directly inside the raw directory (symlinks out of it are refused),
  and only bytes that still match their digests. It fails if it would read a
  different set of pages. A change to projection or attribution can therefore be applied to a
  pinned dataset without recapturing it live.

## Dataset

| File | Content |
| --- | --- |
| `manifest.json` | Schema, dataset id, repository, base, window, cutoff, run window, capture time, search query and count, unlinked-run counts, every GET path with its raw response's SHA-256 and item count, and the SHA-256 of each record file |
| `prs.jsonl` | One merged PR per line: number, created/merged times, base, head SHA, merge commit, timeline commit SHAs, and the timeline events metrics read |
| `runs.jsonl` | One linked run per line: id, workflow id, trigger, PR, head SHA, latest attempt, created/started/updated times, conclusion |
| `report.txt` | The rendered report |

Records keep only identities, timestamps and outcomes. Bodies, commit
messages, logins, URLs and logs are dropped during projection. The raw
responses contain those, so they are not committed. Their digests in the
manifest pin exactly what was read. Loading a dataset refuses any record file
whose digest differs from the manifest. Writing a loaded dataset reproduces
every file byte for byte. `fixtures/.gitattributes` turns off line-ending
conversion for this reason.

## Metric definitions

All times are UTC seconds. A metric is a value, *n/a* when the activity it
measures did not happen, or *missing* with a reason. Missing is never zero.

| Metric | Definition |
| --- | --- |
| `pr_elapsed` | `merged_at − created_at`. This is the M0 elapsed-time metric. It is not integration latency. |
| `review_ready_to_merge` | Merge minus review-ready time. Review-ready is the last `ready_for_review`, or creation if the draft state never changed. |
| `integration_latency` | Merge minus the first `added_to_merge_queue`. Entering the queue is the historical ready-for-integration event. Merging is authoritative promotion. *n/a* if the PR never entered the queue. |
| `final_queue_wait` | Merge minus the last queue entry. |
| `out_of_queue` | Time between each ejection and the next queue entry (or the merge). This is the blocked time inside the integration latency. |
| `queue_entries`, `queue_ejections` | Queue entries, and removals strictly before the merge instant. A removal at the merge is the merge itself. |
| `head_rewrites` | `head_ref_force_pushed` events. These are directly observed, but their cause (rebase onto main, rework or both) is not recorded. |
| `commits_after_review` | Timeline commits whose committer date is after the first submitted review. Rebasing rewrites committer dates, so this counts rebased commits too. |
| `pr_ci_runs`, `pr_ci_reruns` | `pull_request` runs attributed to the PR, and the sum of their `run_attempt − 1`. |
| `queue_anchor_runs`, `failed_queue_anchor_runs` | Merge-group runs anchored on the PR, and those that concluded `failure`. These count anchors only. Zero means no group was anchored on this PR. It does not mean the PR was never tested in a group, because groups anchored on other PRs may have included it. |
| `ci_queue` (per run) | `run_started_at − created_at` at the run level. GitHub often sets both at creation, so this does not measure runner queueing. |
| `ci_execution` (per run) | `updated_at − run_started_at` for first-attempt runs. It is an upper bound because later updates move `updated_at`. Re-run runs are *missing (later_attempt)*. |

Reasons a value is missing:

- `missing_time`: a timestamp is absent.
- `clock_order`: the interval would be negative.
- `timeline_incomplete`: no `merged` event.
- `ready_undetermined`: the last draft change was `convert_to_draft`.
- `before_run_window`: the PR was created before the captured runs.
- `later_attempt`: see `ci_execution`.

The report gives n, n/a, missing counts, nearest-rank p50 and p90, and the
range for each metric.

## Not available from this source

These are listed in every report and never estimated:

- why a head was rewritten or a PR was ejected
- timings of earlier attempts of a re-run
- job-level runner queue, CPU, memory, cache and cost
- force-pushed commits
- correctness and post-merge regressions (a separate dataset records what mainline
  CI and reverts show: [mainline-outcomes-v1.md](mainline-outcomes-v1.md))
- PRs closed without merging

## Limits on comparison

The datasets are descriptive. They support no speedup, cost or causal claim.
Compare two datasets only when their policy, required checks, CI configuration
and cohort selection are equivalent, and report any difference next to the
numbers. The merged-only cohort has survivorship bias. A single week has
calendar bias.

## Pinned dataset `rusty-mill-2026w50`

This dataset covers 208 PRs merged into Rusty Mill `main` from 2026-12-07 to
2026-12-14 (UTC, cutoff exclusive), with 966 linked runs from 2026-12-04 on. It
was captured 2026-12-17 from 237 pinned pages. 335 runs belonged to PRs outside
the cohort and 5 were ambiguous; neither group is linked. The current records
were re-projected offline from the same pinned raw pages after the attribution
rules were tightened in review. Six runs that explicitly named out-of-cohort PRs
are no longer attributed through a shared commit SHA. The test
`pinned_fixture_reproduces_its_report` reloads the dataset, checks every digest
and compares the rendered report with `report.txt`.
