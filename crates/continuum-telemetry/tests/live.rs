//! Live telemetry over a real journal driven by the real coordinator.

use continuum_coordinator::{
    Clock as CoordinatorClock, Coordinator, Event, Fence, JobId, JobSpec, Millis, Name, SCHEMA,
};
use continuum_journal::{
    ArtifactId, Command, CommandKey, EventKind, ExpectedVersion, Journal, NewEvent, StreamId,
};
use continuum_telemetry::findings::{self, Kind};
use continuum_telemetry::live;
use continuum_telemetry::model::{
    Basis, Clock, Config, Coverage, LiveMetric, Metric, Missing, Snapshot, Source, Subject, Value,
};
use continuum_telemetry::report;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

static NEXT: AtomicU32 = AtomicU32::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("continuum-telemetry-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn journal(&self) -> Journal {
        Journal::open(self.0.join("j")).expect("open journal").0
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Default)]
struct TestClock(Arc<AtomicU64>);

impl TestClock {
    fn set(&self, ms: u64) {
        self.0.store(ms, Ordering::SeqCst);
    }
}

impl CoordinatorClock for TestClock {
    fn now(&self) -> Millis {
        Millis(self.0.load(Ordering::SeqCst))
    }
}

fn name(s: &str) -> Name {
    Name::new(s).expect("name")
}

fn spec(subject: &str, max_attempts: u8) -> JobSpec {
    JobSpec {
        subject: name(subject),
        work: name("validate:workspace-tests"),
        max_attempts,
    }
}

const SECRET: &str = "token=hunter2-secret";
const RECORD: &str = "promotion-receipt-77";

struct Pilot {
    a: JobId,
    b: JobId,
    c: JobId,
    d: JobId,
    e: JobId,
    /// Events their owners refuse: a job event, then two promotion attempts.
    forged: Vec<u64>,
}

/// Five jobs: A integrates, C fails with a reason that must never be copied,
/// B expires once and is running again, D waits, E is cancelled while queued.
/// Plus forged coordinator and promotion events, and a merge event to count.
fn pilot(journal: &mut Journal) -> Pilot {
    let clock = TestClock::default();
    let mut co = Coordinator::load(journal, Box::new(clock.clone())).expect("load");
    let at = |ms| clock.set(ms);
    at(0);
    let (a, _) = co.submit(journal, spec("group/a@1", 1)).expect("submit a");
    at(10);
    let (b, _) = co.submit(journal, spec("group/b@1", 2)).expect("submit b");
    at(20);
    let (c, _) = co.submit(journal, spec("group/c@1", 1)).expect("submit c");
    at(30);
    let lc = co.claim(journal, c, name("w1"), 1_000).expect("claim c");
    at(40);
    let la = co.claim(journal, a, name("w1"), 1_000).expect("claim a");
    at(50);
    co.start(journal, &la).expect("start a");
    at(60);
    co.start(journal, &lc).expect("start c");
    at(90);
    co.fail(journal, &lc, name(SECRET)).expect("fail c");
    at(100);
    co.claim(journal, b, name("w2"), 50).expect("claim b");
    at(150);
    let (evidence, _) = journal.artifacts().put(b"artifact-bytes-zq9").expect("put");
    co.succeed(journal, &la, evidence).expect("succeed a");
    at(200);
    assert_eq!(co.expire(journal).expect("expire"), vec![b]);
    at(260);
    let lb = co.claim(journal, b, name("w2"), 1_000).expect("reclaim b");
    at(270);
    co.start(journal, &lb).expect("start b");
    at(300);
    let (d, _) = co.submit(journal, spec("group/d@1", 1)).expect("submit d");
    at(310);
    let (e, _) = co.submit(journal, spec("group/e@1", 1)).expect("submit e");
    at(320);
    co.cancel(journal, e, name("nano")).expect("cancel e");
    at(400);
    co.integrated(journal, a, name(RECORD))
        .expect("integrated a");

    // A success for a job never submitted: the coordinator refuses it on replay.
    let ghost = spec("group/ghost@1", 1).id();
    let forged = Event::Succeeded {
        fence: Fence {
            attempt: 1,
            worker: name("w9"),
        },
        at: Millis(500),
        evidence,
    };
    let mut refused = vec![append(
        journal,
        "forged",
        &format!("coordinator/job/{ghost}"),
        forged.kind(),
        forged.encode(),
        vec![evidence],
    )];
    for key in ["p1", "p2"] {
        let stream = "promotion/op-1";
        let seq = append(journal, key, stream, "promotion.attempt", vec![1], vec![]);
        refused.push(seq);
    }
    append(
        journal,
        "m1",
        "promotion/op-1",
        "merge.landed",
        vec![1],
        vec![],
    );
    Pilot {
        a,
        b,
        c,
        d,
        e,
        forged: refused,
    }
}

