//! Per-record metrics with explicit missingness. Pure.
//!
//! Every metric is either a value, not applicable (the thing it measures did
//! not happen), or missing with the reason the source cannot support it.
//! Nothing missing is ever counted as zero.

use crate::model::{Event, Kind, Pr, Run, Trigger};
use crate::time::Ts;

/// A metric's value for one record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Measure {
    Value(i64),
    /// The measured activity did not occur (e.g. queue wait for a PR merged without the queue).
    NotApplicable,
    Missing(Gap),
}

/// Why a value is missing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Gap {
    /// A timestamp the definition needs is absent.
    MissingTime,
    /// An interval would be negative: the source clocks or ordering disagree.
    ClockOrder,
    /// The timeline has no `merged` event although the PR merged.
    TimelineIncomplete,
    /// The last draft-state change is `convert_to_draft`, so review-ready time is unknown.
    ReadyUndetermined,
    /// The PR was created before the captured run window, so its runs are partial.
    BeforeRunWindow,
    /// The run was re-run; only the latest attempt's timing is visible.
    LaterAttempt,
}

impl Gap {
    pub fn label(self) -> &'static str {
        match self {
            Gap::MissingTime => "missing_time",
            Gap::ClockOrder => "clock_order",
            Gap::TimelineIncomplete => "timeline_incomplete",
            Gap::ReadyUndetermined => "ready_undetermined",
            Gap::BeforeRunWindow => "before_run_window",
            Gap::LaterAttempt => "later_attempt",
        }
    }
}

/// The unit a metric is reported in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    Seconds,
    Count,
}

/// The defined metrics; `docs/history-ingest-v1.md` states each boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Metric {
    PrElapsed,
    ReviewReadyToMerge,
    IntegrationLatency,
    FinalQueueWait,
    OutOfQueue,
    QueueEntries,
    QueueEjections,
    HeadRewrites,
    CommitsAfterReview,
    PrCiRuns,
    QueueAnchorRuns,
    FailedQueueAnchorRuns,
    PrCiReruns,
    CiQueue,
    CiExecution,
}

impl Metric {
    pub fn name(self) -> &'static str {
        match self {
            Metric::PrElapsed => "pr_elapsed",
            Metric::ReviewReadyToMerge => "review_ready_to_merge",
            Metric::IntegrationLatency => "integration_latency",
            Metric::FinalQueueWait => "final_queue_wait",
            Metric::OutOfQueue => "out_of_queue",
            Metric::QueueEntries => "queue_entries",
            Metric::QueueEjections => "queue_ejections",
            Metric::HeadRewrites => "head_rewrites",
            Metric::CommitsAfterReview => "commits_after_review",
            Metric::PrCiRuns => "pr_ci_runs",
            Metric::QueueAnchorRuns => "queue_anchor_runs",
            Metric::FailedQueueAnchorRuns => "failed_queue_anchor_runs",
            Metric::PrCiReruns => "pr_ci_reruns",
            Metric::CiQueue => "ci_queue",
            Metric::CiExecution => "ci_execution",
        }
    }

    pub fn unit(self) -> Unit {
        match self {
            Metric::PrElapsed
            | Metric::ReviewReadyToMerge
            | Metric::IntegrationLatency
            | Metric::FinalQueueWait
            | Metric::OutOfQueue
            | Metric::CiQueue
            | Metric::CiExecution => Unit::Seconds,
            _ => Unit::Count,
        }
    }
}

/// Metrics of one merged PR. Merge-group counts are by queue anchor only: a
/// group anchored on another PR may also have tested this one, so zero means
/// "no group named this PR", not "never tested in the queue". `runs` are the runs linked to it; `run_window_start`
/// is the earliest run creation time the capture covered.
pub fn pr(pr: &Pr, runs: &[&Run], run_window_start: Ts) -> Vec<(Metric, Measure)> {
    let timeline = if pr.events.iter().any(|e| e.kind == Kind::Merged) {
        Ok(&pr.events[..])
    } else {
        Err(Gap::TimelineIncomplete)
    };
    let queue = timeline.and_then(|events| queue(events, pr.merged_at));
    let ci = match pr.created_at {
        Some(created) if created >= run_window_start => Ok(runs),
        Some(_) => Err(Gap::BeforeRunWindow),
        None => Err(Gap::MissingTime),
    };
    vec![
        (Metric::PrElapsed, interval(pr.created_at, pr.merged_at)),
        (
            Metric::ReviewReadyToMerge,
            from_result(timeline.and_then(|e| ready(pr, e))),
        ),
        (
            Metric::IntegrationLatency,
            queue.map_or_else(Measure::Missing, |q| q.latency),
        ),
        (
            Metric::FinalQueueWait,
            queue.map_or_else(Measure::Missing, |q| q.final_wait),
        ),
        (
            Metric::OutOfQueue,
            queue.map_or_else(Measure::Missing, |q| q.out_of_queue),
        ),
        (
            Metric::QueueEntries,
            queue.map_or_else(Measure::Missing, |q| q.entries),
        ),
        (
            Metric::QueueEjections,
            queue.map_or_else(Measure::Missing, |q| q.ejections),
        ),
        (
            Metric::HeadRewrites,
            count(timeline, |e| e.kind == Kind::ForcePushed),
        ),
        (
            Metric::CommitsAfterReview,
            from_result(timeline.and_then(commits_after_review)),
        ),
        (
            Metric::PrCiRuns,
            count_runs(ci, |r| r.trigger == Trigger::PullRequest),
        ),
        (
            Metric::QueueAnchorRuns,
            count_runs(ci, |r| r.trigger == Trigger::MergeGroup),
        ),
        (
            Metric::FailedQueueAnchorRuns,
            count_runs(ci, failed_anchor_run),
        ),
        (
            Metric::PrCiReruns,
            sum_runs(ci, |r| {
                if r.trigger == Trigger::PullRequest {
                    i64::from(r.attempt.saturating_sub(1))
                } else {
                    0
                }
            }),
        ),
    ]
}

