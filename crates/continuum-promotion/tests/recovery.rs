//! Restart recovery (#911): the failpoint matrix before and after intent and
//! before and after promotion, with and without an external change while the
//! process was down, plus the cases recovery must escalate.
mod common;

use common::*;
use continuum_promotion::{Blocker, Disposition, Recovered};

/// Where the process stops.
#[derive(Clone, Copy, Debug)]
enum Failpoint {
    /// Authorized, but the intent never reached the journal.
    BeforeIntent,
    /// Intent recorded, nothing attempted.
    AfterIntent,
    /// Attempt recorded, the update never left.
    BeforeSend,
    /// The remote applied the update; its outcome was never recorded.
    AfterSend,
    /// The remote applied the update and the reply was lost.
    LostReply,
    /// Outcome recorded.
    AfterOutcome,
}

const FAILPOINTS: [Failpoint; 6] = [
    Failpoint::BeforeIntent,
    Failpoint::AfterIntent,
    Failpoint::BeforeSend,
    Failpoint::AfterSend,
    Failpoint::LostReply,
    Failpoint::AfterOutcome,
];

/// A fixture stopped at `failpoint` and restarted, its operation (if any) and
/// the scripted remote with the updates it received so far.
fn crash_at(failpoint: Failpoint) -> (Fixture, Option<OperationId>, Scripted, GitObjectId) {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let mut remote = Scripted::at(&f.base);
    let id = match failpoint {
        Failpoint::BeforeIntent => {
            let target = f.target(&candidate);
            let grant = f.grant(&target);
            let request = continuum_authority::Request {
                target,
                evidence: vec![EvidenceRef(*f.inputs.key().digest())],
                grant: Some(grant),
            };
            let (_, permit) = f
                .authority
                .authorize(&mut f.journal, &auth("bot", true), request)
                .expect("authorize");
            assert!(permit.is_some());
            None
        }
        _ => Some(f.prepare(&candidate).expect("prepare")),
    };
    let step = match failpoint {
        Failpoint::BeforeIntent | Failpoint::AfterIntent => None,
        Failpoint::BeforeSend => Some(Step::CrashBeforeSend),
        Failpoint::AfterSend => Some(Step::ApplyThenCrash),
        Failpoint::LostReply => Some(Step::ApplyThenLose),
        Failpoint::AfterOutcome => Some(Step::Honest),
    };
    if let (Some((id, permit)), Some(step)) = (&id, step) {
        remote.steps.push_back(step);
        let _ = catch_unwind(AssertUnwindSafe(|| f.promote(permit, &mut remote, id)));
    }
    f.restart();
    (f, id.map(|(id, _)| id), remote, candidate)
}

fn recover(f: &mut Fixture, remote: &mut Scripted) -> Vec<Recovered> {
    let mut objects = GitCli::open(&f.repo.dir()).expect("open");
    f.promotions
        .recover(&mut f.journal, remote, &mut objects)
        .expect("recover")
}

/// Re-authorize the intent after the restart and promote again.
fn resume(f: &mut Fixture, remote: &mut Scripted, id: &OperationId) -> Phase {
    let intent = f.promotions.get(id).expect("op").intent.clone();
    let (_, permit) = f
        .authority
        .authorize(&mut f.journal, &auth("bot", true), intent.request())
        .expect("authorize");
    let permit = permit.expect("allowed");
    f.promote(&permit, remote, id).expect("promote")
}

#[test]
fn every_failpoint_recovers_to_one_promotion_without_a_blind_retry() {
    for failpoint in FAILPOINTS {
        let (mut f, id, mut remote, candidate) = crash_at(failpoint);
        let sent = remote.sent;
        let found = recover(&mut f, &mut remote);
        assert_eq!(remote.sent, sent, "{failpoint:?}: recovery sends nothing");
        let attempted = Phase::Attempted { attempt: 1 };
        let expected = match failpoint {
            Failpoint::BeforeIntent | Failpoint::AfterOutcome => vec![],
            Failpoint::AfterIntent => vec![(Phase::Prepared, Disposition::Resume { attempts: 0 })],
            Failpoint::BeforeSend => vec![(attempted, Disposition::Resume { attempts: 1 })],
            Failpoint::AfterSend => vec![(attempted, Disposition::Settled(Phase::Confirmed))],
            Failpoint::LostReply => vec![(
                Phase::OutcomeUnknown {
                    attempt: 1,
                    reason: "connection reset".into(),
                },
                Disposition::Settled(Phase::Confirmed),
            )],
        };
        let seen: Vec<_> = found
            .iter()
            .map(|r| (r.was.clone(), r.disposition.clone()))
            .collect();
        assert_eq!(seen, expected, "{failpoint:?}");
        assert!(found.iter().all(|r| Some(r.id) == id));
        let dispositions: Vec<_> = found.into_iter().map(|r| r.disposition).collect();
        if let Some(Disposition::Resume { .. }) = dispositions.first() {
            let id = id.expect("operation");
            assert_eq!(resume(&mut f, &mut remote, &id), Phase::Confirmed);
        }
        match failpoint {
            Failpoint::BeforeIntent => {
                assert_eq!(remote.value, Some(f.base.clone()), "no intent, no update");
                assert_eq!(remote.sent, 0);
            }
            _ => {
                assert_eq!(remote.value, Some(candidate), "{failpoint:?}");
                assert_eq!(remote.sent, 1, "{failpoint:?}: exactly one update");
            }
        }
        // Recovery is idempotent: a second run finds nothing left to do.
        assert!(recover(&mut f, &mut remote).is_empty(), "{failpoint:?}");
        assert!(f.promotions.rejected().is_empty());
    }
}

