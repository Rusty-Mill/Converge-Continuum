//! Recorded evidence, exact reuse and in-flight coalescing over a real journal.
mod common;

use common::*;
use continuum_application::Application;
use continuum_group::{GroupId, Pin, Provenance};
use continuum_journal::{
    ArtifactId, Command, CommandKey, Cursor, EventKind, ExpectedVersion, Journal, NewEvent,
    Outcome, RecordedEvent, StreamId,
};
use continuum_ports::{TransactionId, Version};
use continuum_transaction::ManifestDigest;
use continuum_validation::{
    Coalescer, EVIDENCE_KIND, EVIDENCE_SCHEMA, Error, Evidence, EvidenceStore, Field, FsArtifacts,
    Inputs, Lock, ObtainError, Obtained, Policy, Refusal, Requirements, Scope, Status, StoreError,
    Toolchain, Turn, Unmeasured, Usage, gate, obtain, run,
};
use continuum_worktree::CandidateWorktree;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Barrier, Mutex};
use std::time::Duration;

/// One validated group candidate, its journal and its evidence store.
struct Bench {
    fx: Fixture,
    worktree: CandidateWorktree,
    application: Application,
    logs: FsArtifacts,
    inputs: Inputs,
    root: PathBuf,
}

impl Bench {
    fn new() -> Self {
        let fx = Fixture::new();
        let closure = fx.group();
        let worktree = fx.prepare(&closure);
        let application = applied(&closure, &worktree, "agent:a");
        let logs = fx.artifacts();
        let inputs = bind(&application, &worktree, requirements(standard()));
        let root = fx.repo.root.join("journal");
        Self {
            fx,
            worktree,
            application,
            logs,
            inputs,
            root,
        }
    }

    fn open(&self) -> (Journal, EvidenceStore) {
        let (journal, _) = Journal::open(&self.root).expect("journal");
        let store = EvidenceStore::load(&journal).expect("store");
        (journal, store)
    }

    fn run(&self, inputs: &Inputs) -> Evidence {
        validate(&self.worktree, inputs, &self.logs)
    }

    fn with(&self, change: impl FnOnce(&mut Requirements)) -> Inputs {
        let mut req = requirements(standard());
        change(&mut req);
        bind(&self.application, &self.worktree, req)
    }
}

fn artifact_path(root: &Path, id: &ArtifactId) -> PathBuf {
    let hex: String = id.0.iter().map(|b| format!("{b:02x}")).collect();
    root.join("artifacts/sha256")
        .join(&hex[..2])
        .join(&hex[2..])
}

#[test]
fn reuses_passing_evidence_for_exactly_equal_inputs_across_a_restart() {
    let bench = Bench::new();
    let evidence = bench.run(&bench.inputs);
    assert!(evidence.passed());
    {
        let (mut journal, mut store) = bench.open();
        assert_eq!(store.reusable(&journal, &bench.inputs).expect("read"), None);
        let receipt = store
            .record(&mut journal, &bench.logs, &evidence)
            .expect("record");
        assert_eq!(receipt.outcome, Outcome::Committed);
    }
    // A restart: only the journal remains.
    let (journal, mut store) = bench.open();
    let again = bind(
        &bench.application,
        &bench.worktree,
        requirements(standard()),
    );
    let reused = store
        .reusable(&journal, &again)
        .expect("read")
        .expect("reusable");
    assert_eq!(reused, evidence, "results, digests, provenance and times");
    assert!(reused.runner().starts_with("continuum-validation "));
    assert!(reused.started_ms() <= reused.finished_ms());
    // The gate reads the logs back from the journal's artifacts.
    let logs = store.logs(&journal);
    assert_eq!(
        gate(&again, Some(&reused), &logs).map(|r| r.key),
        Ok(again.key())
    );
    assert_eq!(journal.verify().expect("verify").missing, Vec::new());
}

