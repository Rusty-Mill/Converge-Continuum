//! Promotion outcomes of real operations, observed from the journal.

#[path = "../../continuum-promotion/tests/common/mod.rs"]
mod common;

use common::*;
use continuum_telemetry::model::{
    Clock as ObservedClock, Config, Coverage, LiveMetric, Metric, Missing, Observation, Role,
    Snapshot, Source, Subject, Unit, Value,
};
use continuum_telemetry::{live, report};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

const INTENT: &str = "promotion.intent";
const ATTEMPT: &str = "promotion.attempt";
const OUTCOME: &str = "promotion.outcome";
const TIME: &str = "promotion.time";

fn observe(f: &Fixture) -> Snapshot {
    live::observe(&f.journal, Config::default()).expect("observe")
}

fn find<'a>(s: &'a Snapshot, id: &OperationId, metric: LiveMetric) -> &'a Observation {
    let subject = Subject::Stream(format!("promotion/{}", id.hex()));
    let mut hits = s
        .observations
        .iter()
        .filter(|o| o.metric == Metric::Live(metric) && o.subject == subject);
    let hit = hits.next().expect("observation");
    assert!(hits.next().is_none(), "one per operation");
    hit
}

/// The kinds of the events an observation cites, in order.
fn cited(o: &Observation) -> Vec<&'static str> {
    let Source::Journal { events, .. } = &o.source else {
        panic!("journal source");
    };
    events.iter().map(|e| e.kind).collect()
}

/// Outcome class, attempts and duration of one operation.
fn summary(s: &Snapshot, id: &OperationId) -> (Value, Value, Value) {
    let value = |m| find(s, id, m).value;
    (
        value(LiveMetric::PromotionOutcome),
        value(LiveMetric::PromotionAttempts),
        value(LiveMetric::IntentToOutcome),
    )
}

#[test]
fn every_outcome_is_told_apart_with_its_attempts() {
    use Value::{Class, Measured};
    let mut f = Fixture::new();
    // The fixture's clock stands still; the next test moves it.
    let elapsed = Measured(0);
    let open = Value::Missing(Missing::Open);
    let base = f.base.clone();
    let mut run = |name: &str, steps: &[Step]| {
        let candidate = f.candidate(name);
        let (id, permit) = f.prepare(&candidate).expect("prepare");
        let mut remote = Scripted::at(&base).then(steps);
        f.promote(&permit, &mut remote, &id).expect("promote");
        id
    };
    let confirmed = run("confirmed", &[Step::Honest]);
    let unknown = run("unknown", &[Step::Lose]);
    let failed = run("failed", &[Step::Unsupported]);
    // Lost once, read back at the base, then sent again.
    let retried = f.candidate("retried");
    let (retried, permit) = f.prepare(&retried).expect("prepare");
    let mut remote = Scripted::at(&base).then(&[Step::Lose, Step::Honest]);
    f.promote(&permit, &mut remote, &retried).expect("lost");
    f.promotions
        .reconcile(&mut f.journal, &mut remote, &retried)
        .expect("reconcile");
    let eligible = observe(&f);
    f.promote(&permit, &mut remote, &retried).expect("retry");
    // The branch moved before anything was sent.
    let diverged = f.candidate("diverged");
    let (diverged, permit) = f.prepare(&diverged).expect("prepare");
    let mut moved = Scripted::at(&f.candidate("foreign"));
    f.promote(&permit, &mut moved, &diverged).expect("diverged");
    let canceled = f.candidate("canceled");
    let (canceled, _) = f.prepare(&canceled).expect("prepare");
    f.promotions
        .cancel(&mut f.journal, &auth("bot", true), &canceled)
        .expect("cancel");
    let prepared = f.candidate("prepared");
    let (prepared, _) = f.prepare(&prepared).expect("prepare");

    let s = observe(&f);
    let expect = [
        (confirmed, "confirmed", 1, elapsed),
        (unknown, "outcome_unknown", 1, open),
        (failed, "failed", 1, elapsed),
        (retried, "confirmed", 2, elapsed),
        (diverged, "diverged", 0, elapsed),
        (canceled, "cancelled", 0, elapsed),
        (prepared, "prepared", 0, open),
    ];
    for (id, class, attempts, time) in expect {
        assert_eq!(
            summary(&s, &id),
            (Class(class), Measured(attempts), time),
            "{class}"
        );
    }
    assert_eq!(
        summary(&eligible, &retried),
        (Class("retry_eligible"), Measured(1), open)
    );
    assert_eq!(s.observations.len(), 3 * expect.len());
    assert!(s.rejected.is_empty());
}

