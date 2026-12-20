//! Admission, budgets, readiness, evidence reuse, fairness and rationale.

mod support;

use continuum_scheduler::{
    Class, Decision, Deferral, Error, Finished, Policy, Priority, Scheduler, Settled, Status,
};
use support::{admitted, id, key, lock, policy, req, res};

fn scheduler() -> Scheduler {
    Scheduler::new(policy()).expect("policy")
}

#[test]
fn reserves_before_admission_and_releases_on_every_ending() {
    let mut s = scheduler();
    for n in 0..6 {
        s.submit(req(n, &format!("ws-{n}")), 0).expect("submit");
    }
    let first = s.decide(0);
    assert_eq!(admitted(&first), vec![id(0), id(1), id(2), id(3)]);
    assert_eq!(s.free(Class::Validation).slots, 0);
    assert!(first.iter().any(|d| matches!(
        d,
        Decision::Deferred { id: i, reason: Deferral::Capacity, .. } if *i == id(4)
    )));

    s.finish(&id(0), Finished::Passed).expect("pass");
    s.finish(&id(1), Finished::Failed).expect("fail");
    s.finish(&id(2), Finished::Aborted).expect("abort");
    s.cancel(&id(3)).expect("cancel");
    assert_eq!(s.free(Class::Validation), policy().validation);
    assert_eq!(s.status(&id(2)), Some(Status::Queued));
    assert_eq!(s.status(&id(1)), Some(Status::Settled(Settled::Failed)));
    assert_eq!(
        s.finish(&id(0), Finished::Passed),
        Err(Error::NotRunning(id(0)))
    );
    assert_eq!(s.cancel(&id(3)), Err(Error::Settled(id(3))));
}

#[test]
fn development_and_validation_budgets_are_separate() {
    let mut s = scheduler();
    for n in 0..4 {
        s.submit(req(n, &format!("v-{n}")), 0).expect("submit");
    }
    let mut dev = req(10, "dev");
    dev.class = Class::Development;
    dev.demand = res(2000, 4096, 2);
    s.submit(dev, 0).expect("submit");
    let decisions = s.decide(0);
    assert_eq!(admitted(&decisions).len(), 5);
    assert_eq!(s.free(Class::Validation).slots, 0);
    assert_eq!(s.free(Class::Development).slots, 0);

    let mut too_big = req(11, "dev");
    too_big.class = Class::Development;
    too_big.demand = res(1000, 1024, 3);
    assert_eq!(
        s.submit(too_big, 0),
        Err(Error::Unserved {
            request: id(11),
            class: Class::Development
        })
    );
}

#[test]
fn backpressure_refuses_submissions_past_the_waiting_bound() {
    let mut s = Scheduler::new(Policy {
        max_waiting: 2,
        ..policy()
    })
    .expect("policy");
    s.submit(req(0, "a"), 0).expect("submit");
    s.submit(req(1, "a"), 0).expect("submit");
    assert_eq!(
        s.submit(req(2, "a"), 0),
        Err(Error::Saturated {
            waiting: 2,
            limit: 2
        })
    );
    s.decide(0);
    s.submit(req(2, "a"), 0).expect("room after admission");
}

#[test]
fn invalid_requests_and_policies_change_nothing() {
    let mut s = scheduler();
    let mut no_slots = req(0, "a");
    no_slots.demand.slots = 0;
    assert_eq!(s.submit(no_slots, 0), Err(Error::NoSlots(id(0))));
    let mut orphan = req(1, "a");
    orphan.needs.insert(id(9));
    assert_eq!(
        s.submit(orphan, 0),
        Err(Error::UnknownPrerequisite {
            request: id(1),
            needs: id(9)
        })
    );
    s.submit(req(2, "a"), 0).expect("submit");
    assert_eq!(s.submit(req(2, "a"), 0), Err(Error::Duplicate(id(2))));
    assert_eq!(s.waiting(), 1);
    assert!(
        Scheduler::new(Policy {
            aging_step_ms: 0,
            ..policy()
        })
        .is_err()
    );
    assert!(
        Scheduler::new(Policy {
            workstream_slots: 0,
            ..policy()
        })
        .is_err()
    );
    assert!(
        Scheduler::new(Policy {
            max_waiting: 0,
            ..policy()
        })
        .is_err()
    );
    assert_eq!(s.cancel(&id(7)), Err(Error::Unknown(id(7))));
}