/// Every input that has more than one value today, changed on its own.
#[test]
fn never_reuses_across_any_changed_input() {
    let bench = Bench::new();
    let (mut journal, mut store) = bench.open();
    let evidence = bench.run(&bench.inputs);
    store
        .record(&mut journal, &bench.logs, &evidence)
        .expect("record");

    let lock = |bytes: &[u8]| Lock::of("Cargo.lock", bytes).expect("lock");
    let fx = &bench.fx;
    let single = fx.closure(&fx.main, &[&fx.a]);
    let single_tree = fx.prepare(&single);
    let single_app = applied(&single, &single_tree, "agent:a");
    let tool = |v: &str| Toolchain::new(sh("clippy", &format!("echo {v}")), v).expect("tool");
    let group = provenance(&bench.inputs, &bench.fx, 1);
    let cases: Vec<(&str, Field, Inputs)> = vec![
        (
            "application",
            Field::Application,
            bind(
                &applied(&fx.group(), &bench.worktree, "agent:other"),
                &bench.worktree,
                requirements(standard()),
            ),
        ),
        (
            "candidate",
            Field::Application,
            bind(&single_app, &single_tree, requirements(standard())),
        ),
        (
            "group",
            Field::Group,
            bench.inputs.clone().in_group(&group).expect("group"),
        ),
        (
            "lock",
            Field::Lock,
            Inputs::bind(
                &bench.application,
                bench.worktree.candidate(),
                lock(b"# lock v2\n"),
                requirements(standard()),
            )
            .expect("bind"),
        ),
        (
            "toolchain",
            Field::Toolchain,
            bench.with(|r| {
                r.toolchain = Toolchain::new(sh("probe", "echo tool 2.0"), "tool 2.0").expect("t")
            }),
        ),
        (
            "analyzer version",
            Field::Tools,
            bench.with(|r| r.tools = vec![tool("clippy 1")]),
        ),
        (
            "environment",
            Field::Environment,
            bench.with(|r| r.environment[1].1 = "debug".into()),
        ),
        (
            "policy",
            Field::Policy,
            bench.with(|r| r.policy = Policy::new("default", "2").expect("policy")),
        ),
        (
            "build flag",
            Field::Checks,
            bench.with(|r| r.checks[0] = sh("build", "grep -q a1 a.txt && echo built --release")),
        ),
        (
            "command timeout",
            Field::Checks,
            bench.with(|r| {
                r.checks[1] = continuum_validation::Check::new(
                    "combined",
                    &["sh", "-c", "grep -q a1 a.txt && grep -q b1 b.txt"],
                    11 * SECOND,
                )
                .expect("check")
            }),
        ),
        (
            "test added",
            Field::Checks,
            bench.with(|r| r.checks.push(sh("lint", "true"))),
        ),
        (
            "log limit",
            Field::LogLimit,
            bench.with(|r| r.max_log_bytes = 8192),
        ),
    ];
    for (name, field, other) in cases {
        assert_eq!(bench.inputs.differs(&other), Some(field), "{name}");
        assert_ne!(other.key(), bench.inputs.key(), "{name} not in the key");
        assert_eq!(
            store.reusable(&journal, &other).expect("read"),
            None,
            "{name}"
        );
        assert_eq!(
            store.recorded(&journal, &other.key()).expect("n"),
            0,
            "{name}"
        );
        assert_eq!(other.scope(), Scope::Full, "the only scope today");
    }
    // A second tool version differs from the first.
    let one = bench.with(|r| r.tools = vec![tool("clippy 1")]);
    let two = bench.with(|r| r.tools = vec![tool("clippy 2")]);
    assert_eq!(one.differs(&two), Some(Field::Tools));
    // Another group version is another group.
    let other_group = bench
        .inputs
        .clone()
        .in_group(&provenance(&bench.inputs, fx, 2));
    assert_ne!(
        other_group.expect("group").key(),
        bench.inputs.clone().in_group(&group).expect("group").key()
    );
    assert!(
        store
            .reusable(&journal, &bench.inputs)
            .expect("read")
            .is_some()
    );
}

