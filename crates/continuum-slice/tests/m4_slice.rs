//! The M4 vertical slice (Mill Board #918), asserted. `examples/m4_slice.rs`
//! prints the same run. See `docs/m4-slice-v1.md`.

mod slice;

use continuum_affected::{Fallback, Selection};
use continuum_application::{Applications, Attempt, Conflict, Report, RetryPolicy, Strategy};
use continuum_closure::{Target, resolve};
use continuum_coordinator::Phase as JobPhase;
use continuum_group::Combination;
use continuum_planner::{Block, Contention};
use continuum_promotion::{Disposition, Phase};
use continuum_telemetry::live;
use continuum_telemetry::model::{Config, LiveMetric, Metric, Snapshot, Value};
use continuum_worker::{Ending, Scheduled};
use continuum_worktree::prepare;
use slice::*;

#[test]
fn the_vertical_slice_runs_end_to_end() {
    let run = run();

    // Exact transaction and group provenance.
    assert_eq!(run.plan.proposals.len(), 2, "one group per transaction");
    assert!(run.plan.blocked.is_empty());
    let paths: Vec<_> = run
        .plan
        .contention
        .iter()
        .filter_map(|c| match c {
            Contention::Paths { paths, .. } => Some(paths.clone()),
            Contention::Related { .. } => None,
        })
        .collect();
    assert_eq!(paths.len(), 1, "the overlapping edit is reported");
    assert_eq!(paths[0][0].as_bytes(), b"tool/src/lib.rs");
    for v in [&run.feature, &run.rival, &run.rebased] {
        let required: Vec<_> = v
            .group
            .checks()
            .iter()
            .map(|c| c.as_str().to_owned())
            .collect();
        assert!(
            required.iter().all(|c| v.check_names().contains(c)),
            "every check a transaction requires runs: {required:?}"
        );
    }
    assert_eq!(run.feature.group.combination(), Combination::Compatible);
    assert_eq!(
        run.feature.provenance.applied.len(),
        2,
        "builder and tester changes"
    );

    // Affected checks where analysis bounds the change, the full run where not.
    assert_eq!(scope(&run.feature.affected), "affected: tool");
    assert!(matches!(
        run.rival.affected.as_ref().map(|a| a.selection()),
        Some(Selection::Full(Fallback::Unknown(_, _)))
    ));
    assert_eq!(run.feature.check_names().len(), 2);
    assert_eq!(
        run.rival.check_names().len(),
        6,
        "two templates x three members"
    );

    // Resource admission: one slot, so one job waited, and every reservation
    // came back.
    let deferred = run
        .admissions
        .iter()
        .filter(|r| matches!(r.scheduled, Scheduled::Deferred { .. }))
        .count();
    assert_eq!(
        deferred, 1,
        "the second job waited for the slot, journaled once"
    );
    for job in [run.feature_job, run.rival_job] {
        let released: Vec<_> = run
            .admissions
            .iter()
            .filter(|r| r.job == job)
            .filter_map(|r| match r.scheduled {
                Scheduled::Released(e) => Some(e),
                _ => None,
            })
            .collect();
        assert_eq!(released, vec![Ending::Passed]);
    }

    // Evidence reuse: asked again, the passing run is found, not repeated.
    assert!(run.reused);
    assert_eq!(run.feature_runs, 1);

    // Independent manual authorization.
    assert!(
        run.self_approval.contains("SelfApproval"),
        "{}",
        run.self_approval
    );
    assert!(
        run.unapproved.contains("InsufficientApprovals"),
        "{}",
        run.unapproved
    );
    assert!(run.foreign.contains("NotReady(Mismatch"), "{}", run.foreign);

    // Conditional promotion with read-back; the rival diverges, nothing resent.
    assert_eq!(run.feature_phase, Phase::Confirmed);
    assert_eq!(
        run.rival_phase,
        Phase::Diverged {
            observed: Some(run.feature.candidate.clone())
        }
    );
    assert_eq!(run.remote_head, run.feature.candidate);
    assert_eq!(
        run.updates_sent, 1,
        "the rival saw the moved branch before sending"
    );

    // The stale rival is blocked on the new base; its rebase conflicts in
    // meaning with the tester's test, fails validation and is not ready.
    assert!(
        run.replan
            .blocked
            .iter()
            .any(|b| b.transaction.as_str() == RIVAL_TX
                && matches!(b.block, Block::StaleBase { .. }))
    );
    assert_eq!(scope(&run.rebased.affected), "affected: tool");
    assert_eq!(run.rebased_phase, JobPhase::Failed);
    let results: Vec<_> = run
        .rebased_results
        .iter()
        .map(|(name, status, _)| (name.as_str(), status.as_str()))
        .collect();
    assert_eq!(results[0], ("check:tool", "Passed"), "it compiles");
    assert_eq!(results[1].0, "test:tool");
    assert!(results[1].1.starts_with("Failed"), "{results:?}");
    let log = &run.rebased_results[1].2;
    assert!(
        log.contains("left: 9") && log.contains("right: 8"),
        "the tester's assertion is what fails: {log}"
    );
    assert!(!run.rebased_reusable, "failed evidence is never reused");
    assert!(
        run.rebased_gate
            .starts_with("NotReady(NotPassed { check: \"test:tool\""),
        "{}",
        run.rebased_gate
    );

    // Mill Board: runtime state reported as comments, the feature handed off.
    let feature = &run.feature_card;
    assert_eq!(feature.column, "v_and_ving");
    let kinds: Vec<_> = feature
        .comments
        .iter()
        .map(|(_, k, _)| k.as_str())
        .collect();
    assert_eq!(kinds, ["note", "note", "handoff"]);
    assert!(feature.comments[0].2.contains("verified"));
    assert!(feature.comments[1].2.contains("integrated by promotion:"));
    let rival = &run.rival_card;
    assert_eq!(
        (rival.column.as_str(), rival.claim.as_deref()),
        ("building", Some(RIVAL))
    );
    let kinds: Vec<_> = rival.comments.iter().map(|(_, k, _)| k.as_str()).collect();
    assert_eq!(kinds, ["note", "blocker", "blocker"]);

    // Telemetry from the first run.
    assert!(!run.telemetry.observations.is_empty());
    assert!(run.telemetry.rejected.is_empty());
    let outcomes = observed(&run.telemetry, LiveMetric::ApplicationOutcome);
    assert_eq!(outcomes, [Value::Class("applied"); 3], "one per candidate");
    let mut changes = observed(&run.telemetry, LiveMetric::GroupChanges);
    changes.sort_by_key(|v| matches!(v, Value::Measured(2)));
    let expected = [1, 1, 2].map(Value::Measured);
    assert_eq!(changes, expected, "rival, rebased rival, feature");

    // Event replay rebuilds the same state.
    let r = &run.replay;
    assert_eq!(r.jobs_live, r.jobs_replayed);
    assert_eq!(r.admissions_live, r.admissions_replayed);
    assert_eq!(r.operations_live, r.operations_replayed);
    assert_eq!(r.rejected, 0);
    assert!(r.verified);
}