#[derive(Clone, Default)]
struct Ticking(Arc<AtomicU64>);

impl Clock for Ticking {
    fn now(&self) -> Millis {
        Millis(self.0.load(Ordering::SeqCst))
    }
}

/// Prepare at `from`, then promote at `to`; the clock is promotion's own.
fn timed(f: &mut Fixture, name: &str, from: u64, to: u64) -> OperationId {
    let clock = Ticking::default();
    f.promotions = Promotions::load(&f.journal, retries(3), Box::new(clock.clone())).expect("load");
    clock.0.store(from, Ordering::SeqCst);
    let candidate = f.candidate(name);
    let (id, permit) = f.prepare(&candidate).expect("prepare");
    clock.0.store(to, Ordering::SeqCst);
    let mut remote = Scripted::at(&f.base);
    f.promote(&permit, &mut remote, &id).expect("promote");
    id
}

#[test]
fn intent_to_outcome_is_timed_by_the_promotion_clock() {
    let mut f = Fixture::new();
    let id = timed(&mut f, "forward", 5_000, 5_250);
    // A clock that went back still records the outcome; its time is not a guess.
    let back = timed(&mut f, "back", 9_000, 8_000);
    let s = observe(&f);
    let time = find(&s, &id, LiveMetric::IntentToOutcome);
    assert_eq!(time.value, Value::Measured(250));
    assert_eq!(time.clock, Some(ObservedClock::Promotion));
    assert_eq!(cited(time), [INTENT, TIME, OUTCOME, TIME]);
    let (class, _, elapsed) = summary(&s, &back);
    assert_eq!(class, Value::Class("confirmed"));
    assert_eq!(elapsed, Value::Missing(Missing::ClockOrder));
}

#[test]
fn operations_from_builds_without_times_keep_their_outcome() {
    let mut f = Fixture::new();
    let id = timed(&mut f, "c1", 5_000, 5_250);
    // The same history as an earlier build stored it: no time events.
    let mut old = Vec::new();
    f.journal
        .replay(continuum_journal::Cursor::START, |e| {
            if e.kind.as_str().starts_with("promotion.") && e.kind.as_str() != TIME {
                old.push((e.stream.clone(), e.kind.clone(), e.payload.clone()));
            }
            Ok::<(), ()>(())
        })
        .expect("replay");
    let (mut journal, _) = Journal::open(f.repo.root.join("untimed")).expect("journal");
    for (n, (stream, kind, payload)) in old.into_iter().enumerate() {
        let command = Command {
            key: CommandKey::new(format!("old/{n}")).expect("key"),
            stream,
            expected: ExpectedVersion::Any,
            events: vec![NewEvent {
                kind,
                schema: 1,
                artifacts: Vec::new(),
                payload,
            }],
        };
        journal.append(command).expect("append");
    }
    let s = live::observe(&journal, Config::default()).expect("observe");
    assert!(s.rejected.is_empty());
    assert_eq!(
        summary(&s, &id),
        (
            Value::Class("confirmed"),
            Value::Measured(1),
            Value::Missing(Missing::Untimed)
        )
    );
}

#[test]
fn a_crash_in_flight_reads_as_attempted() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let (id, permit) = f.prepare(&candidate).expect("prepare");
    let mut remote = Scripted::at(&f.base).then(&[Step::CrashBeforeSend]);
    let crash = catch_unwind(AssertUnwindSafe(|| f.promote(&permit, &mut remote, &id)));
    assert!(crash.is_err());
    let s = observe(&f);
    assert_eq!(
        summary(&s, &id),
        (
            Value::Class("attempted"),
            Value::Measured(1),
            Value::Missing(Missing::Open)
        )
    );
}