fn append(
    journal: &mut Journal,
    key: &str,
    stream: &str,
    kind: &str,
    payload: Vec<u8>,
    artifacts: Vec<ArtifactId>,
) -> u64 {
    journal
        .append(Command {
            key: CommandKey::new(format!("test:{key}")).expect("key"),
            stream: StreamId::new(stream).expect("stream"),
            expected: ExpectedVersion::Any,
            events: vec![NewEvent {
                kind: EventKind::new(kind).expect("kind"),
                schema: SCHEMA,
                artifacts,
                payload,
            }],
        })
        .expect("append")
        .first_seq
}

fn value(s: &Snapshot, m: LiveMetric, job: JobId, attempt: Option<u8>) -> Value {
    let hits: Vec<Value> = s
        .observations
        .iter()
        .filter(|o| o.metric == Metric::Live(m))
        .filter(|o| match (&o.subject, attempt) {
            (Subject::Job(id), None) => *id == job,
            (
                Subject::Attempt {
                    job: id,
                    attempt: n,
                    ..
                },
                Some(want),
            ) => *id == job && *n == want,
            _ => false,
        })
        .map(|o| o.value)
        .collect();
    assert_eq!(hits.len(), 1, "{m:?} {job} {attempt:?}: {hits:?}");
    hits[0]
}

#[test]
fn pilot_jobs_are_observed_with_times_outcomes_and_missingness() {
    let dir = Dir::new();
    let mut journal = dir.journal();
    let p = pilot(&mut journal);
    let s = live::observe(&journal, Config::default()).expect("observe");
    use LiveMetric as L;
    use Value::{Class, Measured, Missing as Miss, NotApplicable};
    // A: queued 40ms, started 10ms after its claim, ran 100ms, integrated 250ms later.
    assert_eq!(value(&s, L::QueueWait, p.a, Some(1)), Measured(40));
    assert_eq!(value(&s, L::StartDelay, p.a, Some(1)), Measured(10));
    assert_eq!(value(&s, L::Execution, p.a, Some(1)), Measured(100));
    assert_eq!(value(&s, L::AttemptEnd, p.a, Some(1)), Class("succeeded"));
    assert_eq!(value(&s, L::IntegrationLag, p.a, None), Measured(250));
    assert_eq!(value(&s, L::JobOutcome, p.a, None), Class("integrated"));
    // C was claimed while A and B, ready earlier, still waited.
    assert_eq!(value(&s, L::Bypassed, p.c, Some(1)), Measured(2));
    assert_eq!(value(&s, L::Bypassed, p.a, Some(1)), Measured(0));
    assert_eq!(value(&s, L::Execution, p.c, Some(1)), Measured(30));
    assert_eq!(value(&s, L::FailedAttempts, p.c, None), Measured(1));
    assert_eq!(value(&s, L::JobOutcome, p.c, None), Class("failed"));
    assert_eq!(value(&s, L::IntegrationLag, p.c, None), NotApplicable);
    // B: expired before starting, requeued at the expiry, running again.
    assert_eq!(value(&s, L::QueueWait, p.b, Some(1)), Measured(90));
    assert_eq!(value(&s, L::StartDelay, p.b, Some(1)), NotApplicable);
    assert_eq!(value(&s, L::Execution, p.b, Some(1)), NotApplicable);
    assert_eq!(value(&s, L::AttemptEnd, p.b, Some(1)), Class("expired"));
    assert_eq!(value(&s, L::QueueWait, p.b, Some(2)), Measured(60));
    assert_eq!(value(&s, L::Execution, p.b, Some(2)), Miss(Missing::Open));
    assert_eq!(value(&s, L::AttemptEnd, p.b, Some(2)), Class("open"));
    assert_eq!(value(&s, L::Attempts, p.b, None), Measured(2));
    assert_eq!(value(&s, L::ExpiredAttempts, p.b, None), Measured(1));
    assert_eq!(value(&s, L::JobOutcome, p.b, None), Class("executing"));
    // D waits: its wait is open, not zero and not dropped.
    assert_eq!(value(&s, L::QueueWait, p.d, Some(1)), Miss(Missing::Open));
    assert_eq!(value(&s, L::Attempts, p.d, None), Measured(0));
    assert_eq!(value(&s, L::JobOutcome, p.d, None), Class("queued"));
    // E was cancelled while queued: no attempt, no open wait.
    assert_eq!(value(&s, L::JobOutcome, p.e, None), Class("cancelled"));
    assert_eq!(value(&s, L::Attempts, p.e, None), Measured(0));
    // Merge events are counted per stream; forged promotion attempts are not.
    let counted: Vec<(Metric, Value)> = s
        .observations
        .iter()
        .filter(|o| matches!(o.subject, Subject::Stream(_)))
        .map(|o| (o.metric, o.value))
        .collect();
    assert_eq!(counted, vec![(Metric::Live(L::MergeLandings), Measured(1))]);
}

