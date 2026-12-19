//! The gateway over a real journal port: reconnect, gaps, duplicates, cursor
//! expiry and snapshot recovery, stale revisions, cached reads, quotas and auth.

mod common;

use common::*;
use continuum_agent_mcp::{Follower, Freshness, GatewayError, Limits, Millis};
use continuum_ports::{
    Applied, ExpectedVersion, JobSpec, Permission, PortError, SourceRevision, TaskName,
};

fn positions(feed: &continuum_agent_mcp::Feed) -> Vec<u64> {
    feed.events.iter().map(|r| r.position.get()).collect()
}

#[test]
fn a_reader_reconnects_from_its_cursor_and_sees_only_what_it_missed() {
    let dir = Dir::new("reconnect");
    let clock = Manual::default();
    let g = gateway(&dir, &clock, generous());
    let (a, b) = (writer("agent-a"), reader("agent-b"));
    let s = stream(MILL, "coord");
    g.publish(
        &a,
        &key("1"),
        &s,
        &event("job.claimed", "j1"),
        ExpectedVersion::Absent,
    )
    .expect("first");
    let feed = g.read(&b, &s, None, 10).expect("read");
    assert_eq!((positions(&feed), feed.head), (vec![1], Some(v(1))));
    assert_eq!(feed.freshness, Freshness::Live);
    let mut follower = Follower::new(None);
    for r in &feed.events {
        assert_eq!(follower.admit(r.position), Ok(true));
    }

    // b disconnects; a publishes twice; b comes back with its cursor.
    for (n, text) in [(1, "j2"), (2, "j3")] {
        g.publish(
            &a,
            &key(&format!("k{n}")),
            &s,
            &event("job.claimed", text),
            ExpectedVersion::Exactly(v(n)),
        )
        .expect("publish");
    }
    let feed = g.read(&b, &s, follower.cursor(), 10).expect("reconnect");
    assert_eq!(positions(&feed), vec![2, 3]);
    follower.check_head(feed.head).expect("same history");
    // A redelivered batch (a retried response) is dropped by the follower.
    for r in feed.events.iter().chain(feed.events.iter()) {
        follower.admit(r.position).expect("no gap");
    }
    assert_eq!(follower.cursor(), Some(v(3)));
}

#[test]
fn a_cursor_past_the_head_is_refused_as_stale_on_reconnect() {
    let dir = Dir::new("stale-cursor");
    let clock = Manual::default();
    let g = gateway(&dir, &clock, generous());
    let a = writer("agent-a");
    let s = stream(MILL, "coord");
    g.publish(&a, &key("1"), &s, &event("k", "x"), ExpectedVersion::Absent)
        .expect("publish");
    assert_eq!(
        g.read(&a, &s, Some(v(5)), 10),
        Err(GatewayError::StaleCursor {
            cursor: v(5),
            head: Some(v(1))
        })
    );
    let empty = stream(MILL, "never-written");
    assert_eq!(
        g.read(&a, &empty, Some(v(1)), 10),
        Err(GatewayError::StaleCursor {
            cursor: v(1),
            head: None
        })
    );
}

#[test]
fn an_expired_cursor_recovers_through_a_snapshot() {
    let dir = Dir::new("expired");
    let clock = Manual::default();
    let g = gateway(&dir, &clock, generous());
    let a = writer("agent-a");
    let s = stream(MILL, "coord");
    let mut expected = ExpectedVersion::Absent;
    for n in 1..=5 {
        let appended = g
            .publish(&a, &key(&format!("k{n}")), &s, &event("k", "x"), expected)
            .expect("publish");
        expected = ExpectedVersion::Exactly(appended.position);
    }
    g.port().set(Fault::RetainFrom(4));
    assert_eq!(
        g.read(&a, &s, Some(v(1)), 10),
        Err(GatewayError::CursorExpired { oldest: v(4) })
    );
    let snapshot = g.snapshot(&a, &s).expect("snapshot");
    assert_eq!(snapshot.head, Some(v(5)));
    let mut follower = Follower::new(Some(v(1)));
    follower.reset(snapshot.head);
    let feed = g.read(&a, &s, follower.cursor(), 10).expect("resume");
    assert!(feed.events.is_empty());
    assert_eq!(feed.head, Some(v(5)));
}

