//! Coordinator over a real journal: lifecycle, restart, leases and fencing,
//! stale and duplicate reports, cancellation, bounded retry and replay checks.

use continuum_coordinator::{
    AttemptEnd, Clock, Coordinator, CoordinatorError, Event, Fence, Job, JobId, JobSpec, Lease,
    Millis, Name, Outcome, Phase, Refusal, SCHEMA,
};
use continuum_journal::{
    ArtifactId, Command, CommandKey, EventKind, ExpectedVersion, Journal, JournalError, NewEvent,
    StreamId,
};
use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
};

static NEXT: AtomicU32 = AtomicU32::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("continuum-coordinator-{}-{n}", std::process::id()));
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

impl Clock for TestClock {
    fn now(&self) -> Millis {
        Millis(self.0.load(Ordering::SeqCst))
    }
}

struct Fixture {
    _dir: Dir,
    journal: Journal,
    clock: TestClock,
    co: Coordinator,
}

impl Fixture {
    fn new() -> Self {
        let dir = Dir::new();
        let journal = dir.journal();
        let clock = TestClock::default();
        clock.set(1_000);
        let co = Coordinator::load(&journal, Box::new(clock.clone())).expect("load");
        Self {
            _dir: dir,
            journal,
            clock,
            co,
        }
    }

    /// Drop the journal and coordinator and rebuild both from disk.
    fn restart(self) -> Self {
        let Self {
            _dir,
            journal,
            clock,
            co,
        } = self;
        let root = journal.root().to_path_buf();
        drop((journal, co));
        let journal = Journal::open(root).expect("reopen").0;
        let co = Coordinator::load(&journal, Box::new(clock.clone())).expect("reload");
        Self {
            _dir,
            journal,
            clock,
            co,
        }
    }

    fn submit(&mut self, subject: &str, attempts: u8) -> JobId {
        self.co
            .submit(&mut self.journal, spec(subject, attempts))
            .expect("submit")
            .0
    }

    fn claim(&mut self, id: JobId, worker: &str) -> Lease {
        self.co
            .claim(&mut self.journal, id, name(worker), 100)
            .expect("claim")
    }

    fn evidence(&self, bytes: &[u8]) -> ArtifactId {
        self.journal.artifacts().put(bytes).expect("put").0
    }

    fn job(&self, id: JobId) -> &Job {
        self.co.job(&id).expect("job")
    }
}