#[test]
fn provenance_names_events_schema_clock_and_revision() {
    let dir = Dir::new();
    let mut journal = dir.journal();
    let p = pilot(&mut journal);
    let s = live::observe(&journal, Config::default()).expect("observe");
    let head = journal.head();
    assert_eq!(
        s.basis,
        Basis::Journal {
            seq: head.seq,
            digest: head.digest.iter().map(|b| format!("{b:02x}")).collect(),
        }
    );
    let wait = s
        .observations
        .iter()
        .find(|o| {
            o.metric == Metric::Live(LiveMetric::QueueWait)
                && matches!(&o.subject, Subject::Attempt { job, worker, .. } if *job == p.a && worker.as_ref().map(Name::as_str) == Some("w1"))
        })
        .expect("a's wait");
    assert_eq!(wait.revision.as_deref(), Some("group/a@1"));
    assert_eq!(wait.clock, Some(Clock::Coordinator));
    let Source::Journal { stream, events } = &wait.source else {
        panic!("journal source");
    };
    assert_eq!(stream, &format!("coordinator/job/{}", p.a));
    let kinds: Vec<&str> = events.iter().map(|e| e.kind).collect();
    assert_eq!(kinds, ["coordinator.submitted", "coordinator.claimed"]);
    assert!(events.iter().all(|e| e.schema == SCHEMA));
    assert!(events[0].seq < events[1].seq);
    // Every cited event exists and is of the kind cited.
    let mut kinds_by_seq = std::collections::BTreeMap::new();
    journal
        .replay(continuum_journal::Cursor::START, |e| {
            kinds_by_seq.insert(e.seq, e.kind.as_str().to_owned());
            Ok::<(), ()>(())
        })
        .expect("replay");
    for o in &s.observations {
        if let Source::Journal { events, .. } = &o.source {
            for e in events {
                assert_eq!(kinds_by_seq.get(&e.seq).map(String::as_str), Some(e.kind));
            }
        }
    }
    assert!(
        s.coverage
            .iter()
            .any(|(area, c)| *area == "model and agent cost"
                && matches!(c, Coverage::ReportedOnly(_)))
    );
}

#[test]
fn refused_events_are_listed_and_never_observed() {
    let dir = Dir::new();
    let mut journal = dir.journal();
    let p = pilot(&mut journal);
    let s = live::observe(&journal, Config::default()).expect("observe");
    assert_eq!(s.rejected, p.forged);
    for o in &s.observations {
        if let Source::Journal { events, .. } = &o.source {
            assert!(events.iter().all(|e| !p.forged.contains(&e.seq)));
        }
    }
    let ghost = spec("group/ghost@1", 1).id();
    assert!(s.observations.iter().all(|o| match &o.subject {
        Subject::Job(id) | Subject::Attempt { job: id, .. } => *id != ghost,
        _ => true,
    }));
}

#[test]
fn reasons_records_and_artifacts_are_never_copied() {
    let dir = Dir::new();
    let mut journal = dir.journal();
    pilot(&mut journal);
    let s = live::observe(&journal, Config::default()).expect("observe");
    for text in [report::render(&s), report::observations_jsonl(&s)] {
        assert!(!text.contains("hunter2"), "failure reason leaked");
        assert!(!text.contains(RECORD), "integration record leaked");
        assert!(!text.contains("zq9"), "artifact bytes leaked");
    }
}

