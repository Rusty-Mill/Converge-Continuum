//! Measures how validations slow each other down on the local pool (Mill Board
//! #1933) and prints the raw samples as TSV.
//!
//! ```sh
//! cargo run --locked --release -p continuum-worker --example contention -- [rounds]
//! ```
//!
//! Each batch gives `n` workers one job each. A job's check waits until all `n`
//! checks are ready, then times a clean offline `cargo test --release` of
//! `continuum-scheduler` in its own target directory. Every round runs every
//! level and profile once, in an order that rotates by round, after one
//! discarded warm-up batch per profile. Run it on an otherwise idle host; needs `sh` and
//! GNU `date`. See `docs/contention-model-v1.md`.

#[path = "../../continuum-validation/tests/common/mod.rs"]
mod common;

use common::support::{Repo, put};
use common::{Fixture, applied, requirements};
use continuum_closure::Closure;
use continuum_coordinator::{Coordinator, Name, Phase, SystemClock};
use continuum_journal::Journal;
use continuum_validation::{Check, Inputs, Lock};
use continuum_worker::{
    Admission, Capabilities, Config, LocalWorker, Policy, Pool, Resources, Task, Worker, Workstream,
};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

const LEVELS: [u32; 5] = [1, 2, 3, 4, 8];
const DEFAULT_ROUNDS: u32 = 5;
const TIMEOUT: Duration = Duration::from_secs(300);
/// The crate has no dependencies, so its lock file is this.
const LOCK: &str =
    "version = 4\n\n[[package]]\nname = \"continuum-scheduler\"\nversion = \"0.1.0\"\n";

/// How many cores one validation asks for.
#[derive(Clone, Copy)]
enum Profile {
    /// One build job and one test thread: what the simulator's demand states.
    OneCore,
    /// Cargo's defaults: one build job and test thread per core.
    AllCores,
}

impl Profile {
    const ALL: [Profile; 2] = [Profile::OneCore, Profile::AllCores];

    fn name(self) -> &'static str {
        match self {
            Profile::OneCore => "one-core",
            Profile::AllCores => "all-cores",
        }
    }

    fn command(self) -> &'static str {
        match self {
            Profile::OneCore => {
                "cargo test --release --offline --locked -q -j1 -- --test-threads=1"
            }
            Profile::AllCores => "cargo test --release --offline --locked -q",
        }
    }
}

/// One batch: `level` validations of `profile` started together.
#[derive(Clone, Copy)]
struct Batch {
    profile: Profile,
    level: u32,
}

struct Bench {
    fx: Fixture,
    closure: Closure,
}

impl Bench {
    /// A repository holding the scheduler crate, and one change to it.
    fn new() -> Self {
        let mut fx = Fixture::new();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../continuum-scheduler");
        let mut files = vec![("Cargo.lock".to_owned(), LOCK.as_bytes().to_vec())];
        collect(&source, &source, &mut files);
        for (path, bytes) in &mut files {
            if path == "Cargo.toml" {
                bytes.extend_from_slice(b"\n[workspace]\n");
            }
        }
        let entries: Vec<_> = files.iter().map(|(p, b)| put("100644", p, b)).collect();
        fx.main = fx.repo.commit(None, &entries);
        fx.repo.set_main(&fx.main);
        let change = fx
            .repo
            .commit(Some(&fx.main), &[put("100644", "NOTES", b"change\n")]);
        fx.a = fx.repo.change(&change, &[]);
        let closure = fx.closure(&fx.main, &[&fx.a]);
        Self { fx, closure }
    }

    fn repo(&self) -> &Repo {
        &self.fx.repo
    }

    fn task(&self, check: Check) -> Task {
        let worktree = self.fx.prepare(&self.closure);
        let application = applied(&self.closure, &worktree, "agent:bench");
        let mut req = requirements(vec![check]);
        for name in ["HOME", "CARGO_HOME", "RUSTUP_HOME"] {
            if let Ok(value) = std::env::var(name) {
                req.environment.push((name.into(), value));
            }
        }
        req.environment
            .push(("RUSTUP_TOOLCHAIN".into(), toolchain()));
        let lock = Lock::of("Cargo.lock", LOCK.as_bytes()).expect("lock");
        let inputs = Inputs::bind(&application, worktree.candidate(), lock, req).expect("bind");
        worktree.remove().expect("remove");
        Task {
            closure: self.closure.clone(),
            inputs,
        }
    }

