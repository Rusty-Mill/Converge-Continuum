//! One invariant set, run through every publication route: direct store writes
//! and the keyed Change API. Faults are injected the way they occur on disk:
//! damaged object bytes, interrupted writers and racing processes.

mod support;

use continuum_api::{
    ApiError, Bound, ChangeApi, Command as ApiCommand, CommandLog, IdempotencyKey,
};
use continuum_kernel::{ChangeId, PublishedChange};
use continuum_store::{ChangeStore, Publication};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{Arc, Barrier},
    thread,
    time::{Duration, Instant},
};
use support::{
    Publisher, ROUTES, Rejection, Route, Scratch, chain, draft, id_of, raw_log, raw_store,
    route_key,
};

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

        // Parents are checked before dependencies.
        assert_eq!(
            publisher.publish(&child),
            Err(Rejection::Missing(parent_id.clone())),
            "{route:?}"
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
        let created = shared
            .iter()
            .filter(|p| **p == Publication::Created)
            .count();
        assert_eq!(created, 1, "{route:?}: {shared:?}");
        let report = raw_store(&root).scan().expect("scan");
        assert!(report.is_clean(), "{report:?}");
        assert_eq!(report.verified.len(), WRITERS as usize + 1);
    }
}

#[test]
fn every_damaged_key_record_is_rejected_and_never_repaired() {
    let scratch = Scratch::new("log-damage");
    let publisher = Publisher::open(Route::Api, scratch.path());
    let d = draft(1, &[], &[]);
    let other = draft(2, &[], &[]);
    publisher.publish(&d).expect("publish");
    publisher.publish(&other).expect("publish");
    let log = raw_log(scratch.path());
    let path = log.record_path(&route_key(&id_of(&d)));
    let good = fs::read(&path).expect("record");
    // Another key's valid record stands in for "valid bytes, wrong identity".
    let foreign = fs::read(log.record_path(&route_key(&id_of(&other)))).expect("record");
    let mut variants: Vec<Vec<u8>> = (0..good.len()).map(|n| good[..n].to_vec()).collect();
    for at in 0..good.len() {
        let mut flipped = good.clone();
        flipped[at] ^= 0x01;
        variants.push(flipped);
    }
    variants.push([good.as_slice(), b"\0"].concat());
    variants.push(foreign);
    for (n, bytes) in variants.into_iter().enumerate() {
        fs::write(&path, &bytes).expect("damage");
        assert_eq!(
            publisher.publish(&d),
            Err(Rejection::LogCorrupt),
            "variant {n}"
        );
        assert_eq!(fs::read(&path).expect("record"), bytes, "variant {n}");
    }
    fs::write(&path, &good).expect("restore");
    assert_eq!(publisher.publish(&d), Ok(Publication::AlreadyPresent));
}

/// A client-chosen key names one command: a different draft under it is refused
/// and stores nothing, while a draft differing only in annotations replays.
#[test]
fn client_keys_bind_exactly_one_change_across_restart() {
    let scratch = Scratch::new("client-key");
    let open = || ChangeApi::new(raw_store(scratch.path()), raw_log(scratch.path()));
    let key = IdempotencyKey::new("client:cmd-1").expect("key");
    let first = draft(1, &[], &[]);
    let second = draft(2, &[], &[]);
    let mut annotated = first.clone();
    annotated.annotations.note = "retried by a different agent".into();

    let receipt = open().publish(&key, &first).expect("publish");
    assert_eq!(
        (receipt.command, receipt.publication),
        (ApiCommand::Accepted, Publication::Created)
    );
    for api in [open(), open()] {
        assert!(matches!(
            api.publish(&key, &second),
            Err(ApiError::KeyConflict { ref bound, .. }) if *bound == id_of(&first)
        ));
        let replay = api.publish(&key, &annotated).expect("replay");
        assert_eq!(
            (replay.id, replay.command, replay.publication),
            (
                id_of(&first),
                ApiCommand::Replayed,
                Publication::AlreadyPresent
            )
        );
    }
    assert_eq!(
        raw_store(scratch.path()).get(&id_of(&second)).expect("get"),
        None
    );
}

