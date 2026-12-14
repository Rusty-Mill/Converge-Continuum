//! M1 vertical slice (Mill Board #899): two independent agent changes, from Git
//! commits to immutable published changes and back to the exact Git trees.
//!
//! ```sh
//! cargo run --locked -p continuum-conformance --example m1_slice [EMPTY_DIR]
//! ```
//!
//! The demo builds a small fixture repository with Git plumbing, imports two agent
//! commits made on the same base and publishes them through the keyed Change API.
//! It then drops every handle and draft, reopens the store, the command log and
//! the Git reader, re-imports each commit from Git, replays the same commands,
//! verifies, and rebuilds each commit's tree from the stored manifest alone. It
//! prints IDs, base/result/provenance, timings and sizes. See
//! `docs/m1-slice-demo.md`.

use continuum_api::{ChangeApi, Command, IdempotencyKey, LocalCommandLog};
use continuum_git::{GitCli, ImportedChange, ObjectReader, hex, import_commit, reconstruct_tree};
use continuum_kernel::{ChangeId, GitObjectId, PublishedChange};
use continuum_store::{LocalChangeStore, Publication};
use std::{
    collections::BTreeMap,
    error::Error,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{self, ExitCode, Stdio},
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const REPOSITORY: &str = "repo:rusty-mill-demo";

/// One agent's change as the slice saw it end to end.
#[derive(Debug)]
pub struct Outcome {
    pub agent: &'static str,
    pub key: String,
    pub commit: String,
    pub id: ChangeId,
    pub base_revision: GitObjectId,
    pub base_tree: GitObjectId,
    /// The commit's own tree, read from Git after the restart.
    pub result_tree: GitObjectId,
    /// The tree rebuilt from the stored manifest after restart; equals `result_tree`.
    pub rebuilt_tree: GitObjectId,
    pub actor: String,
    pub work_items: Vec<String>,
    pub paths: usize,
    pub manifest_bytes: usize,
    pub first: (Command, Publication),
    pub after_restart: (Command, Publication),
    /// The change as read back and verified from the store after restart.
    pub stored: PublishedChange,
}

/// Wall-clock cost of each stage, summed over both changes and both sessions.
#[derive(Debug, Default)]
pub struct Timings {
    /// Starting the Git reader: `rev-parse`, a config check, and the persistent
    /// `git cat-file --batch-command` process (session 1).
    pub git_open: Duration,
    /// Reopening the store, the command log and the Git reader (session 2).
    pub reopen: Duration,
    /// Commit imports, both sessions: requests over the open `cat-file` pipe.
    pub import: Duration,
    /// First publishes: durable writes (fsync and directory sync).
    pub publish: Duration,
    /// Replays after restart: key lookups and existing-object checks.
    pub replay: Duration,
    /// Store reads, SHA-256 identity checks and reference checks.
    pub verify: Duration,
    /// Tree rebuilds over the open `cat-file` pipe, hashed in memory.
    pub rebuild: Duration,
}

#[derive(Debug)]
pub struct Slice {
    pub changes: Vec<Outcome>,
    pub timings: Timings,
    /// The fixture repository, left in place for inspection.
    pub repo: PathBuf,
    /// Bytes on disk under the change store and the command log.
    pub store_bytes: u64,
    pub log_bytes: u64,
}

/// Minimal Git plumbing for building the fixture. Reads and writes objects only.
struct Git {
    dir: PathBuf,
}

impl Git {
    fn init(dir: PathBuf) -> Result<Self> {
        fs::create_dir_all(&dir)?;
        let git = Self { dir };
        git.run(
            &["init", "--quiet", "--bare", "--object-format=sha1", "."],
            b"",
        )?;
        Ok(git)
    }

    fn run(&self, args: &[&str], input: &[u8]) -> Result<String> {
        let mut child = process::Command::new("git")
            .current_dir(&self.dir)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", self.dir.join("no-global-config"))
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("failed to run git: {e}"))?;
        child
            .stdin
            .take()
            .ok_or("git: no stdin")?
            .write_all(input)?;
        let output = child.wait_with_output()?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("git {args:?}: {}", stderr.trim()).into());
        }
        Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
    }

    fn blob(&self, bytes: &[u8]) -> Result<String> {
        self.run(&["hash-object", "-w", "--no-filters", "--stdin"], bytes)
    }

    /// Write nested trees for `(mode, object, path)` leaves and return the root.
    fn tree(&self, leaves: &[(&str, &str, &str)]) -> Result<String> {
        let mut own: Vec<(String, String, String)> = Vec::new();
        let mut children: BTreeMap<&str, Vec<(&str, &str, &str)>> = BTreeMap::new();
        for (mode, object, path) in leaves {
            match path.split_once('/') {
                None => own.push(((*mode).into(), (*object).into(), (*path).into())),
                Some((dir, rest)) => children.entry(dir).or_default().push((mode, object, rest)),
            }
        }
        for (dir, leaves) in children {
            own.push(("040000".into(), self.tree(&leaves)?, dir.into()));
        }
        let mut input = Vec::new();
        for (mode, object, name) in own {
            let kind = if mode == "040000" { "tree" } else { "blob" };
            input.extend_from_slice(format!("{mode} {kind} {object}\t{name}\0").as_bytes());
        }
        self.run(&["mktree", "-z"], &input)
    }

    /// A raw commit object, so names and timestamps are exact and reproducible.
    fn commit(
        &self,
        tree: &str,
        parent: Option<&str>,
        author: &str,
        message: &str,
    ) -> Result<String> {
        let parent = parent.map(|p| format!("parent {p}\n")).unwrap_or_default();
        let body = format!(
            "tree {tree}\n{parent}author {author} 1765000000 +0000\n\
             committer {author} 1765000000 +0000\n\n{message}\n"
        );
        self.run(
            &["hash-object", "-t", "commit", "-w", "--stdin"],
            body.as_bytes(),
        )
    }
}