/// The values of one live metric, in snapshot order.
fn observed(s: &Snapshot, metric: LiveMetric) -> Vec<Value> {
    s.of(Metric::Live(metric)).map(|(_, o)| o.value).collect()
}

/// A change that no longer applies, and a base that moves during the attempt,
/// are recorded and observed as what they are, from real worktree results.
#[test]
fn conflicted_and_stale_attempts_are_recorded_and_observed() {
    let mut s = Slice::new(1);
    let (_, build) = s.publish(&[("tool/src/lib.rs", TOOL_EIGHT)]);
    let (moved, _) = s.publish(&[("tool/src/lib.rs", TOOL_NINE)]);
    let strategy = Strategy::new("exact-path", "git").expect("strategy");
    let mut applications = Applications::load(&s.journal).expect("load");
    let closure_at = |s: &Slice, base| {
        let target = Target {
            repository: repository().as_str().to_owned(),
            revision: base,
        };
        resolve(&s.store, &target, &[build.id().clone()]).expect("closure")
    };

    // The base moves to a commit that edits the same file while applying.
    let old = s.base();
    let first = Attempt::begin(&closure_at(&s, old.clone()), strategy, who(BUILDER));
    let applied = prepare(&s.repo.dir(), &s.repo.scratch(), &closure_at(&s, old)).expect("applies");
    let report = Report::Applied {
        tree: applied.candidate().tree.clone(),
        evidence: Vec::new(),
    };
    applied.remove().expect("remove");
    let new = s.repo.oid(&moved);
    let stale = first.finish(&new, report).expect("finish");
    applications.record(&mut s.journal, &stale).expect("record");

    // The retry on the new base meets the other edit.
    let closure = closure_at(&s, new.clone());
    let policy = RetryPolicy::new(2).expect("policy");
    let retry = stale.retry(policy, &closure, who(BUILDER)).expect("retry");
    let report = match prepare(&s.repo.dir(), &s.repo.scratch(), &closure) {
        Err(continuum_worktree::Error::Conflict { change, path, .. }) => {
            Report::Conflicted(vec![Conflict { change, path }])
        }
        other => panic!("expected a conflict, got {other:?}"),
    };
    let conflicted = retry.finish(&new, report).expect("finish");
    applications
        .record(&mut s.journal, &conflicted)
        .expect("record");

    let seen = live::observe(&s.journal, Config::default()).expect("observe");
    let mut outcomes: Vec<String> = observed(&seen, LiveMetric::ApplicationOutcome)
        .iter()
        .map(|v| format!("{v:?}"))
        .collect();
    outcomes.sort();
    assert_eq!(outcomes, ["Class(\"conflicted\")", "Class(\"stale_base\")"]);
    assert!(seen.rejected.is_empty());
}