    /// Runs `batch` on a fresh pool of `batch.level` workers and returns each
    /// validation's wall time in milliseconds.
    fn run(&self, batch: Batch) -> Vec<u64> {
        let root = self.repo().root.join("batch");
        let gate = root.join("gate");
        std::fs::create_dir_all(&gate).expect("gate");
        let mut journal = Journal::open(root.join("journal")).expect("journal").0;
        let coordinator = Coordinator::load(&journal, Box::new(SystemClock)).expect("coordinator");
        let workers = (0..batch.level).map(|i| self.worker(i)).collect();
        let mut pool = Pool::new(
            &journal,
            coordinator,
            workers,
            &root.join("pool"),
            config(batch.level),
        )
        .expect("pool");
        let jobs: Vec<_> = (0..batch.level)
            .map(|i| {
                let task = self.task(check(batch, i, &gate));
                let admission = Admission::slot(Workstream::new("contention").expect("workstream"));
                pool.submit(&mut journal, task, admission).expect("submit")
            })
            .collect();
        let deadline = Instant::now() + 2 * TIMEOUT;
        loop {
            pool.step(&mut journal).expect("step");
            let phases = jobs
                .iter()
                .map(|id| &pool.coordinator().job(id).expect("job").phase);
            if phases.clone().any(|p| matches!(p, Phase::Failed)) {
                panic!("a validation failed");
            }
            if pool.busy() == 0 && phases.clone().all(|p| matches!(p, Phase::Verified { .. })) {
                break;
            }
            assert!(Instant::now() < deadline, "the batch did not finish");
            std::thread::sleep(Duration::from_millis(20));
        }
        let times = (0..batch.level)
            .map(|i| elapsed(&gate.join(format!("{i}.time"))))
            .collect();
        drop(pool);
        drop(journal);
        std::fs::remove_dir_all(&root).expect("remove batch");
        times
    }

    fn worker(&self, index: u32) -> Arc<dyn Worker> {
        let caps = Capabilities {
            max_checks: 1,
            max_process: TIMEOUT,
            max_log_bytes: 1 << 20,
        };
        let name = Name::new(format!("local/{index}")).expect("name");
        Arc::new(LocalWorker::new(name, &self.repo().dir(), caps))
    }
}

/// Waits for the whole batch, then times the build and test alone.
fn check(batch: Batch, index: u32, gate: &Path) -> Check {
    let gate = gate.to_str().expect("UTF-8 path");
    let script = format!(
        "set -e; export CARGO_TARGET_DIR='{gate}/{index}.target'; : > '{gate}/{index}.ready'; \
         until [ \"$(ls '{gate}' | grep -c 'ready$')\" -ge {level} ]; do sleep 0.02; done; \
         s=$(date +%s%N); {command} >/dev/null 2>&1; e=$(date +%s%N); \
         echo \"$s $e\" > '{gate}/{index}.time'",
        level = batch.level,
        command = batch.profile.command(),
    );
    let name = format!("{}-{}", batch.profile.name(), index);
    Check::new(&name, &["sh", "-c", &script], TIMEOUT).expect("check")
}

fn elapsed(path: &Path) -> u64 {
    let text = std::fs::read_to_string(path).expect("a time");
    let mut ns = text
        .split_whitespace()
        .map(|t| t.parse::<u64>().expect("nanoseconds"));
    let (start, end) = (ns.next().expect("start"), ns.next().expect("end"));
    (end - start) / 1_000_000
}

fn config(slots: u32) -> Config {
    let budget = Resources {
        slots,
        ..Resources::ZERO
    };
    Config {
        max_attempts: 1,
        allowance: 2 * TIMEOUT,
        policy: Policy {
            validation: budget,
            development: Resources::ZERO,
            aging_step_ms: 60_000,
            starvation_ms: u64::MAX,
            workstream_slots: slots,
            max_waiting: 64,
        },
    }
}