#[test]
fn gaps_and_duplicates_from_the_source_are_refused_not_delivered() {
    let dir = Dir::new("gaps");
    let clock = Manual::default();
    let g = gateway(&dir, &clock, generous());
    let a = writer("agent-a");
    let s = stream(MILL, "coord");
    g.publish(&a, &key("1"), &s, &event("k", "x"), ExpectedVersion::Absent)
        .expect("publish");
    g.publish(
        &a,
        &key("2"),
        &s,
        &event("k", "y"),
        ExpectedVersion::Exactly(v(1)),
    )
    .expect("publish");

    g.port().set(Fault::SkipFirst);
    assert_eq!(
        g.read(&a, &s, None, 10),
        Err(GatewayError::Gap {
            expected: v(1),
            found: v(2)
        })
    );
    g.port().set(Fault::Repeat);
    assert!(matches!(
        g.read(&a, &s, None, 10),
        Err(GatewayError::Gap { .. })
    ));
    // Neither bad page reached the cache.
    g.port().set(Fault::Down);
    assert!(matches!(
        g.read(&a, &s, None, 10),
        Err(GatewayError::Port(PortError::Unavailable { .. }))
    ));
}

#[test]
fn a_stale_head_is_refused_and_a_retry_under_the_same_key_replays() {
    let dir = Dir::new("stale-revision");
    let clock = Manual::default();
    let g = gateway(&dir, &clock, generous());
    let (a, b) = (writer("agent-a"), writer("agent-b"));
    let s = stream(MILL, "coord");
    // Both saw the empty stream; a wins the race.
    let first = g
        .publish(
            &a,
            &key("claim"),
            &s,
            &event("job.claimed", "a"),
            ExpectedVersion::Absent,
        )
        .expect("a");
    assert_eq!(
        g.publish(
            &b,
            &key("claim"),
            &s,
            &event("job.claimed", "b"),
            ExpectedVersion::Absent
        ),
        Err(GatewayError::StaleRevision {
            expected: None,
            head: Some(v(1))
        })
    );
    // a's retry (a lost response) returns the first outcome, not a conflict.
    let retry = g
        .publish(
            &a,
            &key("claim"),
            &s,
            &event("job.claimed", "a"),
            ExpectedVersion::Absent,
        )
        .expect("replay");
    assert_eq!((retry.position, retry.replayed), (first.position, true));
    // The same key for a different command is refused.
    assert_eq!(
        g.publish(
            &a,
            &key("claim"),
            &s,
            &event("job.claimed", "other"),
            ExpectedVersion::Exactly(v(1))
        ),
        Err(GatewayError::Port(PortError::IdempotencyConflict(key(
            "claim"
        ))))
    );
    assert_eq!(g.read(&a, &s, None, 10).expect("read").events.len(), 1);
}

#[test]
fn reads_are_served_from_a_bounded_cache_while_the_store_is_down_and_writes_are_not() {
    let dir = Dir::new("offline");
    let clock = Manual::default();
    let g = gateway(&dir, &clock, generous());
    let a = writer("agent-a");
    let s = stream(MILL, "coord");
    g.publish(&a, &key("1"), &s, &event("k", "x"), ExpectedVersion::Absent)
        .expect("publish");
    g.read(&a, &s, None, 10).expect("warm");
    clock.advance(1_000);
    g.port().set(Fault::Down);

    let feed = g.read(&a, &s, None, 10).expect("cached");
    assert_eq!(positions(&feed), vec![1]);
    assert_eq!(feed.freshness, Freshness::Cached { as_of: Millis(0) });
    let snapshot = g.snapshot(&a, &s).expect("cached snapshot");
    assert_eq!(snapshot.head, Some(v(1)));

    // Not for a caller without ReadEvents, even one the cache has seen nothing about.
    let outsider = writer("outsider");
    let nobody = auth("nobody", &[Permission::AppendEvents], &[MILL]);
    assert!(matches!(
        g.read(&nobody, &s, None, 10),
        Err(GatewayError::Port(PortError::Unavailable { .. }))
    ));
    assert!(
        g.read(&outsider, &s, None, 10).is_ok(),
        "same grant, same copy"
    );
    // Never for writes.
    assert_eq!(
        g.publish(
            &a,
            &key("2"),
            &s,
            &event("k", "y"),
            ExpectedVersion::Exactly(v(1))
        ),
        Err(GatewayError::Port(PortError::Unavailable {
            applied: Applied::No,
            detail: "injected outage".into()
        }))
    );
    // Not once the copy is older than the policy allows.
    clock.advance(10_000);
    assert!(g.read(&a, &s, None, 10).is_err());
}