#[test]
fn a_lost_reply_is_recovered_from_the_remote_without_resending() {
    let mut s = Slice::new(2);
    let (_, build) = s.publish(&[("tool/src/lib.rs", TOOL_EIGHT)]);
    let (_, test) = s.publish(&[("tool/tests/tool.rs", TOOL_TEST)]);
    let v = s.define(FEATURE, &[&build, &test], &["test:tool"]);
    let plan = s.plan(&[(FEATURE, v)]);
    let feature = s.validation(&plan.proposals[0], BUILDER);
    let job = s.submit(&feature, "card-feature");
    s.settle(&[job]);
    let evidence = s
        .evidence()
        .reusable(&s.journal, &feature.inputs)
        .expect("store")
        .expect("passing evidence");
    let target = s.target(&feature);
    let grant = s.issue(&target, BUILDER);
    s.approve(REVIEWER, &grant, &evidence).expect("approve");
    let (op, permit) = s
        .prepare(BUILDER, target, grant, &feature, Some(&evidence))
        .expect("prepare");

    // The update lands; the reply is lost.
    let mut lossy = s.wire(true);
    let phase = s
        .promote(BUILDER, &permit, &mut lossy, &op)
        .expect("promote");
    assert!(matches!(phase, Phase::OutcomeUnknown { .. }), "{phase:?}");
    assert_eq!(lossy.sent, 1);

    // Restart, then recover from the remote alone.
    s.restart();
    let mut wire = s.wire(false);
    let mut objects = continuum_git::GitCli::open(&s.repo.dir()).expect("open");
    let recovered = s
        .promotions
        .recover(&mut s.journal, &mut wire, &mut objects)
        .expect("recover");
    assert_eq!(recovered.len(), 1);
    assert_eq!(
        recovered[0].disposition,
        Disposition::Settled(Phase::Confirmed)
    );
    assert_eq!(wire.sent, 0, "recovery reads, never resends");
    assert_eq!(s.remote_main(), feature.candidate);
    s.integrated(&job, &op);
    assert!(matches!(
        s.coordinator().job(&job).expect("job").phase,
        JobPhase::Integrated { .. }
    ));
}

