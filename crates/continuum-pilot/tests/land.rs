//! Landings from end to end: a real local repository stands in for GitHub's,
//! the shadow engine validates the head, and the merge request makes the merge
//! commit GitHub would.

use continuum_git::GitCli;
use continuum_kernel::GitObjectId;
use continuum_merge::{Fetch, FetchError, Hold, PullNumber, Trace};
use continuum_pilot::{Block, Book, LandError, Plan, Validated, land};
use continuum_promotion::Phase;
use continuum_shadow::engine::{Engine, Passed, Settings};
use continuum_shadow::intake::Subject;
use continuum_shadow::mirror::Mirror;
use continuum_shadow::sandbox::Isolation;
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static NEXT: AtomicUsize = AtomicUsize::new(0);
const PULL: PullNumber = PullNumber(7);
const LOCK: &str = "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n";

fn git(dir: &Path, args: &[&str]) -> String {
    let mut command = Command::new("git");
    continuum_git::clear_ambient_env(&mut command);
    let out = command
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@invalid"])
        .args(["-c", "core.autocrlf=false"])
        .args(args)
        .output()
        .expect("git");
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).expect("utf-8").trim().into()
}

/// What GitHub does with the merge request.
#[derive(Clone, Copy, PartialEq)]
enum Reply {
    Merged,
    /// It merges, but the answer is lost.
    Lost,
    /// As `Lost`, and the branch still reads as it was for a while.
    LostAndLate,
    Refused,
}

/// GitHub's REST API over the repository in `dir`.
struct State {
    dir: PathBuf,
    reviewer: RefCell<&'static str>,
    reply: Cell<Reply>,
    /// What branch reads answer while they lag.
    lagging: RefCell<Option<String>>,
    merged: RefCell<Option<String>>,
    sent: Cell<usize>,
}

#[derive(Clone)]
struct Forge(Rc<State>);

impl Forge {
    fn tip(&self) -> String {
        git(&self.0.dir, &["rev-parse", "refs/heads/pilot"])
    }

    fn head(&self) -> String {
        git(&self.0.dir, &["rev-parse", "refs/pull/7/head"])
    }

    fn answer(&self, path: &str) -> Option<Value> {
        let path = path.strip_prefix("repos/o/r/")?;
        let path = path.split('?').next()?;
        if let Some(commit) = path.strip_prefix("git/commits/") {
            let line = git(&self.0.dir, &["rev-list", "--parents", "-n1", commit]);
            let parents: Vec<Value> = line.split(' ').skip(1).map(|p| json!({"sha": p})).collect();
            return Some(json!({"sha": commit, "parents": parents}));
        }
        let head = self.head();
        if path == format!("commits/{head}/check-runs") {
            return Some(
                json!({"check_runs": [{"id": 1, "name": "gate", "app": {"id": 15368},
                "head_sha": head, "status": "completed", "conclusion": "success"}]}),
            );
        }
        if path.ends_with("/check-runs") {
            return Some(json!({"check_runs": []}));
        }
        let merged = self.0.merged.borrow().clone();
        match path {
            "rules/branches/pilot" => Some(json!([{"type": "required_status_checks",
                "parameters": {"strict_required_status_checks_policy": true}}])),
            "git/ref/heads/pilot" => {
                let sha = self.0.lagging.borrow().clone();
                let sha = sha.unwrap_or_else(|| self.tip());
                Some(json!({"ref": "refs/heads/pilot", "object": {"type": "commit", "sha": sha}}))
            }
            "pulls/7" => Some(
                json!({"number": 7, "state": if merged.is_some() { "closed" } else { "open" },
                "merged": merged.is_some(), "draft": false, "user": {"login": "author"},
                "base": {"ref": "pilot"}, "head": {"sha": head},
                "mergeable_state": "clean", "merge_commit_sha": merged}),
            ),
            "pulls/7/reviews" => Some(
                json!([{"id": 1, "user": {"login": *self.0.reviewer.borrow()},
                "commit_id": head, "state": "APPROVED"}]),
            ),
            _ => None,
        }
    }
}

impl Fetch for Forge {
    fn get(&self, path: &str) -> Result<Vec<u8>, FetchError> {
        let found = self.answer(path).map(|v| v.to_string().into_bytes());
        found.ok_or(FetchError {
            status: Some(404),
            message: format!("no {path}"),
        })
    }

    fn put(&self, path: &str, body: &[u8]) -> Result<Vec<u8>, FetchError> {
        assert_eq!(path, "repos/o/r/pulls/7/merge");
        self.0.sent.set(self.0.sent.get() + 1);
        let reply = self.0.reply.get();
        if reply == Reply::Refused {
            return Err(FetchError {
                status: Some(405),
                message: "not mergeable".into(),
            });
        }
        let body: Value = serde_json::from_slice(body).expect("body");
        let (tip, head) = (self.tip(), self.head());
        assert_eq!(body["sha"], json!(head), "the head is pinned");
        let tree = format!("{head}^{{tree}}");
        let commit = git(
            &self.0.dir,
            &["commit-tree", &tree, "-p", &tip, "-p", &head, "-m", "m"],
        );
        git(
            &self.0.dir,
            &["update-ref", "refs/heads/pilot", &commit, &tip],
        );
        *self.0.merged.borrow_mut() = Some(commit.clone());
        if reply == Reply::Merged {
            return Ok(json!({"merged": true, "sha": commit})
                .to_string()
                .into_bytes());
        }
        if reply == Reply::LostAndLate {
            *self.0.lagging.borrow_mut() = Some(tip);
        }
        Err(FetchError {
            status: None,
            message: "connection reset".into(),
        })
    }
}