/// Metrics of one workflow run.
pub fn run(run: &Run) -> Vec<(Metric, Measure)> {
    let execution = if run.attempt > 1 {
        Measure::Missing(Gap::LaterAttempt)
    } else {
        interval(run.started_at, run.updated_at)
    };
    vec![
        (Metric::CiQueue, interval(run.created_at, run.started_at)),
        (Metric::CiExecution, execution),
    ]
}

fn failed_anchor_run(r: &Run) -> bool {
    r.trigger == Trigger::MergeGroup && r.conclusion.as_deref() == Some("failure")
}

fn interval(from: Option<Ts>, to: Option<Ts>) -> Measure {
    from_result(span(from, to))
}

fn span(from: Option<Ts>, to: Option<Ts>) -> Result<i64, Gap> {
    let (Some(from), Some(to)) = (from, to) else {
        return Err(Gap::MissingTime);
    };
    if to < from {
        return Err(Gap::ClockOrder);
    }
    Ok(to - from)
}

fn from_result(r: Result<i64, Gap>) -> Measure {
    r.map_or_else(Measure::Missing, Measure::Value)
}

fn count(timeline: Result<&[Event], Gap>, pred: impl Fn(&Event) -> bool) -> Measure {
    from_result(timeline.map(|events| events.iter().filter(|e| pred(e)).count() as i64))
}

fn count_runs(ci: Result<&[&Run], Gap>, pred: impl Fn(&Run) -> bool) -> Measure {
    sum_runs(ci, |r| i64::from(pred(r)))
}

fn sum_runs(ci: Result<&[&Run], Gap>, f: impl Fn(&Run) -> i64) -> Measure {
    from_result(ci.map(|runs| runs.iter().map(|r| f(r)).sum()))
}

/// Review-ready time: the last `ready_for_review` if draft state ever changed, else creation.
fn ready(pr: &Pr, events: &[Event]) -> Result<i64, Gap> {
    let last_draft_change = events
        .iter()
        .rev()
        .find(|e| matches!(e.kind, Kind::ReadyForReview | Kind::ConvertToDraft));
    let ready_at = match last_draft_change {
        None => pr.created_at,
        Some(e) if e.kind == Kind::ReadyForReview => e.at,
        Some(_) => return Err(Gap::ReadyUndetermined),
    };
    span(ready_at, pr.merged_at)
}

fn commits_after_review(events: &[Event]) -> Result<i64, Gap> {
    let Some(first) = events.iter().find(|e| e.kind == Kind::Reviewed) else {
        return Ok(0);
    };
    let first = first.at.ok_or(Gap::MissingTime)?;
    let mut n = 0;
    for e in events.iter().filter(|e| e.kind == Kind::Committed) {
        if e.at.ok_or(Gap::MissingTime)? > first {
            n += 1;
        }
    }
    Ok(n)
}

#[derive(Clone, Copy)]
struct Queue {
    latency: Measure,
    final_wait: Measure,
    out_of_queue: Measure,
    entries: Measure,
    ejections: Measure,
}

/// Merge-queue measures from the timeline. A removal at or after the merge
/// instant is the merge itself; an earlier one is an ejection, and the time
/// until the next entry (or the merge) is out-of-queue time.
fn queue(events: &[Event], merged_at: Option<Ts>) -> Result<Queue, Gap> {
    let entries: Vec<Option<Ts>> = events
        .iter()
        .filter(|e| e.kind == Kind::Enqueued)
        .map(|e| e.at)
        .collect();
    let (Some(first), Some(last)) = (entries.first(), entries.last()) else {
        let na = Measure::NotApplicable;
        return Ok(Queue {
            latency: na,
            final_wait: na,
            out_of_queue: na,
            entries: Measure::Value(0),
            ejections: Measure::Value(0),
        });
    };
    let merged = merged_at.ok_or(Gap::MissingTime)?;
    let mut ejections = 0;
    let mut out_since: Option<Ts> = None;
    let mut out_total = 0;
    for e in events {
        match e.kind {
            Kind::Dequeued => {
                let at = e.at.ok_or(Gap::MissingTime)?;
                if at < merged {
                    ejections += 1;
                    out_since = Some(at);
                }
            }
            Kind::Enqueued => {
                if let Some(since) = out_since.take() {
                    out_total += span(Some(since), e.at)?;
                }
            }
            _ => {}
        }
    }
    if let Some(since) = out_since {
        out_total += span(Some(since), Some(merged))?;
    }
    Ok(Queue {
        latency: interval(*first, Some(merged)),
        final_wait: interval(*last, Some(merged)),
        out_of_queue: Measure::Value(out_total),
        entries: Measure::Value(entries.len() as i64),
        ejections: Measure::Value(ejections),
    })
}