/// A provenance for the bench candidate whose single pin is at `version`.
fn provenance(inputs: &Inputs, fx: &Fixture, version: u64) -> Provenance {
    let pin = Pin {
        transaction: TransactionId::new("tx-1").expect("tx"),
        version: Version::new(version).expect("version"),
        manifest: ManifestDigest([version as u8; 32]),
    };
    let closure = fx.group();
    Provenance {
        group: GroupId([version as u8; 32]),
        closure: closure.id().clone(),
        applied: inputs
            .members()
            .iter()
            .map(|c| (c.clone(), pin.clone()))
            .collect(),
    }
}

#[test]
fn a_group_binds_only_its_own_closure_and_members() {
    let bench = Bench::new();
    let good = provenance(&bench.inputs, &bench.fx, 1);
    let bound = bench.inputs.clone().in_group(&good).expect("group");
    assert_eq!(bound.group(), Some(&good.group));
    assert!(matches!(
        bound.clone().in_group(&good),
        Err(Error::Invalid(_))
    ));

    let mut reversed = good.clone();
    reversed.applied.reverse();
    assert!(matches!(
        bench.inputs.clone().in_group(&reversed),
        Err(Error::Mismatch(Field::Members))
    ));
    let fx = &bench.fx;
    let mut other = good.clone();
    other.closure = fx.closure(&fx.main, &[&fx.a]).id().clone();
    assert!(matches!(
        bench.inputs.clone().in_group(&other),
        Err(Error::Mismatch(Field::Closure))
    ));
}

#[test]
fn a_tool_whose_version_differs_runs_nothing() {
    let bench = Bench::new();
    let inputs = bench.with(|r| {
        r.tools = vec![Toolchain::new(sh("clippy", "echo clippy 2"), "clippy 1").expect("tool")]
    });
    let ran = run(
        &bench.worktree,
        &inputs,
        &bench.logs,
        &AtomicBool::new(false),
    );
    assert!(matches!(ran, Err(Error::Mismatch(Field::Tools))));
    let pinned = bench.with(|r| {
        r.tools = vec![Toolchain::new(sh("clippy", "echo clippy 1"), "clippy 1").expect("tool")]
    });
    assert!(bench.run(&pinned).passed());
}

#[test]
fn failed_evidence_is_recorded_but_run_again() {
    let bench = Bench::new();
    let inputs = bench.with(|r| r.checks.push(sh("flaky", "echo no; exit 3")));
    let failed = bench.run(&inputs);
    assert_eq!(failed.results()[2].status, Status::Failed { code: Some(3) });
    let (mut journal, mut store) = bench.open();
    store
        .record(&mut journal, &bench.logs, &failed)
        .expect("record");
    assert_eq!(store.recorded(&journal, &inputs.key()).expect("n"), 1);
    assert_eq!(store.reusable(&journal, &inputs).expect("read"), None);
    let latest = store.latest(&journal, &inputs).expect("read");
    assert_eq!(latest.as_ref(), Some(&failed), "readable for reporting");
    let other = bench.with(|r| r.checks.push(sh("other", "true")));
    assert_eq!(store.latest(&journal, &other).expect("read"), None);
}

#[test]
fn affected_scope_is_bound_into_the_key() {
    let bench = Bench::new();
    let affected = bench.with(|r| r.scope = Scope::Affected { plan: [7; 32] });
    let other = bench.with(|r| r.scope = Scope::Affected { plan: [8; 32] });
    assert_eq!(affected.differs(&bench.inputs), Some(Field::Scope));
    assert_ne!(affected.key(), bench.inputs.key());
    assert_ne!(affected.key(), other.key());
}