struct Agent {
    name: &'static str,
    key: &'static str,
    work_item: &'static str,
    commit: String,
}

/// A small Rust crate as the shared base, and two agents editing it independently.
fn fixture(git: &Git) -> Result<[Agent; 2]> {
    let cargo =
        git.blob(b"[package]\nname = \"mill\"\nversion = \"0.1.0\"\nedition = \"2024\"\n")?;
    let cargo2 =
        git.blob(b"[package]\nname = \"mill\"\nversion = \"0.2.0\"\nedition = \"2024\"\n")?;
    let lib = git.blob(b"pub mod mill;\n")?;
    let mill = git.blob(b"pub fn grind(n: u32) -> u32 {\n    n\n}\n")?;
    let mill2 = git.blob(b"pub fn grind(n: u32) -> u32 {\n    n.saturating_mul(2)\n}\n")?;
    let readme = git.blob(b"# Mill\r\nA demo crate.\r\n")?;
    let script = git.blob(b"#!/bin/sh\ncargo build --locked\n")?;
    let logo = git.blob(&[
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0xff,
    ])?;
    let link = git.blob(b"scripts/build.sh")?;

    let base = git.tree(&[
        ("100644", &cargo, "Cargo.toml"),
        ("100644", &lib, "src/lib.rs"),
        ("100644", &mill, "src/mill.rs"),
        ("100644", &readme, "README.md"),
        ("100644", &script, "scripts/build.sh"),
    ])?;
    let base = git.commit(&base, None, "Nano <nano@example.invalid>", "base")?;

    // Alpha: edits code, adds a binary asset, moves the README.
    let alpha = git.tree(&[
        ("100644", &cargo, "Cargo.toml"),
        ("100644", &lib, "src/lib.rs"),
        ("100644", &mill2, "src/mill.rs"),
        ("100644", &readme, "docs/README.md"),
        ("100644", &logo, "assets/logo.png"),
        ("100644", &script, "scripts/build.sh"),
    ])?;
    // Beta: bumps the version, makes the script executable, adds a symlink.
    let beta = git.tree(&[
        ("100644", &cargo2, "Cargo.toml"),
        ("100644", &lib, "src/lib.rs"),
        ("100644", &mill, "src/mill.rs"),
        ("100644", &readme, "README.md"),
        ("100755", &script, "scripts/build.sh"),
        ("120000", &link, "build"),
    ])?;
    Ok([
        Agent {
            name: "alpha",
            key: "agent-alpha:task-1",
            work_item: "mill:#899-alpha",
            commit: git.commit(
                &alpha,
                Some(&base),
                "Agent Alpha <alpha@agents.invalid>",
                "Double the grind",
            )?,
        },
        Agent {
            name: "beta",
            key: "agent-beta:task-1",
            work_item: "mill:#899-beta",
            commit: git.commit(
                &beta,
                Some(&base),
                "Agent Beta <beta@agents.invalid>",
                "Release 0.2.0",
            )?,
        },
    ])
}

