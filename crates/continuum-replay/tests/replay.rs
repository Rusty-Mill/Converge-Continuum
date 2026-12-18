//! End-to-end replay over a small Git history built here, plus the pinned
//! Rusty Mill replay fixture.

use continuum_history::dataset::{Dataset, Manifest};
use continuum_history::model::{Attribution, Event, Kind, Pr, Run, Trigger};
use continuum_replay::plan::Case;
use continuum_replay::record::{Replay, TrialRecord};
use continuum_replay::replay::{self, Options};
use continuum_replay::repo::Repo;
use continuum_replay::report;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{env, fs, process};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            env::temp_dir().join(format!("continuum-replay-test-{tag}-{}-{n}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A work-tree repository driven with deterministic identities and dates.
struct Git {
    dir: PathBuf,
    clock: i64,
}

impl Git {
    fn init(dir: &Path) -> Self {
        let mut git = Git {
            dir: dir.to_owned(),
            clock: 1_765_000_000,
        };
        git.run(&[
            "init",
            "--quiet",
            "--initial-branch=main",
            "--object-format=sha1",
        ]);
        git
    }

    fn run(&mut self, args: &[&str]) -> String {
        self.clock += 60;
        let date = format!("{} +0000", self.clock);
        let mut command = Command::new("git");
        continuum_git::clear_ambient_env(&mut command);
        let out = command
            .current_dir(&self.dir)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", self.dir.join(".no-global"))
            .env("GIT_AUTHOR_NAME", "a")
            .env("GIT_AUTHOR_EMAIL", "a@example.invalid")
            .env("GIT_COMMITTER_NAME", "a")
            .env("GIT_COMMITTER_EMAIL", "a@example.invalid")
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn write(&self, path: &str, text: &str) {
        let file = self.dir.join(path);
        fs::create_dir_all(file.parent().expect("parent")).expect("dirs");
        fs::write(file, text).expect("write");
    }

    fn commit(&mut self, files: &[(&str, &str)], message: &str) -> String {
        for (path, text) in files {
            self.write(path, text);
        }
        self.run(&["add", "--all"]);
        self.run(&["commit", "--quiet", "-m", message]);
        self.run(&["rev-parse", "HEAD"])
    }

    fn branch(&mut self, name: &str, from: &str) {
        self.run(&["checkout", "--quiet", "-B", name, from]);
    }

    /// Merges `branch` into main with a merge commit; returns it.
    fn merge(&mut self, branch: &str) -> String {
        self.run(&["checkout", "--quiet", "main"]);
        self.run(&["merge", "--quiet", "--no-ff", "-m", branch, branch]);
        self.run(&["rev-parse", "HEAD"])
    }
}

const SHARED: &str = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n";

struct Fixture {
    repo: TempDir,
    history: Dataset,
}

/// Mainline M0 with crates a, b (depends on a) and c, then PRs merged in order:
/// 1 edits c, 2 edits a, 3 edits b, 4 and 5 edit different lines of shared.txt,
/// 6 is stacked on 3's head and merges main after 5 lands.
fn fixture() -> Fixture {
    let tmp = TempDir::new("repo");
    let mut g = Git::init(&tmp.0);
    let m0 = g.commit(
        &[
            ("crates/a/Cargo.toml", "[package]\nname = \"a\"\n"),
            ("crates/a/src/lib.rs", "pub fn a() {}\n"),
            (
                "crates/b/Cargo.toml",
                "[package]\nname = \"b\"\n\n[dependencies]\na = { path = \"../a\" }\n",
            ),
            ("crates/b/src/lib.rs", "pub fn b() {}\n"),
            ("crates/c/Cargo.toml", "[package]\nname = \"c\"\n"),
            ("crates/c/src/lib.rs", "pub fn c() {}\n"),
            ("shared.txt", SHARED),
        ],
        "m0",
    );
    let mut heads = BTreeMap::new();
    let mut commits: BTreeMap<u64, Vec<String>> = BTreeMap::new();
    let edits: [(u64, &str, String); 5] = [
        (1, "crates/c/src/lib.rs", "pub fn c() { /* 1 */ }\n".into()),
        (2, "crates/a/src/lib.rs", "pub fn a() { /* 2 */ }\n".into()),
        (3, "crates/b/src/lib.rs", "pub fn b() { /* 3 */ }\n".into()),
        (4, "shared.txt", SHARED.replacen("1\n", "one\n", 1)),
        (5, "shared.txt", SHARED.replace("10\n", "ten\n")),
    ];
    for (n, path, text) in &edits {
        g.branch(&format!("pr{n}"), &m0);
        let c = g.commit(&[(path, text)], &format!("pr{n}"));
        heads.insert(*n, c.clone());
        commits.insert(*n, vec![c]);
    }
    g.branch("pr6", &heads[&3]);
    let c6 = g.commit(&[("docs/x.md", "six\n")], "pr6");
    let mut merges = BTreeMap::new();
    for n in 1..=5 {
        merges.insert(n, g.merge(&format!("pr{n}")));
    }
    g.run(&["checkout", "--quiet", "pr6"]);
    g.run(&["merge", "--quiet", "--no-ff", "-m", "sync", "main"]);
    let sync = g.run(&["rev-parse", "HEAD"]);
    heads.insert(6, sync.clone());
    commits.insert(6, vec![heads[&3].clone(), c6, sync]);
    merges.insert(6, g.merge("pr6"));

    let start = continuum_history::time::parse("2026-12-07T00:00:00Z").expect("time");
    let prs: Vec<Pr> = (1..=6)
        .map(|n| {
            let merged = start + 3600 * n as i64;
            Pr {
                number: n,
                // PR 2 opens after PR 1 merged: they were never in flight together.
                created_at: Some(if n == 2 { start + 3601 } else { start }),
                merged_at: Some(merged),
                base: "main".into(),
                head_sha: heads[&n].clone(),
                merge_commit_sha: Some(merges[&n].clone()),
                commits: commits[&n].clone(),
                events: vec![
                    Event {
                        at: Some(merged - 60),
                        kind: Kind::Enqueued,
                    },
                    Event {
                        at: Some(merged),
                        kind: Kind::Merged,
                    },
                ],
            }
        })
        .collect();
    let manifest = Manifest {
        dataset: "synthetic".into(),
        repo: "test/repo".into(),
        base: "main".into(),
        window_start: start,
        cutoff: start + 86_400,
        run_window_start: start,
        captured_at: start + 86_400,
        search_query: "synthetic".into(),
        search_total: 6,
        unlinked_runs: BTreeMap::new(),
        pages: Vec::new(),
        files: BTreeMap::new(),
    };
    let history = Dataset::new(manifest, prs, Vec::new()).expect("dataset");
    Fixture { repo: tmp, history }
}

fn options() -> Options {
    Options {
        repository: "test:repo".into(),
        mainline: "refs/heads/main".into(),
        max_revisions: 8,
        runs: 2,
    }
}

fn subject<'a>(r: &'a Replay, name: &str) -> Vec<&'a TrialRecord> {
    r.trials.iter().filter(|t| t.subject == name).collect()
}

#[test]
fn replays_moving_mainline_pairs_and_stacks() {
    let f = fixture();
    let scratch = TempDir::new("scratch");
    let r = replay::run(
        &f.history,
        "digest",
        Repo::new(&f.repo.0),
        &scratch.0,
        &options(),
    )
    .expect("replay");
    assert!(r.gaps.is_empty(), "{:?}", r.gaps);

    // PR 1 never meets a mainline change to its path: clean everywhere, and its
    // candidate at the last pre-merge revision is exactly the merge commit's tree.
    let one = subject(&r, "pr:1");
    assert!(
        one.iter()
            .all(|t| t.outcome == "applied" && t.resolution_paths == Some(0))
    );
    assert_eq!(one.last().and_then(|t| t.reproduces_merge), Some(true));

    // PR 5 shares shared.txt with PR 4: once 4 lands, exact application needs a
    // focused resolution of that one path, though Git's line merge succeeded.
    let five = subject(&r, "pr:5");
    let last = five.last().expect("trials");
    assert_eq!(
        (last.outcome.as_str(), last.resolution_paths),
        ("conflicted", Some(1))
    );
    assert!(
        last.detail.starts_with("shared.txt base_mismatch"),
        "{}",
        last.detail
    );
    assert_eq!(five[0].outcome, "applied");
    // PR 5's head was committed after m0 and before PR 4 merged.
    assert_eq!(
        (five[0].head_after_revision, last.head_after_revision),
        (true, false)
    );

    let case = |name: &str| {
        subject(&r, name)
            .first()
            .map(|t| (t.case, t.outcome.clone()))
    };
    assert!(
        subject(&r, "pair:1+2").is_empty(),
        "never open at the same time"
    );
    assert_eq!(
        case("pair:3+4"),
        Some((Case::Independent, "applied".into()))
    );
    assert_eq!(case("pair:2+3"), Some((Case::Interface, "applied".into())));
    let overlap = subject(&r, "pair:4+5");
    assert_eq!(
        (overlap[0].case, overlap[0].conflict_source.as_deref()),
        (Case::Overlapping, Some("member"))
    );
    assert!(
        subject(&r, "pair:3+6").is_empty(),
        "a stacked pair is replayed as a stack"
    );

    let missing = subject(&r, "missing_dependency:3>6");
    assert_eq!(
        (missing[0].outcome.as_str(), missing[0].blamed_pr),
        ("missing_dependency", Some(6))
    );
    let stacked = subject(&r, "stacked:3>6");
    assert_eq!(
        (stacked[0].outcome.as_str(), stacked[0].members.len()),
        ("applied", 2)
    );

    // Every trial ran twice with identical identities (the run errs otherwise).
    assert_eq!(r.timings.len(), 2 * r.trials.len());
    assert!(
        r.trials
            .iter()
            .filter(|t| t.closure.is_some())
            .all(|t| t.application.is_some())
    );
}

/// Shaped like Rusty Mill #2036: a CI run created before the merge whose latest
/// attempt failed after it. Runs are outcomes, never replay inputs.
#[test]
fn ci_runs_are_outcomes_not_inputs() {
    let f = fixture();
    let pr = &f.history.prs[4];
    let merged = pr.merged_at.expect("merged");
    let run = Run {
        id: 1,
        workflow_id: 1,
        trigger: Trigger::PullRequest,
        pr: pr.number,
        attribution: Attribution::HeadSha,
        head_sha: pr.head_sha.clone(),
        attempt: 2,
        created_at: Some(merged - 600),
        started_at: Some(merged + 86_000),
        updated_at: Some(merged + 86_400),
        conclusion: Some("failure".into()),
    };
    let with_run = Dataset::new(f.history.manifest.clone(), f.history.prs.clone(), vec![run])
        .expect("dataset");
    let (s1, s2) = (TempDir::new("runs1"), TempDir::new("runs2"));
    let a = replay::run(
        &f.history,
        "digest",
        Repo::new(&f.repo.0),
        &s1.0,
        &options(),
    )
    .expect("without");
    let b =
        replay::run(&with_run, "digest", Repo::new(&f.repo.0), &s2.0, &options()).expect("with");
    assert_eq!(
        (&a.changes, &a.trials, &a.gaps),
        (&b.changes, &b.trials, &b.gaps)
    );
    assert_eq!(
        report::render(&a, &f.history),
        report::render(&b, &with_run)
    );
}

#[test]
fn repeated_replays_are_identical_and_pinned() {
    let f = fixture();
    let (s1, s2, out) = (TempDir::new("s1"), TempDir::new("s2"), TempDir::new("out"));
    let opt = options();
    let mut a =
        replay::run(&f.history, "digest", Repo::new(&f.repo.0), &s1.0, &opt).expect("first");
    let b = replay::run(&f.history, "digest", Repo::new(&f.repo.0), &s2.0, &opt).expect("second");
    assert_eq!(
        (&a.changes, &a.trials, &a.gaps),
        (&b.changes, &b.trials, &b.gaps)
    );

    a.write(&out.0).expect("write");
    let loaded = Replay::load(&out.0).expect("load");
    assert_eq!((&loaded.changes, &loaded.trials), (&a.changes, &a.trials));
    assert_eq!(
        report::render(&loaded, &f.history),
        report::render(&a, &f.history)
    );

    let trials = out.0.join("trials.jsonl");
    let text = fs::read_to_string(&trials).expect("read");
    fs::write(&trials, text.replacen("applied", "conflicted", 1)).expect("tamper");
    assert!(Replay::load(&out.0).is_err());
}

#[test]
fn pinned_rusty_mill_replay_reproduces_its_report() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let history = Dataset::load(&root.join("../continuum-history/fixtures/rusty-mill-2026w50"))
        .expect("history fixture");
    let dir = root.join("fixtures/rusty-mill-2026w50");
    let replay = Replay::load(&dir).expect("replay fixture with pinned digests");
    let expected = fs::read_to_string(dir.join("report.txt")).expect("report.txt");
    assert_eq!(
        report::render(&replay, &history),
        expected.replace("\r\n", "\n")
    );

    // Negative control: #2036's final head was committed after its base, so the
    // trial at the base is flagged counterfactual; its runs are not inputs.
    let manifest =
        fs::read(root.join("../continuum-history/fixtures/rusty-mill-2026w50/manifest.json"))
            .expect("history manifest");
    replay
        .verify_history(&continuum_history::dataset::sha256(&manifest))
        .expect("pinned history");
    assert!(replay.verify_history(&"0".repeat(64)).is_err());

    // A member conflict needs the other member applied first.
    let owner: BTreeMap<&str, u64> = replay
        .changes
        .iter()
        .map(|c| (c.change.as_str(), c.pr))
        .collect();
    for t in replay
        .trials
        .iter()
        .filter(|t| t.conflict_source.as_deref() == Some("member"))
    {
        let first = t
            .members
            .first()
            .and_then(|m| owner.get(m.as_str()))
            .copied();
        assert_ne!(first, t.blamed_pr, "{}", t.subject);
    }

    let control = subject(&replay, "pr:2036");
    let flags: Vec<bool> = control.iter().map(|t| t.head_after_revision).collect();
    assert_eq!(flags, [true, false, false]);
    assert!(control.iter().all(|t| t.outcome == "applied"));
}