#[test]
fn canceled_or_incomplete_runs_are_never_recorded() {
    let bench = Bench::new();
    // "slow" leaves a marker outside the worktree as it starts; cancel only
    // then, so the cancel lands during a check (a fixed delay races on Windows).
    let marker = bench.fx.repo.root.join("slow-started");
    let touch = format!("touch '{}'", marker.to_string_lossy().replace('\\', "/"));
    let inputs = bench.with(|r| {
        r.checks
            .insert(0, sh("slow", &format!("{touch} && sleep 30")));
    });
    let cancel = AtomicBool::new(false);
    let canceled = std::thread::scope(|s| {
        s.spawn(|| {
            let deadline = std::time::Instant::now() + 20 * SECOND;
            while !marker.exists() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            cancel.store(true, Ordering::SeqCst);
        });
        run(&bench.worktree, &inputs, &bench.logs, &cancel).expect("evidence")
    });
    assert_eq!(canceled.results()[0].status, Status::Canceled);
    let (mut journal, mut store) = bench.open();
    assert!(matches!(
        store.record(&mut journal, &bench.logs, &canceled),
        Err(StoreError::Incomplete)
    ));
    assert_eq!(store.recorded(&journal, &inputs.key()).expect("n"), 0);
    assert_eq!(journal.head().seq, 0, "nothing appended");
}

#[test]
fn no_record_exists_unless_every_log_is_durable_and_intact() {
    let bench = Bench::new();
    let evidence = bench.run(&bench.inputs);
    let (mut journal, mut store) = bench.open();
    let log = bench.logs.dir().join(format!(
        "sha256-{}",
        evidence.results()[1]
            .log
            .sha256
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    ));
    let original = std::fs::read(&log).expect("log");

    std::fs::write(&log, b"forged").expect("corrupt");
    assert!(matches!(
        store.record(&mut journal, &bench.logs, &evidence),
        Err(StoreError::LogCorrupt { check }) if check == "combined"
    ));
    std::fs::remove_file(&log).expect("remove");
    assert!(matches!(
        store.record(&mut journal, &bench.logs, &evidence),
        Err(StoreError::LogMissing { check }) if check == "combined"
    ));
    assert_eq!(journal.head().seq, 0, "no evidence event");
    assert_eq!(store.reusable(&journal, &bench.inputs).expect("read"), None);

    std::fs::write(&log, original).expect("restore");
    store
        .record(&mut journal, &bench.logs, &evidence)
        .expect("record");
    assert!(
        store
            .reusable(&journal, &bench.inputs)
            .expect("read")
            .is_some()
    );
}

#[test]
fn missing_or_corrupt_recorded_logs_are_not_reused() {
    let bench = Bench::new();
    let evidence = bench.run(&bench.inputs);
    let (mut journal, mut store) = bench.open();
    store
        .record(&mut journal, &bench.logs, &evidence)
        .expect("record");
    let ids: Vec<ArtifactId> = evidence
        .results()
        .iter()
        .map(|r| {
            let bytes = std::fs::read(bench.logs.dir().join(format!(
                "sha256-{}",
                r.log.sha256.iter().map(|b| format!("{b:02x}")).collect::<String>()
            )))
            .expect("log");
            ArtifactId::of(&bytes)
        })
        .collect();
    let path = artifact_path(&bench.root, &ids[0]);
    let original = std::fs::read(&path).expect("artifact");

    std::fs::write(&path, b"forged").expect("corrupt");
    assert_eq!(store.reusable(&journal, &bench.inputs).expect("read"), None);
    assert!(matches!(
        gate(&bench.inputs, Some(&evidence), &store.logs(&journal)),
        Err(Refusal::LogCorrupt { .. })
    ));

    std::fs::remove_file(&path).expect("remove");
    assert_eq!(store.reusable(&journal, &bench.inputs).expect("read"), None);
    assert!(matches!(
        gate(&bench.inputs, Some(&evidence), &store.logs(&journal)),
        Err(Refusal::LogMissing { .. })
    ));

    std::fs::write(&path, original).expect("restore");
    assert!(
        store
            .reusable(&journal, &bench.inputs)
            .expect("read")
            .is_some()
    );
}

#[test]
fn recording_the_same_evidence_twice_writes_it_once() {
    let bench = Bench::new();
    let evidence = bench.run(&bench.inputs);
    let (mut journal, mut store) = bench.open();
    let first = store
        .record(&mut journal, &bench.logs, &evidence)
        .expect("record");
    let second = store
        .record(&mut journal, &bench.logs, &evidence)
        .expect("record");
    assert_eq!(second.outcome, Outcome::Replayed);
    assert_eq!(second.first_seq, first.first_seq);
    assert_eq!(store.recorded(&journal, &bench.inputs.key()).expect("n"), 1);
    assert_eq!(store.rejected(), &[] as &[u64]);
}

