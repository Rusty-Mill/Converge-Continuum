//! One invariant set, run through every publication route: direct store writes
//! and the keyed Change API. Faults are injected the way they occur on disk:
//! damaged object bytes, interrupted writers and racing processes.

mod support;

use continuum_kernel::{ChangeId, PublishedChange};
use continuum_store::Publication;
use std::{
    collections::BTreeSet,
    env, fs,
    io::{BufRead, BufReader},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{Arc, Barrier},
    thread,
    time::Duration,
};
use support::{Publisher, ROUTES, Rejection, Route, Scratch, chain, draft, id_of, raw_store};

#[test]
fn publish_is_exact_idempotent_and_survives_restart() {
    for route in ROUTES {
        let scratch = Scratch::new("exact");
        let d = draft(1, &[], &[]);
        let id = id_of(&d);
        let publisher = Publisher::open(route, scratch.path());
        assert_eq!(publisher.publish(&d), Ok(Publication::Created), "{route:?}");
        for _ in 0..3 {
            assert_eq!(publisher.publish(&d), Ok(Publication::AlreadyPresent));
        }
        let path = raw_store(scratch.path()).object_path(&id);
        let stored = fs::read(&path).expect("object");
        drop(publisher);

        let restarted = Publisher::open(route, scratch.path());
        let read = restarted.get(&id).expect("get").expect("present");
        assert_eq!(read.canonical_bytes(), stored.as_slice(), "{route:?}");
        assert_eq!(read, d.publish().expect("publish"));
        assert_eq!(restarted.publish(&d), Ok(Publication::AlreadyPresent));
        assert_eq!(fs::read(&path).expect("object"), stored, "never rewritten");
        assert!(raw_store(scratch.path()).scan().expect("scan").is_clean());
    }
}

#[test]
fn annotations_never_change_identity_or_stored_bytes() {
    for route in ROUTES {
        let scratch = Scratch::new("annotations");
        let publisher = Publisher::open(route, scratch.path());
        let plain = draft(1, &[], &[]);
        let mut annotated = plain.clone();
        annotated.annotations.labels = vec!["urgent".into(), "ui".into()];
        annotated.annotations.note = "reviewed by a human".into();
        annotated.annotations.observed_at = Some("2026-12-14T00:00:00Z".into());
        assert_eq!(id_of(&plain), id_of(&annotated));

        assert_eq!(publisher.publish(&plain), Ok(Publication::Created));
        let path = raw_store(scratch.path()).object_path(&id_of(&plain));
        let stored = fs::read(&path).expect("object");
        // On the API route this is a replay of the same keyed command, not a conflict.
        assert_eq!(
            publisher.publish(&annotated),
            Ok(Publication::AlreadyPresent),
            "{route:?}"
        );
        assert_eq!(fs::read(&path).expect("object"), stored);

        // An identity-bound field, by contrast, always yields a new identity.
        let mut moved = plain.clone();
        moved.provenance.work_items.push("mill:#899".into());
        assert_ne!(id_of(&moved), id_of(&plain));
        assert_eq!(publisher.publish(&moved), Ok(Publication::Created));
    }
}

#[test]
fn references_must_be_durable_before_dependents() {
    for route in ROUTES {
        let scratch = Scratch::new("references");
        let publisher = Publisher::open(route, scratch.path());
        let parent = draft(1, &[], &[]);
        let dep = draft(2, &[], &[]);
        let (parent_id, dep_id) = (id_of(&parent), id_of(&dep));
        let child = draft(3, &[&parent_id], &[&dep_id]);
        let child_id = id_of(&child);

        let missing = publisher.publish(&child);
        assert!(
            matches!(&missing, Err(Rejection::Missing(m)) if *m == parent_id || *m == dep_id),
            "{route:?}: {missing:?}"
        );
        assert_eq!(publisher.get(&child_id), Ok(None), "nothing stored");
        publisher.publish(&parent).expect("parent");
        assert_eq!(
            publisher.publish(&child),
            Err(Rejection::Missing(dep_id.clone()))
        );
        publisher.publish(&dep).expect("dep");
        // On the API route the earlier failures bound the key; retrying completes it.
        assert_eq!(publisher.publish(&child), Ok(Publication::Created));
        assert!(raw_store(scratch.path()).scan().expect("scan").is_clean());
    }
}

#[test]
fn corrupt_reference_blocks_dependents() {
    for route in ROUTES {
        let scratch = Scratch::new("corrupt-ref");
        let publisher = Publisher::open(route, scratch.path());
        let parent = draft(1, &[], &[]);
        let parent_id = id_of(&parent);
        publisher.publish(&parent).expect("parent");
        let path = raw_store(scratch.path()).object_path(&parent_id);
        let mut bytes = fs::read(&path).expect("object");
        bytes.truncate(bytes.len() / 2);
        fs::write(&path, &bytes).expect("damage");

        let child = draft(2, &[&parent_id], &[]);
        assert_eq!(
            publisher.publish(&child),
            Err(Rejection::Corrupt(parent_id.clone())),
            "{route:?}"
        );
        assert_eq!(publisher.get(&id_of(&child)), Ok(None));
        assert_eq!(fs::read(&path).expect("object"), bytes, "no repair");
    }
}