#[test]
fn an_external_change_while_down_halts_every_failpoint_and_is_left_in_place() {
    for failpoint in FAILPOINTS {
        let (mut f, id, mut remote, _) = crash_at(failpoint);
        let external = f.candidate("someone else");
        remote.value = Some(external.clone());
        let sent = remote.sent;
        let found = recover(&mut f, &mut remote);
        let expected = match failpoint {
            Failpoint::BeforeIntent | Failpoint::AfterOutcome => vec![],
            _ => vec![Disposition::Settled(Phase::Diverged {
                observed: Some(external.clone()),
            })],
        };
        let dispositions: Vec<_> = found.into_iter().map(|r| r.disposition).collect();
        assert_eq!(dispositions, expected, "{failpoint:?}");
        assert_eq!(remote.value, Some(external), "{failpoint:?}: no rollback");
        assert_eq!(remote.sent, sent, "{failpoint:?}: no overwrite");
        if let (Some(id), false) = (id, dispositions.is_empty()) {
            assert!(matches!(
                f.promotions.get(&id).expect("op").phase,
                Phase::Diverged { .. }
            ));
        }
    }
}

#[test]
fn an_unreadable_remote_blocks_and_records_nothing_until_it_answers() {
    let (mut f, id, mut remote, _) = crash_at(Failpoint::AfterSend);
    let id = id.expect("operation");
    remote.read_fails = true;
    let stream = StreamId::new(format!("promotion/{}", id.hex())).expect("stream");
    let version = f.journal.stream_version(&stream);
    let found = recover(&mut f, &mut remote);
    assert_eq!(
        found,
        vec![Recovered {
            id,
            was: Phase::Attempted { attempt: 1 },
            disposition: Disposition::Blocked(Blocker::Unreadable(RemoteError(
                "connection refused".into()
            ))),
        }]
    );
    assert_eq!(f.journal.stream_version(&stream), version);
    remote.read_fails = false;
    let found = recover(&mut f, &mut remote);
    assert_eq!(found[0].disposition, Disposition::Settled(Phase::Confirmed));
}

#[test]
fn an_exhausted_retry_policy_or_a_missing_candidate_escalates() {
    let (mut f, id, mut remote, _) = crash_at(Failpoint::BeforeSend);
    let id = id.expect("operation");
    f.promotions = Promotions::load(&f.journal, retries(1), Box::new(FixedClock)).expect("load");
    let found = recover(&mut f, &mut remote);
    assert_eq!(
        found[0].disposition,
        Disposition::Blocked(Blocker::RetryLimit { attempts: 1 })
    );
    assert_eq!(f.phase(&id), Phase::RetryEligible { attempts: 1 });
    assert_eq!(remote.sent, 0);

    // The candidate is not in the local object store: it cannot be sent again.
    let (mut f, _, mut remote, _) = crash_at(Failpoint::AfterIntent);
    let elsewhere = Repo::new();
    let mut objects = GitCli::open(&elsewhere.dir()).expect("open");
    let found = f
        .promotions
        .recover(&mut f.journal, &mut remote, &mut objects)
        .expect("recover");
    assert!(matches!(
        found[0].disposition,
        Disposition::Blocked(Blocker::MissingCandidate(_))
    ));
    assert_eq!(remote.sent, 0);
}

#[test]
fn recovery_covers_only_the_remote_s_repository() {
    let (mut f, _, mut remote, _) = crash_at(Failpoint::AfterSend);
    remote.repository = RepositoryId::new("other/repo").expect("repository");
    assert!(recover(&mut f, &mut remote).is_empty());
    assert_eq!(f.promotions.pending().count(), 1);
}