#[test]
fn equivalent_requests_in_flight_share_one_run() {
    let bench = Bench::new();
    let (journal, store) = bench.open();
    let (journal, store) = (Mutex::new(journal), Mutex::new(store));
    let coalescer = Coalescer::new();
    let runs = AtomicUsize::new(0);
    const N: usize = 6;
    let barrier = Barrier::new(N);
    let outcomes: Vec<Obtained> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..N)
            .map(|_| {
                s.spawn(|| {
                    barrier.wait();
                    obtain(
                        &coalescer,
                        &journal,
                        &store,
                        &bench.logs,
                        &bench.inputs,
                        || {
                            runs.fetch_add(1, Ordering::SeqCst);
                            // Long enough for every request to arrive while in flight.
                            std::thread::sleep(Duration::from_millis(300));
                            Ok(bench.run(&bench.inputs))
                        },
                    )
                    .expect("obtain")
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("join"))
            .collect()
    });
    assert_eq!(runs.load(Ordering::SeqCst), 1, "one run for {N} requests");
    let ran = outcomes
        .iter()
        .filter(|o| matches!(o, Obtained::Ran(_)))
        .count();
    assert_eq!(ran, 1);
    let first = outcomes[0].evidence();
    assert!(outcomes.iter().all(|o| o.evidence() == first));
    assert_eq!(coalescer.in_flight(), 0);

    // Later requests reuse the record; other inputs run on their own.
    let later = obtain(
        &coalescer,
        &journal,
        &store,
        &bench.logs,
        &bench.inputs,
        || panic!("must reuse"),
    )
    .expect("obtain");
    assert!(matches!(later, Obtained::Reused(_)));
    let other = bench.with(|r| r.policy = Policy::new("default", "2").expect("policy"));
    let fresh = obtain(&coalescer, &journal, &store, &bench.logs, &other, || {
        Ok(bench.run(&other))
    })
    .expect("obtain");
    assert!(matches!(fresh, Obtained::Ran(_)));
}

#[test]
fn a_failed_leader_gives_waiters_nothing_and_they_run_again() {
    let bench = Bench::new();
    let coalescer = Coalescer::new();
    let key = bench.inputs.key();
    let Turn::Lead(lead) = coalescer.join(&key) else {
        panic!("first caller leads");
    };
    let Turn::Follow(follow) = coalescer.join(&key) else {
        panic!("second caller follows");
    };
    let waiter = std::thread::spawn(move || follow.wait());
    std::thread::sleep(Duration::from_millis(50));
    drop(lead); // an error or a panic in the leader
    assert_eq!(waiter.join().expect("join"), None);
    assert!(matches!(coalescer.join(&key), Turn::Lead(_)));

    // Through obtain: a canceled leader records nothing; the waiter reruns.
    let (journal, store) = bench.open();
    let (journal, store) = (Mutex::new(journal), Mutex::new(store));
    let runs = AtomicUsize::new(0);
    let barrier = Barrier::new(2);
    let results: Vec<Result<Obtained, ObtainError>> = std::thread::scope(|s| {
        let first = s.spawn(|| {
            obtain(
                &coalescer,
                &journal,
                &store,
                &bench.logs,
                &bench.inputs,
                || {
                    runs.fetch_add(1, Ordering::SeqCst);
                    barrier.wait();
                    std::thread::sleep(Duration::from_millis(200));
                    Err(Error::Canceled)
                },
            )
        });
        barrier.wait();
        let second = s.spawn(|| {
            obtain(
                &coalescer,
                &journal,
                &store,
                &bench.logs,
                &bench.inputs,
                || {
                    runs.fetch_add(1, Ordering::SeqCst);
                    Ok(bench.run(&bench.inputs))
                },
            )
        });
        vec![first.join().expect("join"), second.join().expect("join")]
    });
    assert!(matches!(results[0], Err(ObtainError::Run(Error::Canceled))));
    assert!(matches!(results[1], Ok(Obtained::Ran(_))));
    assert_eq!(runs.load(Ordering::SeqCst), 2);
}