/// Every way stored bytes can be wrong: each strict prefix (a truncated write),
/// each single-bit flip, an extension, valid bytes of another change (mismatched
/// hash), and encodings that are not a schema-1 change at all.
fn damaged_variants(good: &[u8], other: &PublishedChange) -> Vec<Vec<u8>> {
    let mut out: Vec<Vec<u8>> = (0..good.len()).map(|n| good[..n].to_vec()).collect();
    for at in 0..good.len() {
        let mut flipped = good.to_vec();
        flipped[at] ^= 0x01;
        out.push(flipped);
    }
    let mut longer = good.to_vec();
    longer.push(0);
    out.push(longer);
    out.push(other.canonical_bytes().to_vec());
    out.push(b"not a change\n".to_vec());
    out.push(vec![0xff; good.len()]);
    out
}

#[test]
fn every_damaged_object_is_rejected_and_never_repaired() {
    for route in ROUTES {
        let scratch = Scratch::new("damage");
        let publisher = Publisher::open(route, scratch.path());
        let d = draft(1, &[], &[]);
        let id = id_of(&d);
        publisher.publish(&d).expect("publish");
        let store = raw_store(scratch.path());
        let path = store.object_path(&id);
        let good = fs::read(&path).expect("object");
        let other = draft(2, &[], &[]).publish().expect("publish");

        for (n, bytes) in damaged_variants(&good, &other).into_iter().enumerate() {
            fs::write(&path, &bytes).expect("damage");
            assert_eq!(
                publisher.get(&id),
                Err(Rejection::Corrupt(id.clone())),
                "{route:?} variant {n}"
            );
            assert_eq!(
                publisher.publish(&d),
                Err(Rejection::Corrupt(id.clone())),
                "{route:?} variant {n}"
            );
            assert_eq!(fs::read(&path).expect("object"), bytes, "variant {n}");
            assert_eq!(store.scan().expect("scan").corrupt.len(), 1);
        }
        // Restoring the exact bytes restores every read: verification is stateless.
        fs::write(&path, &good).expect("restore");
        assert_eq!(publisher.publish(&d), Ok(Publication::AlreadyPresent));
    }
}

#[test]
fn concurrent_threads_publish_each_identity_exactly_once() {
    const WRITERS: u32 = 8;
    for route in ROUTES {
        let scratch = Scratch::new("threads");
        let root = scratch.path().to_path_buf();
        let barrier = Arc::new(Barrier::new(WRITERS as usize));
        let handles: Vec<_> = (0..WRITERS)
            .map(|n| {
                let (root, barrier) = (root.clone(), barrier.clone());
                thread::spawn(move || {
                    barrier.wait();
                    let publisher = Publisher::open(route, &root);
                    let shared = publisher.publish(&draft(1, &[], &[])).expect("shared");
                    let own = publisher.publish(&draft(100 + n, &[], &[])).expect("own");
                    assert_eq!(own, Publication::Created);
                    shared
                })
            })
            .collect();
        let shared: Vec<Publication> = handles
            .into_iter()
            .map(|h| h.join().expect("writer"))
            .collect();
        assert_created_once(&shared, route);
        let report = raw_store(&root).scan().expect("scan");
        assert!(report.is_clean(), "{report:?}");
        assert_eq!(report.verified.len(), WRITERS as usize + 1);
    }
}

// --- Cross-process faults -------------------------------------------------------
//
// The parent re-runs this test binary as a worker: `worker` is a no-op unless the
// CC_WORKER_* variables are set, so it passes trivially in a normal run.

const MODE: &str = "CC_WORKER_MODE";
const ROUTE: &str = "CC_WORKER_ROUTE";
const ROOT: &str = "CC_WORKER_ROOT";
const SEED: &str = "CC_WORKER_SEED";
const CHAIN_LEN: u32 = 5_000;

#[test]
fn worker() {
    let Ok(mode) = env::var(MODE) else {
        return;
    };
    let route = Route::parse(&env::var(ROUTE).expect("route")).expect("known route");
    let root = env::var(ROOT).expect("root");
    let root = Path::new(&root);
    match mode.as_str() {
        "race" => {
            let seed: u32 = env::var(SEED).expect("seed").parse().expect("seed");
            while !root.join("go").exists() {
                thread::sleep(Duration::from_millis(1));
            }
            let publisher = Publisher::open(route, root);
            let shared = publisher.publish(&draft(1, &[], &[])).expect("shared");
            let own = publisher.publish(&draft(seed, &[], &[])).expect("own");
            println!("outcome={shared:?} own={own:?}");
        }
        "chain" => {
            let publisher = Publisher::open(route, root);
            for (n, d) in chain(CHAIN_LEN).iter().enumerate() {
                publisher.publish(d).expect("chain");
                println!("published={n}");
            }
        }
        other => panic!("unknown worker mode {other}"),
    }
}