#[test]
fn observations_cite_their_events_and_the_candidate() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let (id, permit) = f.prepare(&candidate).expect("prepare");
    let mut remote = Scripted::at(&f.base);
    f.promote(&permit, &mut remote, &id).expect("promote");
    let s = observe(&f);

    let outcome = find(&s, &id, LiveMetric::PromotionOutcome);
    let attempts = find(&s, &id, LiveMetric::PromotionAttempts);
    let elapsed = find(&s, &id, LiveMetric::IntentToOutcome);
    assert_eq!(cited(outcome), [OUTCOME]);
    assert_eq!(cited(attempts), [INTENT, ATTEMPT]);
    assert_eq!(cited(elapsed), [INTENT, TIME, OUTCOME, TIME]);
    assert_eq!(outcome.metric.unit(), Unit::Class);
    assert_eq!(outcome.metric.role(), Role::Outcome);
    assert_eq!(elapsed.metric.unit(), Unit::Millis);
    assert_eq!(elapsed.metric.role(), Role::Integration);

    // Every cited event is on the operation's stream, of the kind and schema cited.
    let mut recorded = std::collections::BTreeMap::new();
    f.journal
        .replay(continuum_journal::Cursor::START, |e| {
            let at = (e.stream.as_str().to_owned(), e.kind.as_str().to_owned());
            recorded.insert(e.seq, (at, e.schema));
            Ok::<(), ()>(())
        })
        .expect("replay");
    for o in &s.observations {
        assert_eq!(o.revision, Some(continuum_git::hex(&candidate)));
        let Source::Journal { stream, events } = &o.source else {
            panic!("journal source");
        };
        for e in events {
            let want = ((stream.clone(), e.kind.to_owned()), e.schema);
            assert_eq!(recorded.get(&e.seq), Some(&want));
        }
    }
    let covered = |area: &str| s.coverage.iter().find(|(a, _)| *a == area).map(|(_, c)| *c);
    assert_eq!(covered("promotion operations"), Some(Coverage::Observed));
    assert_eq!(covered("promotions"), None);
}

#[test]
fn refused_promotion_events_are_listed_and_change_nothing() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let (id, _) = f.prepare(&candidate).expect("prepare");
    let before = observe(&f);
    // An outcome tag that does not exist, a confirmation of an operation that
    // has no intent, and a time in another commit than any transition.
    let ghost = OperationId([7; 32]);
    let forged: Vec<u64> = [
        (&id, OUTCOME, vec![9]),
        (&ghost, OUTCOME, vec![0]),
        (&id, TIME, vec![0; 8]),
    ]
    .into_iter()
    .enumerate()
    .map(|(n, (id, kind, payload))| {
        let command = Command {
            key: CommandKey::new(format!("forged/{n}")).expect("key"),
            stream: StreamId::new(format!("promotion/{}", id.hex())).expect("stream"),
            expected: ExpectedVersion::Any,
            events: vec![NewEvent {
                kind: EventKind::new(kind).expect("kind"),
                schema: 1,
                artifacts: Vec::new(),
                payload,
            }],
        };
        f.journal.append(command).expect("append").first_seq
    })
    .collect();
    let after = observe(&f);
    assert_eq!(after.rejected, forged);
    assert_eq!(after.observations, before.observations);
    let owner = Promotions::load(&f.journal, retries(3), Box::new(FixedClock)).expect("load");
    assert_eq!(
        owner.rejected(),
        &forged[..2],
        "the owner refuses the same transitions and reads no times"
    );
}

#[test]
fn reasons_and_cancellers_are_never_copied() {
    let mut f = Fixture::new();
    let failed = f.candidate("failed");
    let (failed, permit) = f.prepare(&failed).expect("prepare");
    let mut remote = Scripted::at(&f.base).then(&[Step::Unsupported]);
    f.promote(&permit, &mut remote, &failed).expect("failed");
    let canceled = f.candidate("canceled");
    let (canceled, _) = f.prepare(&canceled).expect("prepare");
    f.promotions
        .cancel(&mut f.journal, &auth("bot", true), &canceled)
        .expect("cancel");
    let s = observe(&f);
    for text in [report::render(&s), report::observations_jsonl(&s)] {
        assert!(!text.contains("compare-and-swap"), "failure reason leaked");
        assert!(!text.contains("bot"), "canceller leaked");
    }
    assert!(report::render(&s).contains("cancelled=1,failed=1"));
}