/// Every source file of the crate at `dir`, as repository paths and bytes.
fn collect(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .expect("crate directory")
        .map(|e| e.expect("entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect(root, &path, out);
            continue;
        }
        let relative = path.strip_prefix(root).expect("inside the crate");
        let relative = relative.to_str().expect("UTF-8 path").replace('\\', "/");
        out.push((relative, std::fs::read(&path).expect("source file")));
    }
}

/// First line of a command's output, or `unknown`.
fn probe(program: &str, args: &[&str]) -> String {
    Command::new(program)
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.lines().next().map(|l| l.trim().to_owned()))
        .unwrap_or_else(|| "unknown".into())
}

/// The pinned toolchain's name, so checks outside this workspace use it too.
fn toolchain() -> String {
    let active = probe("rustup", &["show", "active-toolchain"]);
    active.split(' ').next().unwrap_or("stable").to_owned()
}

/// `key`'s value in a `/proc` style file (`key : value`), or `unknown`.
fn proc_field(file: &str, key: &str) -> String {
    std::fs::read_to_string(file)
        .ok()
        .and_then(|t| {
            t.lines()
                .filter_map(|l| l.split_once(':'))
                .find(|(k, _)| k.trim() == key)
                .map(|(_, v)| v.trim().to_owned())
        })
        .unwrap_or_else(|| "unknown".into())
}

/// Ticks other guests took from this host's CPUs since boot, and all ticks.
fn steal() -> Option<(u64, u64)> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let ticks: Vec<u64> = stat
        .lines()
        .next()?
        .split_whitespace()
        .skip(1)
        .take(8)
        .map_while(|t| t.parse().ok())
        .collect();
    Some((*ticks.get(7)?, ticks.iter().sum()))
}

fn main() {
    let rounds = std::env::args()
        .nth(1)
        .map_or(DEFAULT_ROUNDS, |a| a.parse().expect("rounds"));
    let cpus = std::thread::available_parallelism().map_or(0, |n| n.get());
    let bench = Bench::new();
    println!("# worker-pool contention samples, schema 1 (Mill Board #1933)");
    println!(
        "# source: {}",
        probe(
            "git",
            &[
                "describe",
                "--always",
                "--abbrev=40",
                "--exclude=*",
                "--dirty"
            ]
        )
    );
    println!("# date: {}", probe("date", &["-u", "+%Y-%m-%d"]));
    println!(
        "# host: {} {}, {cpus} CPUs, {}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        proc_field("/proc/cpuinfo", "model name")
    );
    println!("# memory: {}", proc_field("/proc/meminfo", "MemTotal"));
    println!("# kernel: {}", probe("uname", &["-r"]));
    println!("# rustc: {}", probe("rustc", &["--version"]));
    println!("# git: {}", probe("git", &["--version"]));
    for p in Profile::ALL {
        println!("# {}: {}", p.name(), p.command());
    }
    let before = steal();
    println!("round\tprofile\tlevel\tslot\tms");
    // Warms the page cache; not printed.
    for profile in Profile::ALL {
        bench.run(Batch { profile, level: 1 });
    }
    for round in 1..=rounds {
        let mut batches: Vec<Batch> = Profile::ALL
            .iter()
            .flat_map(|&profile| LEVELS.map(|level| Batch { profile, level }))
            .collect();
        let shift = (round as usize * 3) % batches.len();
        batches.rotate_left(shift);
        for batch in batches {
            eprintln!("round {round} {} x{}", batch.profile.name(), batch.level);
            let times = bench.run(batch);
            for (slot, ms) in times.iter().enumerate() {
                println!(
                    "{round}\t{}\t{}\t{slot}\t{ms}",
                    batch.profile.name(),
                    batch.level
                );
            }
        }
    }
    if let (Some((s0, t0)), Some((s1, t1))) = (before, steal()) {
        println!("# cpu steal: {} of {} ticks", s1 - s0, t1 - t0);
    }
}