fn spawn_worker(mode: &str, route: Route, root: &Path, seed: u32) -> Child {
    Command::new(env::current_exe().expect("test binary"))
        .args(["--exact", "worker", "--nocapture", "--test-threads=1"])
        .env(MODE, mode)
        .env(ROUTE, route.name())
        .env(ROOT, root)
        .env(SEED, seed.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn worker")
}

fn assert_created_once(outcomes: &[Publication], route: Route) {
    let created = outcomes
        .iter()
        .filter(|p| **p == Publication::Created)
        .count();
    assert_eq!(created, 1, "{route:?}: {outcomes:?}");
}

#[test]
fn concurrent_processes_publish_each_identity_exactly_once() {
    const WORKERS: u32 = 4;
    for route in ROUTES {
        let scratch = Scratch::new("processes");
        let root = scratch.path();
        let workers: Vec<Child> = (0..WORKERS)
            .map(|n| spawn_worker("race", route, root, 100 + n))
            .collect();
        fs::write(root.join("go"), b"").expect("start");
        let mut shared = Vec::new();
        for worker in workers {
            let output = worker.wait_with_output().expect("worker");
            assert!(output.status.success(), "{route:?} worker failed");
            let text = String::from_utf8(output.stdout).expect("utf-8");
            let line = text
                .lines()
                // The harness may print its own text ahead of ours on the same line.
                .find_map(|l| l.split_once("outcome=").map(|(_, rest)| rest))
                .expect("outcome line");
            assert!(line.ends_with("own=Created"), "{line}");
            shared.push(if line.starts_with("Created") {
                Publication::Created
            } else {
                Publication::AlreadyPresent
            });
        }
        assert_created_once(&shared, route);
        let report = raw_store(root).scan().expect("scan");
        assert!(report.is_clean(), "{report:?}");
        assert_eq!(report.verified.len(), WORKERS as usize + 1);
    }
}

/// Run a chain worker and kill it once it has reported `seen` publications, so it
/// dies wherever it happens to be inside the next one.
fn kill_chain_worker(route: Route, root: &Path, seen: usize) {
    let mut worker = spawn_worker("chain", route, root, 0);
    // Keep the pipe open until the kill, so the worker dies mid-publish rather
    // than at a failed print between publishes.
    let mut lines = BufReader::new(worker.stdout.take().expect("stdout")).lines();
    let mut count = 0;
    while count < seen {
        let Some(line) = lines.next() else { break };
        if line.expect("line").contains("published=") {
            count += 1;
        }
    }
    // `kill` fails only if the worker already exited, which would mean it
    // finished the whole chain; the caller's checks hold either way.
    let _ = worker.kill();
    worker.wait().expect("reap worker");
    drop(lines);
    assert_eq!(count, seen, "{route:?}: worker stopped early");
}

/// Kill writers repeatedly on one store: after every crash the store must hold a
/// verifiable, reference-closed prefix of the chain, each restarted writer must
/// resume over it, and a final publisher must complete the rest without rewriting.
#[test]
fn killed_writers_leave_a_verifiable_prefix_and_replay_completes() {
    const ROUNDS: usize = 4;
    const STEP: usize = 25;
    for route in ROUTES {
        let scratch = Scratch::new("killed");
        let root = scratch.path();
        let mut stored = 0;
        for round in 1..=ROUNDS {
            // Each worker re-reports the prefix already stored, then extends it.
            kill_chain_worker(route, root, round * STEP);
            let report = raw_store(root).scan().expect("scan");
            assert!(report.is_clean(), "{route:?} round {round}: {report:?}");
            stored = report.verified.len();
            assert!(
                stored >= round * STEP,
                "{route:?}: {stored} < {}",
                round * STEP
            );
            let expected: BTreeSet<ChangeId> = chain(stored as u32).iter().map(id_of).collect();
            let actual: BTreeSet<ChangeId> = report.verified.into_iter().collect();
            assert_eq!(
                actual, expected,
                "{route:?}: stored set is the chain prefix"
            );
        }

        let publisher = Publisher::open(route, root);
        for (n, d) in chain(stored as u32 + 3).iter().enumerate() {
            let want = if n < stored {
                Publication::AlreadyPresent
            } else {
                Publication::Created
            };
            assert_eq!(publisher.publish(d), Ok(want), "{route:?} #{n}");
        }
        assert!(raw_store(root).scan().expect("scan").is_clean());
    }
}