/// Dependents wait for their prerequisites, run after a pass and are blocked
/// by a failure, and a restarted pool restores ended prerequisites from the
/// journal instead of running them again.
#[test]
fn prerequisites_gate_dependents_across_restart() {
    let mut s = Slice::new(2);
    let (_, build) = s.publish(&[("tool/src/lib.rs", TOOL_EIGHT)]);
    let (_, test) = s.publish(&[("tool/tests/tool.rs", TOOL_TEST)]);
    // Nine with the test that pins eight: fails `test:tool`.
    let (_, broken) = s.publish(&[
        ("tool/src/lib.rs", TOOL_NINE),
        ("tool/tests/tool.rs", TOOL_TEST),
    ]);
    let (_, kernel) = s.publish(&[("kernel/src/lib.rs", "pub fn value() -> u32 {\n    2\n}\n")]);
    let (_, app) = s.publish(&[(
        "app/src/lib.rs",
        "pub fn app() -> u32 {\n    kernel::value() + 2\n}\n",
    )]);
    let (_, other) = s.publish(&[("kernel/src/lib.rs", "pub fn value() -> u32 {\n    3\n}\n")]);
    let txs = [
        ("T-a", s.define("T-a", &[&build, &test], &["test:tool"])),
        ("T-b", s.define("T-b", &[&broken], &["test:tool"])),
        ("T-d1", s.define("T-d1", &[&kernel], &[])),
        ("T-d2", s.define("T-d2", &[&app], &[])),
        ("T-d3", s.define("T-d3", &[&other], &[])),
    ];
    let plan = s.plan(&txs);
    let validation = |tx: &str| {
        let proposal = plan
            .proposals
            .iter()
            .find(|p| {
                p.group
                    .pins()
                    .iter()
                    .any(|pin| pin.transaction.as_str() == tx)
            })
            .expect("proposal");
        s.validation(proposal, BUILDER)
    };
    let (va, vb, v1, v2, v3) = (
        validation("T-a"),
        validation("T-b"),
        validation("T-d1"),
        validation("T-d2"),
        validation("T-d3"),
    );

    // Before the restart: D1 waits for A, then runs.
    let a = s.submit(&va, "card-a");
    let b = s.submit(&vb, "card-b");
    let d1 = s.submit_after(&v1, "card-d1", &[a]);
    s.settle(&[a, b, d1]);
    assert!(matches!(s.job_phase(&a), JobPhase::Verified { .. }));
    assert_eq!(s.job_phase(&b), JobPhase::Failed);
    assert!(matches!(s.job_phase(&d1), JobPhase::Verified { .. }));
    let log = s.admissions();
    let at = |job, pick: fn(&Scheduled) -> bool| {
        log.iter()
            .position(|r| r.job == job && pick(&r.scheduled))
            .expect("record")
    };
    let a_passed = at(a, |e| matches!(e, Scheduled::Released(Ending::Passed)));
    let d1_admitted = at(d1, |e| matches!(e, Scheduled::Admitted { .. }));
    assert!(
        a_passed < d1_admitted,
        "the dependent waited for its prerequisite"
    );
    let before = log.len();

    // After the restart: resubmitted prerequisites keep their outcome.
    s.restart();
    assert_eq!(s.submit(&va, "card-a"), a);
    assert_eq!(s.submit(&vb, "card-b"), b);
    let d2 = s.submit_after(&v2, "card-d2", &[b]);
    let d3 = s.submit_after(&v3, "card-d3", &[a]);
    s.settle(&[d2, d3]);
    assert_eq!(
        s.job_phase(&d2),
        JobPhase::Cancelled,
        "blocked by the failure"
    );
    assert!(matches!(s.job_phase(&d3), JobPhase::Verified { .. }));
    let after = &s.admissions()[before..];
    assert!(
        after
            .iter()
            .any(|r| r.job == d2 && r.scheduled == Scheduled::Blocked { prerequisite: b })
    );
    assert!(
        after.iter().all(|r| r.job != a && r.job != b),
        "ended prerequisites are neither admitted nor released again"
    );
    let mut store = s.evidence();
    for v in [&va, &vb] {
        let runs = store.recorded(&s.journal, &v.inputs.key()).expect("store");
        assert_eq!(runs, 1, "a prerequisite never runs twice");
    }
}