fn refused(r: Result<impl std::fmt::Debug, CoordinatorError>) -> Refusal {
    match r {
        Err(CoordinatorError::Refused(r)) => r,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn name(s: &str) -> Name {
    Name::new(s).expect("name")
}

fn spec(subject: &str, max_attempts: u8) -> JobSpec {
    JobSpec {
        subject: name(subject),
        work: name("validate"),
        max_attempts,
    }
}

fn stream(id: JobId) -> StreamId {
    StreamId::new(format!("coordinator/job/{id}")).expect("stream")
}

/// Write `event` straight into a job's stream, skipping the coordinator's rules.
fn forge(journal: &mut Journal, id: JobId, key: &str, event: &Event) -> u64 {
    let receipt = journal
        .append(Command {
            key: CommandKey::new(key).expect("key"),
            stream: stream(id),
            expected: ExpectedVersion::Any,
            events: vec![NewEvent {
                kind: EventKind::new(event.kind()).expect("kind"),
                schema: SCHEMA,
                artifacts: event.artifacts(),
                payload: event.encode(),
            }],
        })
        .expect("forge");
    receipt.first_seq
}

#[test]
fn full_lifecycle_survives_restart_and_rebuilds_identically() {
    let mut f = Fixture::new();
    let id = f.submit("group/a@1", 3);
    assert_eq!(f.job(id).phase, Phase::Queued);
    let lease = f.claim(id, "w1");
    assert_eq!((lease.attempt, lease.expires_at), (1, Millis(1_100)));

    f = f.restart();
    assert!(matches!(f.job(id).phase, Phase::Claimed(_)));
    f.clock.set(1_050);
    f.co.start(&mut f.journal, &lease).expect("start");
    let evidence = f.evidence(b"tests passed at abc123");
    f.co.succeed(&mut f.journal, &lease, evidence)
        .expect("succeed");
    assert_eq!(f.job(id).phase, Phase::Verified { evidence });
    f.co.integrated(&mut f.journal, id, name("promotion/p1"))
        .expect("integrated");

    let live = f.job(id).clone();
    f = f.restart();
    assert_eq!(f.job(id), &live);
    assert_eq!(
        live.phase,
        Phase::Integrated {
            evidence,
            record: name("promotion/p1")
        }
    );
    assert!(f.co.rejected().is_empty());
    assert_eq!(f.journal.stream_version(&stream(id)), 5);
}

#[test]
fn verified_is_not_integrated_and_integration_needs_verification() {
    let mut f = Fixture::new();
    let id = f.submit("group/a@1", 1);
    assert_eq!(
        refused(f.co.integrated(&mut f.journal, id, name("p"))),
        Refusal::NotVerified
    );
    let lease = f.claim(id, "w1");
    f.co.start(&mut f.journal, &lease).expect("start");
    let missing = ArtifactId::of(b"never stored");
    match f.co.succeed(&mut f.journal, &lease, missing) {
        Err(CoordinatorError::Journal(JournalError::MissingArtifact { id })) => {
            assert_eq!(id, missing)
        }
        other => panic!("expected MissingArtifact, got {other:?}"),
    }
    let evidence = f.evidence(b"ok");
    f.co.succeed(&mut f.journal, &lease, evidence)
        .expect("succeed");
    assert!(matches!(f.job(id).phase, Phase::Verified { .. }));
}

#[test]
fn duplicate_submissions_and_reports_write_nothing() {
    let mut f = Fixture::new();
    let (id, first) =
        f.co.submit(&mut f.journal, spec("group/a@1", 2))
            .expect("submit");
    f.clock.set(1_001);
    let (again, second) =
        f.co.submit(&mut f.journal, spec("group/a@1", 2))
            .expect("resubmit");
    assert_eq!(
        (id, first, second),
        (again, Outcome::Committed, Outcome::Duplicate)
    );

    let lease = f.claim(id, "w1");
    assert_eq!(
        f.co.start(&mut f.journal, &lease).expect("start"),
        Outcome::Committed
    );
    assert_eq!(
        f.co.start(&mut f.journal, &lease).expect("start again"),
        Outcome::Duplicate
    );
    let evidence = f.evidence(b"ok");
    f.clock.set(1_010);
    assert_eq!(
        f.co.succeed(&mut f.journal, &lease, evidence)
            .expect("succeed"),
        Outcome::Committed
    );
    let head = f.journal.head();
    f.clock.set(1_020);
    assert_eq!(
        f.co.succeed(&mut f.journal, &lease, evidence)
            .expect("retry"),
        Outcome::Duplicate
    );

    // A duplicate is recognised after restart too, and a conflicting report is refused.
    f = f.restart();
    assert_eq!(
        f.co.succeed(&mut f.journal, &lease, evidence)
            .expect("retry"),
        Outcome::Duplicate
    );
    let other = f.evidence(b"different");
    assert_eq!(
        refused(f.co.succeed(&mut f.journal, &lease, other)),
        Refusal::StaleFence { live: None }
    );
    assert_eq!(f.journal.head(), head);
}

#[test]
fn expired_lease_fences_out_the_stale_worker() {
    let mut f = Fixture::new();
    let id = f.submit("group/a@1", 3);
    let old = f.claim(id, "w1");
    f.co.start(&mut f.journal, &old).expect("start");

    // Not yet due: expire does nothing.
    f.clock.set(1_099);
    assert!(f.co.expire(&mut f.journal).expect("expire").is_empty());

    // Due but not yet expired: a late report is refused on time alone.
    f.clock.set(1_100);
    let evidence = f.evidence(b"late");
    assert_eq!(
        refused(f.co.succeed(&mut f.journal, &old, evidence)),
        Refusal::LeaseExpired {
            expires_at: Millis(1_100)
        }
    );
    assert_eq!(f.co.expire(&mut f.journal).expect("expire"), vec![id]);
    assert_eq!(f.job(id).phase, Phase::Queued);
    assert_eq!(f.job(id).ended, vec![AttemptEnd::Expired]);

    let new = f.claim(id, "w2");
    assert_eq!(new.attempt, 2);
    f.clock.set(1_150);
    assert_eq!(
        refused(f.co.succeed(&mut f.journal, &old, evidence)),
        Refusal::StaleFence { live: Some(2) }
    );
    assert_eq!(
        refused(f.co.fail(&mut f.journal, &old, name("x"))),
        Refusal::StaleFence { live: Some(2) }
    );
    assert_eq!(
        refused(f.co.renew(&mut f.journal, &old, 50)),
        Refusal::StaleFence { live: Some(2) }
    );

    // A lease naming the live attempt but another worker is refused too.
    let forged = Lease {
        worker: name("w1"),
        ..new.clone()
    };
    assert_eq!(
        refused(f.co.start(&mut f.journal, &forged)),
        Refusal::WrongWorker
    );
    f.co.start(&mut f.journal, &new).expect("start");
    f.co.succeed(&mut f.journal, &new, evidence)
        .expect("succeed");
}

#[test]
fn renewal_extends_a_live_lease_only() {
    let mut f = Fixture::new();
    let id = f.submit("group/a@1", 1);
    let lease = f.claim(id, "w1");
    f.clock.set(1_090);
    let renewed = f.co.renew(&mut f.journal, &lease, 100).expect("renew");
    assert_eq!(renewed.expires_at, Millis(1_190));
    f.clock.set(1_150);
    assert!(f.co.expire(&mut f.journal).expect("expire").is_empty());
    assert_eq!(
        refused(f.co.renew(&mut f.journal, &renewed, 0)),
        Refusal::InvalidTtl
    );
    assert_eq!(
        refused(f.co.renew(&mut f.journal, &renewed, u64::MAX)),
        Refusal::InvalidTtl
    );
    f.clock.set(1_190);
    assert_eq!(
        refused(f.co.renew(&mut f.journal, &renewed, 100)),
        Refusal::LeaseExpired {
            expires_at: Millis(1_190)
        }
    );
}

#[test]
fn retry_is_bounded_by_max_attempts() {
    let mut f = Fixture::new();
    let id = f.submit("group/a@1", 2);
    let first = f.claim(id, "w1");
    assert_eq!(
        refused(f.co.fail(&mut f.journal, &first, name("exit-1"))),
        Refusal::WrongPhase
    );
    f.co.start(&mut f.journal, &first).expect("start");
    f.co.fail(&mut f.journal, &first, name("exit-1"))
        .expect("fail");
    assert_eq!(f.job(id).phase, Phase::Queued);

    let second = f.claim(id, "w2");
    f.clock.set(1_200);
    assert_eq!(f.co.expire(&mut f.journal).expect("expire"), vec![id]);
    let job = f.job(id);
    assert_eq!(job.phase, Phase::Failed);
    assert_eq!(job.attempts, 2);
    assert_eq!(
        job.ended,
        vec![
            AttemptEnd::Failed {
                reason: name("exit-1")
            },
            AttemptEnd::Expired
        ]
    );
    assert_eq!(
        refused(f.co.claim(&mut f.journal, id, name("w3"), 100)),
        Refusal::Terminal
    );
    assert_eq!(
        refused(f.co.start(&mut f.journal, &second)),
        Refusal::Terminal
    );
}

#[test]
fn cancellation_stops_queued_and_running_jobs() {
    let mut f = Fixture::new();
    let queued = f.submit("group/a@1", 2);
    let running = f.submit("group/b@1", 2);
    let lease = f.claim(running, "w1");
    f.co.start(&mut f.journal, &lease).expect("start");

    f.co.cancel(&mut f.journal, queued, name("nano"))
        .expect("cancel queued");
    f.co.cancel(&mut f.journal, running, name("nano"))
        .expect("cancel running");
    assert_eq!(
        f.co.cancel(&mut f.journal, running, name("nano"))
            .expect("again"),
        Outcome::Duplicate
    );
    assert_eq!(f.job(running).phase, Phase::Cancelled);

    let evidence = f.evidence(b"ok");
    assert_eq!(
        refused(f.co.succeed(&mut f.journal, &lease, evidence)),
        Refusal::Terminal
    );
    assert_eq!(
        refused(f.co.claim(&mut f.journal, queued, name("w2"), 100)),
        Refusal::Terminal
    );
    f.clock.set(5_000);
    assert!(f.co.expire(&mut f.journal).expect("expire").is_empty());
}

#[test]
fn claims_follow_submission_order_without_priorities() {
    let mut f = Fixture::new();
    let a = f.submit("group/a@1", 1);
    let b = f.submit("group/b@1", 1);
    let c = f.submit("group/c@1", 1);
    let order: Vec<JobId> = f.co.queued().iter().map(|j| j.id).collect();
    assert_eq!(order, vec![a, b, c]);

    // The caller chooses which job to claim; the coordinator does not reorder.
    f.claim(c, "w1");
    assert_eq!(
        refused(f.co.claim(&mut f.journal, c, name("w2"), 100)),
        Refusal::NotQueued
    );
    let order: Vec<JobId> = f.co.queued().iter().map(|j| j.id).collect();
    assert_eq!(order, vec![a, b]);
    let unknown = spec("group/z@1", 1).id();
    assert_eq!(
        refused(f.co.claim(&mut f.journal, unknown, name("w"), 100)),
        Refusal::UnknownJob
    );
}

#[test]
fn invalid_specs_and_ttls_write_nothing() {
    let mut f = Fixture::new();
    let head = f.journal.head();
    for attempts in [0, 17] {
        assert_eq!(
            refused(f.co.submit(&mut f.journal, spec("group/a@1", attempts))),
            Refusal::InvalidSpec
        );
    }
    let id = f.submit("group/a@1", 1);
    assert_ne!(f.journal.head(), head);
    let head = f.journal.head();
    let day = 24 * 60 * 60 * 1000;
    assert_eq!(
        refused(f.co.claim(&mut f.journal, id, name("w"), 0)),
        Refusal::InvalidTtl
    );
    assert_eq!(
        refused(f.co.claim(&mut f.journal, id, name("w"), day + 1)),
        Refusal::InvalidTtl
    );
    assert_eq!(f.journal.head(), head);
}

#[test]
fn a_second_coordinator_sees_the_first_ones_writes() {
    let mut f = Fixture::new();
    let id = f.submit("group/a@1", 2);
    let mut other = Coordinator::load(&f.journal, Box::new(f.clock.clone())).expect("load");
    let lease = f.claim(id, "w1");
    // `other` is behind but syncs before checking, so it cannot double-claim.
    assert_eq!(
        refused(other.claim(&mut f.journal, id, name("w2"), 100)),
        Refusal::NotQueued
    );
    other
        .start(&mut f.journal, &lease)
        .expect("start via other");
    f.co.sync(&f.journal).expect("sync");
    assert!(matches!(f.job(id).phase, Phase::Executing(_)));
}

#[test]
fn replay_refuses_events_that_break_the_rules() {
    let mut f = Fixture::new();
    let id = f.submit("group/a@1", 1);
    let lease = f.claim(id, "w1");
    let evidence = f.evidence(b"forged");

    // Success without a start, a report under a never-issued attempt, a second
    // submission, and an event time before the job's latest.
    let fence = Fence {
        attempt: 1,
        worker: name("w1"),
    };
    let bad = [
        Event::Succeeded {
            fence: fence.clone(),
            at: Millis(1_010),
            evidence,
        },
        Event::Started {
            fence: Fence {
                attempt: 9,
                worker: name("w1"),
            },
            at: Millis(1_010),
        },
        Event::Submitted {
            spec: spec("group/a@1", 1),
            at: Millis(1_010),
        },
        Event::Started {
            fence,
            at: Millis(1),
        },
    ];
    let mut seqs = Vec::new();
    for (i, event) in bad.iter().enumerate() {
        seqs.push(forge(&mut f.journal, id, &format!("forged-{i}"), event));
    }
    // A coordinator event on a foreign stream and an undecodable payload.
    let stray = f.journal.append(Command {
        key: CommandKey::new("forged-stray").expect("key"),
        stream: StreamId::new("other/stream").expect("stream"),
        expected: ExpectedVersion::Any,
        events: vec![NewEvent {
            kind: EventKind::new("coordinator.started").expect("kind"),
            schema: SCHEMA,
            artifacts: vec![],
            payload: vec![1, 2, 3],
        }],
    });
    seqs.push(stray.expect("stray").first_seq);
    // Other kinds on the job stream are not the coordinator's and are skipped.
    let foreign = f.journal.append(Command {
        key: CommandKey::new("foreign").expect("key"),
        stream: stream(id),
        expected: ExpectedVersion::Any,
        events: vec![NewEvent {
            kind: EventKind::new("audit.note").expect("kind"),
            schema: 1,
            artifacts: vec![],
            payload: vec![],
        }],
    });
    foreign.expect("foreign");

    f.co.sync(&f.journal).expect("sync");
    assert_eq!(f.co.rejected(), seqs.as_slice());
    assert_eq!(f.job(id).phase, Phase::Claimed(lease.clone()));
    f = f.restart();
    assert_eq!(f.co.rejected(), seqs.as_slice());

    // The real worker continues: appends use the stream's true version.
    f.co.start(&mut f.journal, &lease).expect("start");
    assert!(matches!(f.job(id).phase, Phase::Executing(_)));
}

#[test]
fn clock_regression_is_refused() {
    let mut f = Fixture::new();
    let id = f.submit("group/a@1", 1);
    let lease = f.claim(id, "w1");
    f.clock.set(999);
    assert_eq!(
        refused(f.co.start(&mut f.journal, &lease)),
        Refusal::ClockRegressed {
            last: Millis(1_000)
        }
    );
}