type Api = ChangeApi<LocalChangeStore, LocalCommandLog>;

fn open_api(state: &Path) -> Result<Api> {
    let store = LocalChangeStore::open(state.join("store"))?;
    let log = LocalCommandLog::open(state.join("log"))?;
    Ok(ChangeApi::new(store, log))
}

fn timed<T>(total: &mut Duration, f: impl FnOnce() -> Result<T>) -> Result<T> {
    let start = Instant::now();
    let out = f();
    *total += start.elapsed();
    out
}

fn dir_bytes(dir: &Path) -> Result<u64> {
    let mut total = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        total += if meta.is_dir() {
            dir_bytes(&entry.path())?
        } else {
            meta.len()
        };
    }
    Ok(total)
}

/// Run the slice in `workdir`, which must be new or empty.
///
/// The run has two sessions. The first imports and publishes, then drops every
/// handle and in-memory draft. The second reopens the store, the command log and
/// the Git reader, re-imports each commit from Git by its ID, replays the same
/// commands, verifies, and rebuilds each tree from the stored manifest.
pub fn run(workdir: &Path) -> Result<Slice> {
    if workdir.exists() && fs::read_dir(workdir)?.next().is_some() {
        return Err(format!("{} is not empty", workdir.display()).into());
    }
    let git = Git::init(workdir.join("repo.git"))?;
    let agents = fixture(&git)?;
    let state = workdir.join("state");
    fs::create_dir_all(&state)?;
    let mut timings = Timings::default();

    // Session 1: import each commit from Git and publish it under the agent's key.
    let first = {
        let mut reader = timed(&mut timings.git_open, || Ok(GitCli::open(&git.dir)?))?;
        let api = open_api(&state)?;
        let mut first = Vec::new();
        for agent in &agents {
            let change = timed(&mut timings.import, || import(&mut reader, agent))?;
            let key = IdempotencyKey::new(agent.key)?;
            first.push(timed(&mut timings.publish, || {
                Ok(api.publish(&key, &change.change)?)
            })?);
        }
        first
    }; // Store, log, Git reader and drafts are all dropped here.

    // Session 2: reopen everything, then recover each change from Git and the store.
    let start = Instant::now();
    let api = open_api(&state)?;
    let mut reader = GitCli::open(&git.dir)?;
    timings.reopen += start.elapsed();
    let mut changes = Vec::new();
    for (agent, first) in agents.iter().zip(first) {
        let key = IdempotencyKey::new(agent.key)?;
        let fresh = timed(&mut timings.import, || import(&mut reader, agent))?;
        let replay = timed(
            &mut timings.replay,
            || Ok(api.publish(&key, &fresh.change)?),
        )?;
        if replay.id != first.id || api.lookup(&key)?.as_ref() != Some(&first.id) {
            return Err(format!("{}: re-import named a different change", agent.name).into());
        }
        let verified = timed(&mut timings.verify, || Ok(api.verify(&first.id)?))?;
        let stored = verified.change();
        let manifest = stored.manifest();
        let rebuilt = timed(&mut timings.rebuild, || {
            Ok(reconstruct_tree(
                &mut reader,
                &manifest.base().tree,
                manifest.modifications(),
            )?)
        })?;
        // The commit's tree as Git reports it in this session, not a value carried over.
        let result_tree = fresh.source.result_tree;
        if rebuilt != result_tree {
            return Err(format!(
                "{}: rebuilt tree {} != commit tree {}",
                agent.name,
                hex(&rebuilt),
                hex(&result_tree)
            )
            .into());
        }
        changes.push(Outcome {
            agent: agent.name,
            key: key.to_string(),
            commit: agent.commit.clone(),
            id: first.id.clone(),
            base_revision: verified.base().revision.clone(),
            base_tree: verified.base().tree.clone(),
            result_tree,
            rebuilt_tree: rebuilt,
            actor: verified.provenance().actor.clone(),
            work_items: verified.provenance().work_items.clone(),
            paths: manifest.modifications().len(),
            manifest_bytes: stored.canonical_bytes().len(),
            first: (first.command, first.publication),
            after_restart: (replay.command, replay.publication),
            stored: stored.clone(),
        });
    }
    Ok(Slice {
        changes,
        timings,
        repo: git.dir.clone(),
        store_bytes: dir_bytes(&state.join("store"))?,
        log_bytes: dir_bytes(&state.join("log"))?,
    })
}