#[test]
fn prerequisites_gate_readiness_and_failures_block_the_chain() {
    let mut s = scheduler();
    s.submit(req(0, "a"), 0).expect("submit");
    let mut b = req(1, "a");
    b.needs.insert(id(0));
    s.submit(b, 0).expect("submit");
    let mut c = req(2, "a");
    c.needs.insert(id(1));
    s.submit(c, 0).expect("submit");

    assert_eq!(admitted(&s.decide(0)), vec![id(0)]);
    s.finish(&id(0), Finished::Failed).expect("fail");
    let decisions = s.decide(1);
    assert_eq!(
        decisions,
        vec![
            Decision::Blocked {
                id: id(1),
                prerequisite: id(0)
            },
            Decision::Blocked {
                id: id(2),
                prerequisite: id(1)
            },
        ]
    );
    assert_eq!(s.waiting(), 0);
}

#[test]
fn passing_prerequisite_releases_its_dependent() {
    let mut s = scheduler();
    s.submit(req(0, "a"), 0).expect("submit");
    let mut b = req(1, "a");
    b.needs.insert(id(0));
    s.submit(b, 0).expect("submit");
    assert_eq!(admitted(&s.decide(0)), vec![id(0)]);
    assert!(admitted(&s.decide(1)).is_empty());
    s.finish(&id(0), Finished::Passed).expect("pass");
    assert_eq!(admitted(&s.decide(2)), vec![id(1)]);
}

#[test]
fn reuses_only_passing_evidence_with_an_identical_key() {
    let mut s = scheduler();
    let mut a = req(0, "a");
    a.evidence = Some(key(1));
    s.submit(a, 0).expect("submit");
    s.decide(0);
    s.finish(&id(0), Finished::Passed).expect("pass");

    let mut same = req(1, "b");
    same.evidence = Some(key(1));
    let mut other = req(2, "b");
    other.evidence = Some(key(2));
    s.submit(same, 1).expect("submit");
    s.submit(other, 1).expect("submit");
    let decisions = s.decide(1);
    assert!(decisions.contains(&Decision::Reused {
        id: id(1),
        from: id(0)
    }));
    assert_eq!(admitted(&decisions), vec![id(2)]);

    s.finish(&id(2), Finished::Failed).expect("fail");
    let mut again = req(3, "b");
    again.evidence = Some(key(2));
    s.submit(again, 2).expect("submit");
    assert_eq!(
        admitted(&s.decide(2)),
        vec![id(3)],
        "failed evidence is not reused"
    );
}

#[test]
fn coalesces_in_flight_and_shares_the_result() {
    let mut s = scheduler();
    for n in 0..3 {
        let mut r = req(n, &format!("ws-{n}"));
        r.evidence = Some(key(7));
        s.submit(r, 0).expect("submit");
    }
    let decisions = s.decide(0);
    assert_eq!(admitted(&decisions), vec![id(0)]);
    assert!(decisions.contains(&Decision::Coalesced {
        id: id(1),
        leader: id(0)
    }));
    assert!(decisions.contains(&Decision::Coalesced {
        id: id(2),
        leader: id(0)
    }));
    assert_eq!(
        s.free(Class::Validation).slots,
        3,
        "one run for three requests"
    );
    assert!(s.decide(1).is_empty());
    let shared = s.finish(&id(0), Finished::Failed).expect("fail");
    assert_eq!(
        shared,
        vec![
            Decision::Shared {
                id: id(1),
                leader: id(0),
                passed: false
            },
            Decision::Shared {
                id: id(2),
                leader: id(0),
                passed: false
            },
        ]
    );
}

#[test]
fn followers_requeue_when_the_leader_ends_without_evidence() {
    let mut s = scheduler();
    for n in 0..2 {
        let mut r = req(n, "a");
        r.evidence = Some(key(7));
        s.submit(r, 0).expect("submit");
    }
    s.decide(0);
    assert_eq!(s.status(&id(1)), Some(Status::Following { leader: id(0) }));
    let requeued = s.finish(&id(0), Finished::Aborted).expect("abort");
    assert_eq!(
        requeued,
        vec![
            Decision::Requeued { id: id(0) },
            Decision::Requeued { id: id(1) }
        ]
    );
    // The leader runs again; its follower follows again.
    let decisions = s.decide(1);
    assert_eq!(admitted(&decisions), vec![id(0)]);
    assert!(decisions.contains(&Decision::Coalesced {
        id: id(1),
        leader: id(0)
    }));
    let requeued = s.cancel(&id(0)).expect("cancel");
    assert_eq!(requeued, vec![Decision::Requeued { id: id(1) }]);
    assert_eq!(admitted(&s.decide(2)), vec![id(1)]);
}

#[test]
fn locks_keep_conflicting_requests_apart() {
    let mut s = scheduler();
    for n in 0..2 {
        let mut r = req(n, &format!("ws-{n}"));
        r.locks.insert(lock("branch:main"));
        s.submit(r, 0).expect("submit");
    }
    let decisions = s.decide(0);
    assert_eq!(admitted(&decisions), vec![id(0)]);
    assert!(decisions.iter().any(|d| matches!(
        d,
        Decision::Deferred { id: i, reason: Deferral::Locked { by, .. }, .. }
            if *i == id(1) && *by == id(0)
    )));
    s.finish(&id(0), Finished::Passed).expect("pass");
    assert_eq!(admitted(&s.decide(1)), vec![id(1)]);
}