#[test]
fn snapshot_is_deterministic_and_survives_restart() {
    let dir = Dir::new();
    let mut journal = dir.journal();
    pilot(&mut journal);
    let first = live::observe(&journal, Config::default()).expect("observe");
    assert_eq!(
        first,
        live::observe(&journal, Config::default()).expect("again")
    );
    let head = journal.head();
    drop(journal);
    let reopened = dir.journal();
    assert_eq!(reopened.head(), head, "observing wrote nothing");
    assert_eq!(
        first,
        live::observe(&reopened, Config::default()).expect("reopened")
    );
}

#[test]
fn snapshot_is_bounded_and_counts_what_it_drops() {
    let dir = Dir::new();
    let mut journal = dir.journal();
    pilot(&mut journal);
    let full = live::observe(&journal, Config::default()).expect("observe");
    let config = Config {
        max_observations: 5,
        ..Config::default()
    };
    let cut = live::observe(&journal, config).expect("bounded");
    assert_eq!(cut.observations, full.observations[..5]);
    assert_eq!(cut.dropped, full.observations.len() - 5);
    assert!(report::render(&cut).contains(&format!("dropped {}", cut.dropped)));
}

#[test]
fn findings_cite_observations_and_separate_hypotheses() {
    let dir = Dir::new();
    let mut journal = dir.journal();
    pilot(&mut journal);
    let config = Config {
        min_n: 1,
        ..Config::default()
    };
    let s = live::observe(&journal, config).expect("observe");
    let found = findings::findings(&s);
    let bypass = found
        .iter()
        .find(|f| f.rule == "bypassed")
        .expect("bypass finding");
    assert_eq!(bypass.kind, Kind::Observed);
    assert_eq!(bypass.support_total, 1);
    let cited = &s.observations[bypass.support[0]];
    assert_eq!(cited.metric, Metric::Live(LiveMetric::Bypassed));
    assert_eq!(cited.value, Value::Measured(2));
    for f in &found {
        assert!(f.support.len() <= s.config.max_support);
        assert!(f.support.iter().all(|&i| i < s.observations.len()));
    }
}

#[test]
fn an_empty_journal_has_no_observations_and_no_findings() {
    let dir = Dir::new();
    let journal = dir.journal();
    let s = live::observe(&journal, Config::default()).expect("observe");
    assert!(s.observations.is_empty());
    assert!(findings::findings(&s).is_empty());
    assert!(report::render(&s).contains("findings:\n  none\n"));
}

#[test]
fn job_outcome_cites_the_event_that_set_its_phase() {
    let dir = Dir::new();
    let mut journal = dir.journal();
    let p = pilot(&mut journal);
    let s = live::observe(&journal, Config::default()).expect("observe");
    let cited = |job: JobId| -> Vec<&str> {
        let o = s
            .observations
            .iter()
            .find(|o| {
                o.metric == Metric::Live(LiveMetric::JobOutcome) && o.subject == Subject::Job(job)
            })
            .expect("outcome");
        match &o.source {
            Source::Journal { events, .. } => events.iter().map(|e| e.kind).collect(),
            Source::History { .. } | Source::Mainline { .. } => Vec::new(),
        }
    };
    assert_eq!(cited(p.a), ["coordinator.integrated"]);
    assert_eq!(cited(p.b), ["coordinator.started"]);
    assert_eq!(cited(p.c), ["coordinator.failed"]);
    assert_eq!(cited(p.d), ["coordinator.submitted"]);
    assert_eq!(cited(p.e), ["coordinator.cancelled"]);
}

#[test]
fn wait_over_work_cites_both_populations() {
    let dir = Dir::new();
    let mut journal = dir.journal();
    pilot(&mut journal);
    let config = Config {
        min_n: 1,
        wait_over_work: 1,
        ..Config::default()
    };
    let s = live::observe(&journal, config).expect("observe");
    let found: Vec<_> = findings::findings(&s)
        .into_iter()
        .filter(|f| f.rule == "wait_over_work")
        .collect();
    assert_eq!(found.len(), 2, "observed and hypothesis");
    for f in found {
        // Four measured waits and two measured executions.
        assert_eq!(f.support_total, 6);
        let metrics: std::collections::BTreeSet<Metric> = f
            .support
            .iter()
            .map(|&i| s.observations[i].metric)
            .collect();
        assert!(metrics.contains(&Metric::Live(LiveMetric::QueueWait)));
        assert!(metrics.contains(&Metric::Live(LiveMetric::Execution)));
    }
}