#[test]
fn quotas_are_per_principal_and_per_class() {
    let dir = Dir::new("quota");
    let clock = Manual::default();
    let g = gateway(
        &dir,
        &clock,
        Limits {
            reads: 2,
            writes: 1,
            window_ms: 1_000,
        },
    );
    let (a, b) = (writer("agent-a"), writer("agent-b"));
    let s = stream(MILL, "coord");
    g.publish(&a, &key("1"), &s, &event("k", "x"), ExpectedVersion::Absent)
        .expect("write");
    assert_eq!(
        g.publish(
            &a,
            &key("2"),
            &s,
            &event("k", "y"),
            ExpectedVersion::Exactly(v(1))
        ),
        Err(GatewayError::QuotaExceeded {
            retry_after_ms: 1_000
        })
    );
    g.read(&a, &s, None, 10).expect("read 1");
    g.snapshot(&a, &s).expect("read 2");
    clock.advance(250);
    assert_eq!(
        g.read(&a, &s, None, 10),
        Err(GatewayError::QuotaExceeded {
            retry_after_ms: 750
        })
    );
    g.read(&b, &s, None, 10).expect("b has its own budget");
    clock.advance(750);
    g.publish(
        &a,
        &key("2"),
        &s,
        &event("k", "y"),
        ExpectedVersion::Exactly(v(1)),
    )
    .expect("next window");
}

#[test]
fn every_call_needs_its_own_grant_on_the_stream_repository() {
    let dir = Dir::new("auth");
    let clock = Manual::default();
    let g = gateway(&dir, &clock, generous());
    let s = stream(MILL, "coord");
    let read_only = reader("ro");
    let elsewhere = auth(
        "elsewhere",
        &[Permission::ReadEvents, Permission::AppendEvents],
        &[OTHER],
    );
    let forbidden = |permission| {
        GatewayError::Port(PortError::Forbidden {
            permission,
            repository: repo(MILL),
        })
    };
    assert_eq!(
        g.publish(
            &read_only,
            &key("1"),
            &s,
            &event("k", "x"),
            ExpectedVersion::Absent
        ),
        Err(forbidden(Permission::AppendEvents))
    );
    assert_eq!(
        g.read(&elsewhere, &s, None, 10),
        Err(forbidden(Permission::ReadEvents))
    );
    assert_eq!(
        g.snapshot(&elsewhere, &s),
        Err(forbidden(Permission::ReadEvents))
    );
}

fn spec() -> JobSpec {
    JobSpec {
        at: SourceRevision {
            repository: repo(MILL),
            revision: continuum_kernel::GitObjectId::from_hex(1, &"1".repeat(40))
                .expect("revision"),
        },
        task: TaskName::new("cargo-test").expect("task"),
        limits: continuum_ports::Limits::new(60, 512).expect("limits"),
    }
}

fn exhausted<T: std::fmt::Debug>(r: Result<T, GatewayError>) -> bool {
    matches!(r, Err(GatewayError::QuotaExceeded { .. }))
}

/// Assembly regression: `Gateway::jobs` is the only way to build job tools, and
/// they charge that gateway's budget, never another's.
#[test]
fn jobs_charge_the_budget_of_the_gateway_that_built_them() {
    let (dir, other) = (Dir::new("jobs-assembly"), Dir::new("jobs-assembly-other"));
    let clock = Manual::default();
    let one = Limits {
        reads: 1,
        writes: 1,
        window_ms: 60_000,
    };
    let (g, h) = (gateway(&dir, &clock, one), gateway(&other, &clock, one));
    let jobs = g.jobs(Box::new(MemoryJobs::default()));
    let a = auth(
        "busy",
        &[
            Permission::SubmitJobs,
            Permission::ReadJobs,
            Permission::ReadEvents,
            Permission::AppendEvents,
        ],
        &[MILL],
    );
    let s = stream(MILL, "coord");
    let publish = |gw: &continuum_agent_mcp::Gateway<Faulty>, k: &str| {
        gw.publish(&a, &key(k), &s, &event("k", "x"), ExpectedVersion::Absent)
    };

    let job = jobs.submit(&a, &key("j"), &spec()).expect("submit").job;
    assert!(
        exhausted(publish(&g, "e1")),
        "submit spent g's write budget"
    );
    assert!(exhausted(jobs.submit(&a, &key("j2"), &spec())));
    publish(&h, "e1").expect("h keeps its own write budget");

    jobs.job(&a, &job).expect("job");
    assert!(
        exhausted(g.read(&a, &s, None, 10)),
        "job spent g's read budget"
    );
    assert!(exhausted(jobs.job(&a, &job)));
    h.read(&a, &s, None, 10)
        .expect("h keeps its own read budget");
}