/// Every intermediate on-disk state a crashed writer can leave, built exactly,
/// on every route: a restart must ignore leftovers, refuse damage, and finish.
#[test]
fn every_crash_state_is_recovered_or_refused_after_restart() {
    for route in ROUTES {
        let scratch = Scratch::new("crash-states");
        let root = scratch.path();
        drop(Publisher::open(route, root)); // lay out store (and log)
        let store = raw_store(root);
        let tmp = store.root().join("tmp");
        let [partial, unlinked, leftover, bound, torn] =
            [1, 2, 3, 4, 5].map(|seed| draft(seed, &[], &[]));
        let bytes = |d: &continuum_kernel::WorkingChange| {
            d.publish().expect("publish").canonical_bytes().to_vec()
        };

        // Crash while staging: a partial staging file.
        fs::write(tmp.join("partial.tmp"), &bytes(&partial)[..7]).expect("stage");
        // Crash after staging, before linking: complete bytes, never linked.
        fs::write(tmp.join("unlinked.tmp"), bytes(&unlinked)).expect("stage");
        // Crash after linking, before removing the staging file.
        store
            .publish(&leftover.publish().expect("publish"))
            .expect("link");
        fs::write(tmp.join("leftover.tmp"), bytes(&leftover)).expect("stage");
        // API crash after binding the key, before the store write.
        if route == Route::Api {
            let id = id_of(&bound);
            assert_eq!(
                raw_log(root).bind(&route_key(&id), &id).expect("bind"),
                Bound::New
            );
        }
        // A torn object under its final name, as a non-atomic writer would leave.
        let torn_id = id_of(&torn);
        let torn_path = store.object_path(&torn_id);
        fs::create_dir_all(torn_path.parent().expect("fan")).expect("fan dir");
        fs::write(&torn_path, &bytes(&torn)[..20]).expect("tear");

        let publisher = Publisher::open(route, root);
        let report = store.scan().expect("scan");
        assert_eq!(report.verified, vec![id_of(&leftover)], "{route:?}");
        assert_eq!(report.corrupt.len(), 1, "{route:?}");
        assert_eq!(report.pending_staging.len(), 3, "{route:?}");
        for d in [&partial, &unlinked, &bound] {
            assert_eq!(
                publisher.get(&id_of(d)),
                Ok(None),
                "{route:?}: leftovers stay invisible"
            );
            assert_eq!(publisher.publish(d), Ok(Publication::Created), "{route:?}");
        }
        assert_eq!(
            publisher.publish(&leftover),
            Ok(Publication::AlreadyPresent)
        );
        assert_eq!(
            publisher.publish(&torn),
            Err(Rejection::Corrupt(torn_id.clone()))
        );
        assert_eq!(
            fs::read(&torn_path).expect("torn"),
            &bytes(&torn)[..20],
            "no repair"
        );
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
/// Identities every racing worker publishes, so each race has many collisions.
const SHARED: u32 = 16;
/// Bound on every wait, so a stuck worker fails the run instead of hanging CI.
const DEADLINE: Duration = Duration::from_secs(60);

fn wait_until(what: &str, ready: impl Fn() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(start.elapsed() < DEADLINE, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn worker() {
    let Ok(mode) = env::var(MODE) else {
        return;
    };
    let route = Route::parse(&env::var(ROUTE).expect("route")).expect("known route");
    let root = PathBuf::from(env::var(ROOT).expect("root"));
    let seed: u32 = env::var(SEED).expect("seed").parse().expect("seed");
    match mode.as_str() {
        "race" => {
            let publisher = Publisher::open(route, &root);
            fs::write(root.join(format!("ready-{seed}")), b"").expect("ready");
            wait_until("go", || root.join("go").exists());
            for n in 0..SHARED {
                let outcome = publisher.publish(&draft(n, &[], &[])).expect("shared");
                println!("outcome={n}:{outcome:?}");
            }
            let own = publisher.publish(&draft(seed, &[], &[])).expect("own");
            assert_eq!(own, Publication::Created);
        }
        "chain" => {
            let publisher = Publisher::open(route, &root);
            for (n, d) in chain(CHAIN_LEN).iter().enumerate() {
                publisher.publish(d).expect("chain");
                println!("published={n}");
            }
        }
        other => panic!("unknown worker mode {other}"),
    }
}

/// A worker process that is killed and reaped if the parent stops caring about it,
/// including when the parent test panics.
struct Worker(Option<Child>);

impl Worker {
    fn spawn(mode: &str, route: Route, root: &Path, seed: u32) -> Self {
        let child = Command::new(env::current_exe().expect("test binary"))
            .args(["--exact", "worker", "--nocapture", "--test-threads=1"])
            .env(MODE, mode)
            .env(ROUTE, route.name())
            .env(ROOT, root)
            .env(SEED, seed.to_string())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn worker");
        Self(Some(child))
    }

    fn child(&mut self) -> &mut Child {
        self.0.as_mut().expect("live worker")
    }

    fn finish(mut self) -> Output {
        self.0
            .take()
            .expect("live worker")
            .wait_with_output()
            .expect("worker")
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            // Fails only if the worker already exited; reaping is all that is left.
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn concurrent_processes_publish_each_identity_exactly_once() {
    const WORKERS: u32 = 4;
    for route in ROUTES {
        let scratch = Scratch::new("processes");
        let root = scratch.path();
        drop(Publisher::open(route, root)); // lay out the store before the race
        let seeds: Vec<u32> = (0..WORKERS).map(|n| 100 + n).collect();
        let workers: Vec<Worker> = seeds
            .iter()
            .map(|s| Worker::spawn("race", route, root, *s))
            .collect();
        // A real barrier: every worker has opened its route and is polling.
        wait_until("workers ready", || {
            seeds
                .iter()
                .all(|s| root.join(format!("ready-{s}")).exists())
        });
        fs::write(root.join("go"), b"").expect("start");
        let mut created: BTreeMap<String, usize> = BTreeMap::new();
        for worker in workers {
            let output = worker.finish();
            assert!(output.status.success(), "{route:?} worker failed");
            let text = String::from_utf8(output.stdout).expect("utf-8");
            for line in text.lines() {
                // The harness may print its own text ahead of ours on the same line.
                let Some((_, outcome)) = line.split_once("outcome=") else {
                    continue;
                };
                let (n, result) = outcome.split_once(':').expect("outcome");
                *created.entry(n.to_owned()).or_default() += usize::from(result == "Created");
            }
        }
        assert_eq!(
            created.len(),
            SHARED as usize,
            "{route:?}: every identity reported"
        );
        assert!(created.values().all(|c| *c == 1), "{route:?}: {created:?}");
        let report = raw_store(root).scan().expect("scan");
        assert!(report.is_clean(), "{report:?}");
        assert_eq!(report.verified.len(), (SHARED + WORKERS) as usize);
    }
}

/// Run a chain worker and kill it `jitter` after it has reported `seen`
/// publications, so successive kills land at different points of a publish.
fn kill_chain_worker(route: Route, root: &Path, seen: usize, jitter: Duration) {
    let mut worker = Worker::spawn("chain", route, root, 0);
    // Keep the pipe open until the kill, so the worker dies mid-publish rather
    // than at a failed print between publishes.
    let mut lines = BufReader::new(worker.child().stdout.take().expect("stdout")).lines();
    let mut count = 0;
    while count < seen {
        let Some(line) = lines.next() else { break };
        if line.expect("line").contains("published=") {
            count += 1;
        }
    }
    let start = Instant::now();
    while start.elapsed() < jitter {
        std::hint::spin_loop();
    }
    drop(worker); // kill and reap
    drop(lines);
    assert_eq!(count, seen, "{route:?}: worker stopped early");
}

/// Kill writers repeatedly on one store, at varying points: after every crash the
/// store must hold a verifiable, reference-closed prefix of the chain, each
/// restarted writer must resume over it, and a final replay must complete it.
/// Exact crash states are covered deterministically above; this checks that real
/// kills produce nothing outside them.
#[test]
fn killed_writers_leave_a_verifiable_prefix_and_replay_completes() {
    const ROUNDS: usize = 8;
    const STEP: usize = 20;
    for route in ROUTES {
        let scratch = Scratch::new("killed");
        let root = scratch.path();
        let mut stored = 0;
        for round in 1..=ROUNDS {
            // Each worker re-reports the prefix already stored, then extends it.
            let jitter = Duration::from_micros(150 * (round as u64 - 1));
            kill_chain_worker(route, root, round * STEP, jitter);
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