struct Fixture {
    root: PathBuf,
    base: String,
    head: String,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Fixture {
    /// Pull request 7, one good commit on the tip of `pilot`.
    fn new() -> Self {
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!("cc-pilot-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("remote");
        std::fs::create_dir_all(dir.join("app/src")).expect("dir");
        git(&dir, &["init", "--quiet", "-b", "pilot", "."]);
        let write = |path: &str, text: &str| std::fs::write(dir.join(path), text).expect("write");
        write("Cargo.toml", "[workspace]\nmembers = [\"app\"]\n");
        write("Cargo.lock", LOCK);
        write(
            "app/Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write("app/src/lib.rs", "pub fn one() -> u32 {\n    1\n}\n");
        let commit = || {
            git(&dir, &["add", "-A"]);
            git(&dir, &["commit", "--quiet", "-m", "c"]);
            git(&dir, &["rev-parse", "HEAD"])
        };
        let base = commit();
        git(&dir, &["checkout", "--quiet", "--detach"]);
        write("app/src/lib.rs", "pub fn one() -> u32 {\n    2\n}\n");
        let head = commit();
        git(&dir, &["update-ref", "refs/pull/7/head", &head]);
        Self { root, base, head }
    }

    fn dir(&self) -> PathBuf {
        self.root.join("remote")
    }

    fn forge(&self, reply: Reply) -> Forge {
        Forge(Rc::new(State {
            dir: self.dir(),
            reviewer: RefCell::new("reviewer"),
            reply: Cell::new(reply),
            lagging: RefCell::new(None),
            merged: RefCell::new(None),
            sent: Cell::new(0),
        }))
    }

    fn book(&self) -> Book {
        Book::open(&self.root.join("book")).expect("book")
    }

    /// Validate the head once, then hand out attempts to land it.
    fn validated(&self, attempts: impl FnOnce(&mut Attempts<'_>)) {
        let mirror = Mirror::open(
            &self.root.join("mirror.git"),
            self.dir().to_str().expect("utf-8"),
            "pilot",
        )
        .expect("mirror");
        let cargo = PathBuf::from(std::env::var_os("CARGO").expect("CARGO"));
        let settings = Settings {
            repository: "o/r".into(),
            work: self.root.join("work"),
            home: self.root.join("home"),
            toolchain: cargo.parent().expect("bin").to_path_buf(),
            seed: None,
            isolation: Isolation::Trusted,
            slots: 1,
            timeout: Duration::from_secs(300),
            branch: Some("pilot".into()),
        };
        let subject = Subject {
            pr: PULL.0,
            head: self.head.clone(),
            queued_at: None,
            merged_at: None,
            base: None,
            gate: None,
        };
        let mut engine = Engine::new(&mirror, settings).expect("engine");
        engine.run(vec![subject], |_| Ok(())).expect("run");
        let passed = engine.passed(PULL.0).expect("passed").expect("promote");
        attempts(&mut Attempts {
            objects: GitCli::open(mirror.dir()).expect("objects"),
            head: GitObjectId::from_hex(1, &self.head).expect("oid"),
            passed: &passed,
        });
    }
}

struct Attempts<'a> {
    objects: GitCli,
    head: GitObjectId,
    passed: &'a Passed<'a>,
}

impl Attempts<'_> {
    fn land(&mut self, plan: &Plan, book: &mut Book, forge: &Forge) -> Result<Trace, LandError> {
        let validated = Validated {
            job: self.passed.job,
            group: self.passed.group,
            inputs: self.passed.inputs,
            evidence: &self.passed.evidence,
            logs: &self.passed.logs,
        };
        land(
            plan,
            PULL,
            &self.head,
            &validated,
            &mut self.objects,
            book,
            forge.clone(),
        )
    }
}

fn plan_with(field: &str, value: Value) -> Plan {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    let mut plan = json!({
        "schema": "continuum-pilot/v2", "repository": "o/r", "branch": "pilot",
        "pulls": [7], "starts": now - 60, "ends": now + 3600, "min_approvals": 1,
        "required_checks": [{"name": "gate", "app": 15368}],
        "approvers": ["reviewer"], "signers": ["one", "two"],
    });
    plan[field] = value;
    Plan::from_json(&plan.to_string()).expect("plan")
}

fn plan() -> Plan {
    plan_with("pulls", json!([7]))
}

fn hex(id: Option<&GitObjectId>) -> Option<String> {
    id.map(continuum_git::hex)
}

#[test]
fn a_validated_and_approved_head_lands_once() {
    let f = Fixture::new();
    let forge = f.forge(Reply::Merged);
    f.validated(|attempts| {
        let mut book = f.book();
        let trace = attempts.land(&plan(), &mut book, &forge).expect("lands");
        assert_eq!((&trace.phase, trace.pull), (&Phase::Confirmed, PULL));
        assert_eq!(hex(trace.merged.as_ref()), Some(forge.tip()));
        let parents = git(&f.dir(), &["rev-parse", "pilot^1", "pilot^2"]);
        assert_eq!(parents, format!("{}\n{}", f.base, f.head));

        let again = attempts.land(&plan(), &mut book, &forge);
        assert!(matches!(again, Err(LandError::Blocked(_))), "{again:?}");
        assert_eq!(forge.0.sent.get(), 1);
    });
}

#[test]
fn nothing_is_sent_outside_the_plan_or_for_another_head_or_reviewer() {
    let f = Fixture::new();
    let forge = f.forge(Reply::Merged);
    f.validated(|attempts| {
        let mut book = f.book();
        let mut refused = |plan: &Plan| attempts.land(plan, &mut book, &forge).expect_err("held");

        let other = refused(&plan_with("pulls", json!([8])));
        assert!(matches!(other, LandError::NotInPlan(PULL)), "{other}");
        let over = refused(&plan_with("ends", json!(plan().starts + 1)));
        assert!(
            matches!(&over, LandError::Blocked(b) if b == &[Block::OutsideWindow]),
            "{over}"
        );
        // Approved, but by nobody the plan trusts.
        *forge.0.reviewer.borrow_mut() = "stranger";
        let stranger = refused(&plan());
        assert!(matches!(stranger, LandError::NoApprover), "{stranger}");
        *forge.0.reviewer.borrow_mut() = "reviewer";

        // Pushed again after validation, also with everything green.
        let tree = format!("{}^{{tree}}", f.head);
        let pushed = git(&f.dir(), &["commit-tree", &tree, "-p", &f.base, "-m", "n"]);
        git(&f.dir(), &["update-ref", "refs/pull/7/head", &pushed]);
        let LandError::Blocked(blocks) = refused(&plan()) else {
            panic!("not held")
        };
        let pushed = GitObjectId::from_hex(1, &pushed).expect("oid");
        assert!(blocks.contains(&Block::Held(Hold::StaleHead(pushed))));
        git(&f.dir(), &["update-ref", "refs/pull/7/head", &f.head]);

        // The branch moved after validation.
        let moved = git(&f.dir(), &["commit-tree", &tree, "-p", &f.base, "-m", "o"]);
        git(&f.dir(), &["update-ref", "refs/heads/pilot", &moved]);
        let LandError::Blocked(blocks) = refused(&plan()) else {
            panic!("not held")
        };
        assert_eq!(blocks, [Block::NotOnTip]);
        assert_eq!(forge.0.sent.get(), 0);
    });
}

#[test]
fn a_lost_answer_is_settled_by_reading_and_never_by_sending_again() {
    let f = Fixture::new();
    let forge = f.forge(Reply::LostAndLate);
    f.validated(|attempts| {
        let mut book = f.book();
        let trace = attempts.land(&plan(), &mut book, &forge).expect("asked");
        assert_ne!(trace.phase, Phase::Confirmed);
        assert_eq!(trace.merged, None);

        // A new process finds GitHub merged it but the branch still lags.
        drop(book);
        let mut book = f.book();
        let waits = book.settle(&plan(), &mut attempts.objects, &forge);
        assert!(
            matches!(waits, Err(LandError::Unsettled(PULL))),
            "{waits:?}"
        );
        *forge.0.lagging.borrow_mut() = None;
        book.settle(&plan(), &mut attempts.objects, &forge)
            .expect("settled");
        assert_eq!(forge.0.sent.get(), 1);
    });

    let f = Fixture::new();
    let forge = f.forge(Reply::Lost);
    f.validated(|attempts| {
        let trace = attempts.land(&plan(), &mut f.book(), &forge);
        let trace = trace.expect("lands");
        assert_eq!(trace.phase, Phase::Confirmed);
        assert_eq!(hex(trace.merged.as_ref()), Some(forge.tip()));
    });
}

#[test]
fn a_refused_merge_can_be_tried_again_later() {
    let f = Fixture::new();
    let forge = f.forge(Reply::Refused);
    f.validated(|attempts| {
        let mut book = f.book();
        let trace = attempts.land(&plan(), &mut book, &forge).expect("asked");
        assert_eq!(trace.merged, None);
        assert_eq!(forge.tip(), f.base, "nothing moved");

        // Other bounds may not reuse this pilot's book.
        let other = plan_with("approvers", json!(["reviewer", "second"]));
        let other = attempts.land(&other, &mut book, &forge);
        assert!(matches!(other, Err(LandError::OtherPlan)), "{other:?}");

        forge.0.reply.set(Reply::Merged);
        let trace = attempts.land(&plan(), &mut book, &forge).expect("lands");
        assert_eq!(trace.phase, Phase::Confirmed);
        assert_eq!(forge.0.sent.get(), 2);
    });
}
