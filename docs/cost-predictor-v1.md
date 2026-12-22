# Validation cost predictor trial v1

Mill Board #1932. Can a cost predictor learned from features known before a
run get any of the gain #922's `cost-oracle` showed? Code:
`crates/continuum-experiment` (`predictor.rs`, `predictor_trial.rs`).

**Result: no.** The predictor never beat the baseline and tripped no
guardrail, so its verdict is *no effect* and the baseline stays. Nothing here
changes the live scheduler, and no live trial was run.

## Reproduce

```bash
cargo run --locked -q -p continuum-experiment -- predictor | diff - crates/continuum-experiment/fixtures/predictor-report.txt
cargo test --locked -p continuum-experiment
```

## Method

The baseline policy, simulator, guardrails, win rule and rollback are #922's,
unchanged ([policy-experiments-v1.md](policy-experiments-v1.md)). The
predictor replaces the oracle's exact cost in the same priority rule: 3 minus
the quartile of the predicted cost, among training costs.

**Features**, each fixed when the job enters the merge queue:

| Feature | Value | Cohort |
|---|---|---|
| footprint | paths the change touches | both |
| commits | commits on the head at entry | historical |
| pr-ci | seconds of the PR's latest passing first-attempt pull-request CI run that ended before entry | historical |

**Model.** One feature, split at its training quartiles; each bin predicts its
median training cost. 8-fold cross-validation on training rows picks the
feature, or none if no feature beats the plain median. A job without the
feature gets the median.

**Split.**

| Cohort | Training | Holdout |
|---|---|---|
| synthetic | #922 design seeds (96 jobs) | #922 holdout seeds (8 workloads, 384 jobs) |
| historical | first 104 PRs by merge-queue entry, all costs known before the holdout starts | last 104 PRs, replayed as their own workload |

#922 judged all 208 PRs. Training on some of them means they can't also be
judged, so every historical arm here runs on the second half only. Those
numbers don't compare with #922's historical rows. The synthetic baseline and
oracle runs are identical to #922's, which a test checks.

The features and model were chosen after looking at the training half only, and
were committed (91609f0) before the first holdout run. They were not changed
after it.

## Results (holdout)

Pooled p50 latency in seconds:

| Condition | baseline | cost-oracle | cost-predictor |
|---|---|---|---|
| disjoint x1 | 579 | 575, no effect (4/8) | 579, no effect (0/8) |
| disjoint x4 | 1115 | 981, candidate (6/8) | 1115, no effect (0/8) |
| overlapping x1 | 1263 | 1080, no effect (5/8) | 1263, no effect (0/8) |
| overlapping x4 | 4874 | 3842, candidate (6/8) | 4874, no effect (0/8) |
| historical x1 | 485 | 485, no effect (0/1) | 485, no effect (0/1) |
| historical x4 | 501 | 501, no effect (0/1) | 501, no effect (0/1) |

On historical x4 the predictor's longest wait is 3047 s against the baseline's
2822 s, inside the guardrail. The oracle's is 3185 s.

- **Synthetic: nothing to learn.** #919 draws footprint and cost
  independently, so footprint can't predict cost. Cross-validation rejected it
  (502 s error against 486 s for the median), every job got the same priority,
  and the runs equal the baseline's. This says nothing about a predictor on
  workloads where the features do carry cost.
- **Historical: a weak signal that didn't transfer.** In training, pr-ci cut
  the error from 546 s to 497 s. On the holdout the model's error is 244 s
  against 243 s for the training median, and 23 of 104 jobs got the priority
  their real cost would earn.
- **Historical: no median gain to win here.** Even exact costs leave this
  half's p50 unchanged at both loads.

A look at the holdout after the run (not part of the pinned report) suggests
why. Gate costs fell between the halves, from a median near 580 s to near
490 s, so training quartiles no longer fit. Three of the four pr-ci bins also
predict nearly the same cost (526 to 560 s) and share a priority, so the model
mostly just moves the slowest bin back. The rank correlation between pr-ci and
cost was 0.47 in training and 0.38 on the holdout.

## Limits

1. #922's limits and #919's confounders all apply, including no contention
   model.
2. The historical holdout is one workload, so its verdict rests on one
   comparison per load. It also starts with an empty queue.
3. Only features in the frozen datasets were tried. Which crates a change
   touches, and per-check costs, might carry more signal.
4. pr-ci includes whatever slowed the hosted runner, not only the work.

## Recommendation

Don't pursue a cost predictor on this evidence. Reconsider only with a cohort
where the oracle itself improves the median.