#[test]
fn a_run_for_other_inputs_is_refused_and_not_recorded() {
    let bench = Bench::new();
    let (journal, store) = bench.open();
    let (journal, store) = (Mutex::new(journal), Mutex::new(store));
    let other = bench.with(|r| r.policy = Policy::new("default", "2").expect("policy"));
    let result = obtain(
        &Coalescer::new(),
        &journal,
        &store,
        &bench.logs,
        &bench.inputs,
        || Ok(bench.run(&other)),
    );
    assert!(matches!(result, Err(ObtainError::Mismatch(Field::Policy))));
    assert_eq!(journal.lock().expect("journal").head().seq, 0);
}

/// The one evidence event in `journal`.
fn evidence_event(journal: &Journal) -> RecordedEvent {
    let mut found = Vec::new();
    journal
        .replay(Cursor::START, |e| {
            if e.kind.as_str() == EVIDENCE_KIND {
                found.push(e.clone());
            }
            Ok::<(), ()>(())
        })
        .expect("replay");
    assert_eq!(found.len(), 1);
    found.remove(0)
}

/// A schema 2 payload with every check's usage cut out: schema 1.
fn without_usage(payload: &[u8]) -> Vec<u8> {
    let be = |at: usize, n: usize| {
        payload[at..at + n]
            .iter()
            .fold(0usize, |v, b| v << 8 | usize::from(*b))
    };
    let mut at = 4 + be(0, 4); // inputs
    at += 2 + be(at, 2) + 16; // runner, started, finished
    let checks = be(at, 4);
    at += 4;
    let mut out = payload[..at].to_vec();
    for _ in 0..checks {
        let start = at;
        at += 2 + be(at, 2); // name
        assert_eq!(payload[at], 0, "passed");
        at += 1 + 32 + 8 + 8 + 32; // status, log, elapsed, artifact
        out.extend_from_slice(&payload[start..at]);
        at += 1; // peak kind
        for _ in 0..2 {
            at += if payload[at] == 0 { 9 } else { 1 };
        }
    }
    assert_eq!(at, payload.len());
    out
}

#[test]
fn evidence_recorded_before_usage_existed_is_still_reused() {
    let bench = Bench::new();
    let evidence = bench.run(&bench.inputs);
    let (mut journal, mut store) = bench.open();
    store
        .record(&mut journal, &bench.logs, &evidence)
        .expect("record");
    let event = evidence_event(&journal);
    assert_eq!(event.schema, EVIDENCE_SCHEMA);

    let (mut old, _) = Journal::open(bench.root.with_extension("old")).expect("journal");
    for id in &event.artifacts {
        let bytes = journal.artifacts().get(id).expect("read").expect("log");
        old.artifacts().put(&bytes).expect("put");
    }
    let payload = without_usage(&event.payload);
    // The current payload under the old schema number is not readable as either.
    for (key, payload) in [("v1", payload), ("mislabelled", event.payload.clone())] {
        old.append(Command {
            key: CommandKey::new(key).expect("key"),
            stream: StreamId::new(event.stream.as_str()).expect("stream"),
            expected: ExpectedVersion::Any,
            events: vec![NewEvent {
                kind: EventKind::new(EVIDENCE_KIND).expect("kind"),
                schema: 1,
                artifacts: event.artifacts.clone(),
                payload,
            }],
        })
        .expect("append");
    }
    let mut store = EvidenceStore::load(&old).expect("store");
    assert_eq!(store.rejected().len(), 1);
    let reused = store
        .reusable(&old, &bench.inputs)
        .expect("read")
        .expect("reusable");
    assert_eq!(reused.key(), evidence.key());
    for result in reused.results() {
        assert_eq!(result.usage, Usage::unmeasured(Unmeasured::NotRecorded));
    }
}