fn import(reader: &mut GitCli, agent: &Agent) -> Result<ImportedChange> {
    let commit = GitObjectId::from_hex(reader.format() as u8, &agent.commit)?;
    Ok(import_commit(
        reader,
        REPOSITORY,
        &commit,
        &[agent.work_item.into()],
    )?)
}

fn print(slice: &Slice, workdir: &Path) {
    println!("M1 vertical slice in {}", workdir.display());
    for c in &slice.changes {
        println!("\n[{}] commit {}", c.agent, c.commit);
        println!("  change id      {}", c.id);
        println!("  key            {}", c.key);
        println!("  base revision  {}", hex(&c.base_revision));
        println!("  base tree      {}", hex(&c.base_tree));
        println!("  result tree    {} (from Git)", hex(&c.result_tree));
        println!(
            "  rebuilt tree   {} (from stored manifest) equal",
            hex(&c.rebuilt_tree)
        );
        println!("  actor          {}", c.actor);
        println!("  work items     {}", c.work_items.join(", "));
        println!(
            "  paths          {}  manifest {} bytes",
            c.paths, c.manifest_bytes
        );
        println!("  first publish  {:?} / {:?}", c.first.0, c.first.1);
        println!(
            "  after restart  {:?} / {:?}",
            c.after_restart.0, c.after_restart.1
        );
    }
    let t = &slice.timings;
    println!("\nCosts (wall clock, summed over both changes)");
    for (stage, d) in [
        ("git open", t.git_open),
        ("reopen", t.reopen),
        ("import (x4)", t.import),
        ("publish", t.publish),
        ("replay", t.replay),
        ("verify", t.verify),
        ("rebuild", t.rebuild),
    ] {
        println!("  {stage:<15} {:>8.3} ms", d.as_secs_f64() * 1e3);
    }
    println!(
        "  store on disk   {} bytes, command log {} bytes",
        slice.store_bytes, slice.log_bytes
    );
    println!(
        "\nImplemented: import, identity, durable publish, keyed replay, verify, exact rebuild."
    );
    println!("Not durable: the commit-to-change mapping; the caller and Git hold it.");
    println!("Deferred: applying both changes together, dependency closure (#984), conflict");
    println!("classification (M2), integration and ref promotion (M3).");
}

#[allow(dead_code)] // Unused when the integration test includes this file.
fn main() -> ExitCode {
    let workdir = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join(format!("cc-m1-slice-{}", process::id())));
    match run(&workdir) {
        Ok(slice) => {
            print(&slice, &workdir);
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("m1_slice: {error}");
            ExitCode::FAILURE
        }
    }
}