#[test]
fn one_workstream_cannot_take_every_slot_while_another_waits() {
    let mut s = scheduler();
    for n in 0..8 {
        s.submit(req(n, "flood"), 0).expect("submit");
    }
    s.submit(req(100, "small"), 50).expect("submit");
    let decisions = s.decide(50);
    let admitted = admitted(&decisions);
    assert!(
        admitted.contains(&id(100)),
        "independent workstream admitted at once"
    );
    assert_eq!(admitted.len(), 3, "flood held to its share of two slots");
    assert!(decisions.iter().any(|d| matches!(
        d,
        Decision::Deferred {
            reason: Deferral::WorkstreamShare { held: 2 },
            ..
        }
    )));
}

#[test]
fn alone_a_workstream_may_use_the_whole_budget() {
    let mut s = scheduler();
    for n in 0..4 {
        s.submit(req(n, "solo"), 0).expect("submit");
    }
    assert_eq!(admitted(&s.decide(0)).len(), 4);
}

#[test]
fn rank_records_priority_aging_and_unblocking() {
    let mut s = scheduler();
    let mut urgent = req(0, "a");
    urgent.priority = Priority(3);
    s.submit(urgent, 5_000).expect("submit");
    s.submit(req(1, "b"), 0).expect("submit");
    let mut c = req(2, "c");
    c.priority = Priority(3);
    s.submit(c, 5_000).expect("submit");
    let mut dependent = req(3, "c");
    dependent.needs.insert(id(2));
    s.submit(dependent, 5_000).expect("submit");

    let ranks: Vec<_> = s
        .decide(5_000)
        .into_iter()
        .filter_map(|d| match d {
            Decision::Admitted { id, rank, .. } => Some((id, rank)),
            _ => None,
        })
        .collect();
    // b waited 5 s at priority 0 (effective 5); a and c are priority 3; c
    // unblocks one dependent, so it beats a.
    assert_eq!(
        ranks.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
        vec![id(1), id(2), id(0)]
    );
    let (_, b) = ranks[0];
    assert_eq!(
        (b.position, b.effective, b.waited_ms, b.starving),
        (0, 5, 5_000, false)
    );
    let (_, c) = ranks[1];
    assert_eq!((c.effective, c.unblocks), (3, 1));
}

#[test]
fn starving_request_holds_capacity_until_it_fits() {
    let mut s = scheduler();
    s.submit(req(0, "a"), 0).expect("submit");
    s.submit(req(1, "b"), 0).expect("submit");
    s.decide(0);
    let mut big = req(10, "big");
    big.demand = res(4000, 8192, 4);
    s.submit(big, 0).expect("submit");
    let mut small = req(11, "c");
    small.priority = Priority(200);
    s.submit(small, 10_000).expect("submit");

    let decisions = s.decide(10_000);
    assert!(
        admitted(&decisions).is_empty(),
        "small held back for the starving request"
    );
    assert!(decisions.iter().any(|d| matches!(
        d,
        Decision::Deferred { id: i, reason: Deferral::HeldFor(holder), .. }
            if *i == id(11) && *holder == id(10)
    )));
    s.finish(&id(0), Finished::Passed).expect("pass");
    s.finish(&id(1), Finished::Passed).expect("pass");
    assert_eq!(admitted(&s.decide(10_001)), vec![id(10)]);
}

#[test]
fn same_calls_give_same_decisions() {
    let run = || {
        let mut s = scheduler();
        let mut log = Vec::new();
        for n in 0..10 {
            let mut r = req(n, &format!("ws-{}", n % 3));
            r.priority = Priority(u8::try_from(n % 4).unwrap_or(0));
            r.evidence = Some(key(n % 4));
            s.submit(r, u64::from(n) * 100).expect("submit");
            log.extend(s.decide(u64::from(n) * 100));
        }
        log
    };
    assert_eq!(run(), run());
}

#[test]
fn starving_request_keeps_its_lock_and_capacity_against_smaller_contenders() {
    let mut s = scheduler();
    // Two running jobs hold half the slots; one of them holds the lock.
    let mut holder = req(0, "a");
    holder.locks.insert(lock("branch:main"));
    s.submit(holder, 0).expect("submit");
    s.submit(req(1, "b"), 0).expect("submit");
    s.decide(0);
    let mut big = req(10, "big");
    // Short only on CPU once the lock frees, so slots stay available.
    big.demand = res(4000, 1024, 2);
    big.locks.insert(lock("branch:main"));
    s.submit(big, 0).expect("submit");

    // While the lock is taken, the starving request holds capacity: a small
    // request that would fit only by eating into it waits.
    s.submit(req(11, "c"), 10_000).expect("submit");
    let decisions = s.decide(10_000);
    assert!(decisions.iter().any(|d| matches!(
        d,
        Decision::Deferred { id: i, reason: Deferral::Locked { .. }, .. } if *i == id(10)
    )));
    assert!(decisions.iter().any(|d| matches!(
        d,
        Decision::Deferred { id: i, reason: Deferral::HeldFor(h), .. } if *i == id(11) && *h == id(10)
    )));

    // The lock frees but capacity is still short: a small same-lock request
    // that fits must not take the lock from it.
    s.finish(&id(0), Finished::Passed).expect("pass");
    let mut small = req(12, "d");
    small.priority = Priority(200);
    small.demand = res(0, 0, 1);
    small.locks.insert(lock("branch:main"));
    s.submit(small, 10_001).expect("submit");
    let mut filler = req(13, "e");
    filler.demand = res(0, 0, 1);
    s.submit(filler, 10_001).expect("submit");
    s.submit(req(14, "f"), 10_001).expect("submit");
    let decisions = s.decide(10_001);
    assert!(decisions.iter().any(|d| matches!(
        d,
        Decision::Deferred { id: i, reason: Deferral::HeldFor(h), .. } if *i == id(12) && *h == id(10)
    )));
    s.finish(&id(1), Finished::Passed).expect("pass");
    assert!(admitted(&s.decide(10_002)).contains(&id(10)));
}

/// Codex P1 on 72175ca: with a development job holding the lock, smaller
/// validations and fresh development jobs must not keep replenishing the
/// blockers of a starving validation that needs both the lock and capacity.
#[test]
fn starving_request_is_not_starved_by_alternating_lock_and_capacity_blockers() {
    let mut s = Scheduler::new(Policy {
        validation: res(2000, 4096, 2),
        ..policy()
    })
    .expect("policy");
    let dev = |n: u32| {
        let mut r = req(n, &format!("dev-{n}"));
        r.class = Class::Development;
        r.locks.insert(lock("L"));
        r
    };
    s.submit(dev(0), 0).expect("submit");
    s.decide(0);
    let mut big = req(100, "big");
    big.demand = res(2000, 4096, 2);
    big.locks.insert(lock("L"));
    s.submit(big, 0).expect("submit");

    // While dev-0 holds L, neither a small validation nor a new development
    // job with L may start.
    s.submit(req(1_000, "small"), 10_000).expect("submit");
    s.submit(dev(1), 10_000).expect("submit");
    let decisions = s.decide(10_000);
    assert!(admitted(&decisions).is_empty(), "{decisions:?}");
    // Once L frees, the starving validation gets both lock and capacity.
    s.finish(&id(0), Finished::Passed).expect("finish");
    assert_eq!(admitted(&s.decide(10_001)), vec![id(100)]);
}

#[test]
fn restored_outcomes_satisfy_or_block_dependents_without_waiting() {
    let mut s = Scheduler::new(Policy {
        max_waiting: 2,
        ..policy()
    })
    .expect("policy");
    let mut passed = req(0, "ws");
    passed.evidence = Some(key(0));
    s.restore(
        passed,
        Settled::Shared {
            leader: id(9),
            passed: true,
        },
        0,
    )
    .expect("restore");
    s.restore(req(1, "ws"), Settled::Failed, 0)
        .expect("restore");
    assert_eq!(s.status(&id(0)), Some(Status::Settled(Settled::Passed)));
    assert_eq!(s.waiting(), 0, "restored requests never wait");
    assert_eq!(s.free(Class::Validation), policy().validation);
    assert_eq!(
        s.restore(req(1, "ws"), Settled::Passed, 0),
        Err(Error::Duplicate(id(1)))
    );

    let mut after_pass = req(2, "ws");
    after_pass.needs.insert(id(0));
    let mut after_fail = req(3, "ws");
    after_fail.needs.insert(id(1));
    let mut same_key = req(4, "other");
    same_key.evidence = Some(key(0));
    s.submit(after_pass, 0).expect("submit");
    s.submit(after_fail, 0).expect("submit");
    assert!(matches!(
        s.submit(same_key.clone(), 0),
        Err(Error::Saturated { .. })
    ));
    let decisions = s.decide(0);
    assert_eq!(admitted(&decisions), vec![id(2)]);
    assert!(decisions.contains(&Decision::Blocked {
        id: id(3),
        prerequisite: id(1)
    }));
    s.submit(same_key, 0).expect("room again");
    assert!(s.decide(0).contains(&Decision::Reused {
        id: id(4),
        from: id(0)
    }));
}
