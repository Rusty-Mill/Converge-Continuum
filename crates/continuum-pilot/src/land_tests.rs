//! Here and not in `tests/`, because only this crate can make a [`Site`] in other
//! places than the operator's. Landings from end to end: a real local repository stands in for GitHub's,
//! the shadow engine validates the head, and the merge request makes the merge
//! commit GitHub would.

use crate::land::{Validated, land};
use crate::site::private;
#[cfg(unix)]
use crate::site::{owned, protected};
use crate::{Block, Book, LandError, SignError, Signed, Site};
use continuum_git::GitCli;
use continuum_kernel::GitObjectId;
use continuum_merge::{Fetch, FetchError, Hold, PullNumber, Trace};
use continuum_promotion::Phase;
use continuum_shadow::Inert;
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
pub(crate) const PULL: PullNumber = PullNumber(7);
const LOCK: &str = "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n";

pub(crate) fn git(dir: &Path, args: &[&str]) -> String {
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

fn keygen(args: &[&str]) {
    let out = Command::new("ssh-keygen").args(args).output();
    let out = out.expect("ssh-keygen");
    assert!(out.status.success(), "ssh-keygen {args:?}: {out:?}");
}

/// The `cargo` that runs this test, and its `rustc`.
pub(crate) fn toolchain() -> PathBuf {
    let cargo = PathBuf::from(std::env::var_os("CARGO").expect("CARGO"));
    cargo.parent().expect("bin").to_path_buf()
}

/// What GitHub does with the merge request.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Reply {
    Merged,
    /// It merges, but the answer is lost.
    Lost,
    /// As `Lost`, and the branch still reads as it was for a while.
    LostAndLate,
    /// No answer, and it has not merged yet.
    Delayed,
    Refused,
}

/// Something to do after this many more reads.
type Later = (usize, Box<dyn Fn()>);

/// GitHub's REST API over the repository in `dir`.
pub(crate) struct State {
    pub(crate) dir: PathBuf,
    pub(crate) reviewer: RefCell<&'static str>,
    /// The trusted approval is gone, and a stranger's there, after this many
    /// more reads of the reviews.
    pub(crate) trusted_reads: Cell<Option<usize>>,
    pub(crate) reply: Cell<Reply>,
    /// Somebody else lands after this many more reads of the branch.
    pub(crate) moves_after: Cell<Option<usize>>,
    /// What else happens on the machine meanwhile.
    pub(crate) meanwhile: RefCell<Option<Later>>,
    /// What branch reads answer while they lag.
    pub(crate) lagging: RefCell<Option<String>>,
    pub(crate) merged: RefCell<Option<String>>,
    pub(crate) closed: Cell<bool>,
    pub(crate) sent: Cell<usize>,
}

#[derive(Clone)]
pub(crate) struct Forge(pub(crate) Rc<State>);

impl Forge {
    pub(crate) fn tip(&self) -> String {
        git(&self.0.dir, &["rev-parse", "refs/heads/pilot"])
    }

    fn head(&self) -> String {
        git(&self.0.dir, &["rev-parse", "refs/pull/7/head"])
    }

    fn move_the_branch_in_time(&self) {
        let left = self.0.moves_after.take();
        if left == Some(0) {
            let tip = self.tip();
            let make = ["commit-tree", "pilot^{tree}", "-p", &tip, "-m", "other"];
            let other = git(&self.0.dir, &make);
            git(&self.0.dir, &["update-ref", "refs/heads/pilot", &other]);
        }
        self.0.moves_after.set(left.and_then(|n| n.checked_sub(1)));
    }

    /// GitHub's merge takes effect. The tip before it, and the merge commit.
    fn merge(&self) -> (String, String) {
        let (tip, head) = (self.tip(), self.head());
        let tree = format!("{head}^{{tree}}");
        let merge = ["commit-tree", &tree, "-p", &tip, "-p", &head, "-m", "m"];
        let commit = git(&self.0.dir, &merge);
        git(
            &self.0.dir,
            &["update-ref", "refs/heads/pilot", &commit, &tip],
        );
        *self.0.merged.borrow_mut() = Some(commit.clone());
        (tip, commit)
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
        if path == "pulls/7/reviews"
            && let Some(left) = self.0.trusted_reads.get()
        {
            self.0.trusted_reads.set(left.checked_sub(1));
            if left == 0 {
                *self.0.reviewer.borrow_mut() = "stranger";
            }
        }
        let merged = self.0.merged.borrow().clone();
        match path {
            "rules/branches/pilot" => Some(json!([{"type": "required_status_checks",
                "parameters": {"strict_required_status_checks_policy": true}}])),
            "git/ref/heads/pilot" => {
                self.move_the_branch_in_time();
                let sha = self.0.lagging.borrow().clone();
                let sha = sha.unwrap_or_else(|| self.tip());
                Some(json!({"ref": "refs/heads/pilot", "object": {"type": "commit", "sha": sha}}))
            }
            "pulls/7" => Some(
                json!({"number": 7, "state": if merged.is_some() || self.0.closed.get() { "closed" } else { "open" },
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
        let meanwhile = self.0.meanwhile.take();
        *self.0.meanwhile.borrow_mut() = match meanwhile {
            Some((0, act)) => {
                act();
                None
            }
            left => left.map(|(n, act)| (n - 1, act)),
        };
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
        assert_eq!(body["sha"], json!(self.head()), "the head is pinned");
        if reply != Reply::Delayed {
            let (tip, commit) = self.merge();
            if reply == Reply::Merged {
                return Ok(json!({"merged": true, "sha": commit})
                    .to_string()
                    .into_bytes());
            }
            if reply == Reply::LostAndLate {
                *self.0.lagging.borrow_mut() = Some(tip);
            }
        }
        Err(FetchError {
            status: None,
            message: "connection reset".into(),
        })
    }
}

pub(crate) struct Fixture {
    pub(crate) root: PathBuf,
    pub(crate) base: String,
    pub(crate) head: String,
    pub(crate) now: u64,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Fixture {
    /// Pull request 7, one good commit on the tip of `pilot`.
    pub(crate) fn new() -> Self {
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!("cc-pilot-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("host/o/r");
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
        // The operator's side: who may sign, and where journals are kept.
        let books = root.join("books");
        std::fs::create_dir(&books).expect("books");
        #[cfg(unix)]
        {
            let private = std::os::unix::fs::PermissionsExt::from_mode(0o700);
            std::fs::set_permissions(&books, private).expect("mode");
        }
        // Whatever the umask.
        #[cfg(unix)]
        {
            let private = std::os::unix::fs::PermissionsExt::from_mode(0o755);
            std::fs::set_permissions(&root, private).expect("mode");
        }
        let mut allowed = String::new();
        for who in ["one", "two"] {
            let key = root.join(who);
            let path = key.to_str().expect("utf-8");
            keygen(&["-q", "-t", "ed25519", "-N", "", "-C", who, "-f", path]);
            let public = std::fs::read_to_string(root.join(format!("{who}.pub"))).expect("key");
            allowed += &format!("{who} {public}");
        }
        std::fs::write(root.join("allowed_signers"), allowed).expect("signers");
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let now = now.expect("clock").as_secs();
        Self {
            root,
            base,
            head,
            now,
        }
    }

    pub(crate) fn dir(&self) -> PathBuf {
        self.root.join("host/o/r")
    }

    pub(crate) fn forge(&self, reply: Reply) -> Forge {
        Forge(Rc::new(State {
            dir: self.dir(),
            reviewer: RefCell::new("reviewer"),
            trusted_reads: Cell::new(None),
            reply: Cell::new(reply),
            moves_after: Cell::new(None),
            meanwhile: RefCell::new(None),
            lagging: RefCell::new(None),
            merged: RefCell::new(None),
            closed: Cell::new(false),
            sent: Cell::new(0),
        }))
    }

    fn book(&self) -> Book {
        self.signed().book().expect("book")
    }

    pub(crate) fn site(&self) -> Site {
        Site {
            signers: self.root.join("allowed_signers"),
            active: self.root.join("active"),
            guard: private,
            books: self.root.join("books"),
            toolchain: toolchain(),
            keygen: "ssh-keygen".into(),
        }
    }

    pub(crate) fn signed(&self) -> Signed {
        self.signed_with("pulls", json!([7]))
    }

    pub(crate) fn signed_with(&self, field: &str, value: Value) -> Signed {
        let path = self.root.join("plan.json");
        std::fs::write(&path, self.plan_with(field, value)).expect("plan");
        self.sign(&path, "one", "converge-pilot");
        let signed = self.site().signed(&path).expect("signed");
        self.activate(signed)
    }

    fn activate(&self, signed: Signed) -> Signed {
        let Err(SignError::Inactive(path, digest)) = signed.active() else {
            return signed;
        };
        std::fs::write(&path, format!("{digest}  plan.json\n")).expect("active");
        #[cfg(unix)]
        {
            let mode = std::os::unix::fs::PermissionsExt::from_mode(0o644);
            std::fs::set_permissions(&path, mode).expect("mode");
        }
        signed
    }

    /// Sign the plan at `path` with the key of `who`.
    fn sign(&self, path: &Path, who: &str, namespace: &str) {
        let key = self.root.join(who);
        let key = key.to_str().expect("utf-8");
        let _ = std::fs::remove_file(path.with_extension("json.sig"));
        let plan = path.to_str().expect("utf-8");
        keygen(&["-Y", "sign", "-q", "-n", namespace, "-f", key, plan]);
    }

    fn plan_with(&self, field: &str, value: Value) -> String {
        let mut plan = json!({
            "schema": "continuum-pilot/v3", "repository": "o/r", "branch": "pilot",
            "from": self.base, "pulls": [7], "starts": self.now - 60,
            "ends": self.now + 3600, "min_approvals": 1,
            "required_checks": [{"name": "gate", "app": 15368}],
            "approvers": ["reviewer"], "signer": "one",
        });
        plan[field] = value;
        plan.to_string()
    }

    /// Validate the head once, then hand out attempts to land it.
    fn validated(&self, attempts: impl FnOnce(&mut Attempts<'_>)) {
        let mirror = Mirror::open(
            &self.root.join("mirror.git"),
            self.dir().to_str().expect("utf-8"),
            "pilot",
        )
        .expect("mirror");
        let settings = Settings {
            repository: "o/r".into(),
            work: self.root.join("work"),
            home: self.root.join("home"),
            toolchain: toolchain(),
            seed: None,
            isolation: Isolation::Trusted,
            inert: Inert::default(),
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
    fn land(&mut self, book: &mut Book, forge: &Forge) -> Result<Trace, LandError> {
        let validated = Validated {
            job: self.passed.job,
            group: self.passed.group,
            inputs: self.passed.inputs,
            evidence: &self.passed.evidence,
            logs: &self.passed.logs,
        };
        land(PULL, &self.head, &validated, &mut self.objects, book, forge)
    }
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
        let trace = attempts.land(&mut book, &forge).expect("lands");
        assert_eq!((&trace.phase, trace.pull), (&Phase::Confirmed, PULL));
        assert_eq!(hex(trace.merged.as_ref()), Some(forge.tip()));
        let parents = git(&f.dir(), &["rev-parse", "pilot^1", "pilot^2"]);
        assert_eq!(parents, format!("{}\n{}", f.base, f.head));

        let again = attempts.land(&mut book, &forge);
        assert!(matches!(again, Err(LandError::Blocked(_))), "{again:?}");
        assert_eq!(forge.0.sent.get(), 1);
    });
}

#[test]
fn nothing_is_sent_outside_the_plan_or_for_another_head_or_reviewer() {
    let f = Fixture::new();
    let forge = f.forge(Reply::Merged);
    f.validated(|attempts| {
        let mut refused = |plan: Signed| {
            let mut book = plan.book().expect("nothing is recorded yet");
            attempts.land(&mut book, &forge).expect_err("held")
        };

        let other = refused(f.signed_with("pulls", json!([8])));
        assert!(matches!(other, LandError::NotInPlan(PULL)), "{other}");
        let over = refused(f.signed_with("ends", json!(f.now - 59)));
        assert!(
            matches!(&over, LandError::Blocked(b) if b == &[Block::OutsideWindow]),
            "{over}"
        );
        // Approved, but by nobody the plan trusts.
        *forge.0.reviewer.borrow_mut() = "stranger";
        let stranger = refused(f.signed());
        let none = Block::Held(Hold::Approvals { have: 0, need: 1 });
        assert!(
            matches!(&stranger, LandError::Blocked(b) if b == &[none]),
            "{stranger}"
        );
        *forge.0.reviewer.borrow_mut() = "reviewer";

        // Pushed again after validation, also with everything green.
        let tree = format!("{}^{{tree}}", f.head);
        let pushed = git(&f.dir(), &["commit-tree", &tree, "-p", &f.base, "-m", "n"]);
        git(&f.dir(), &["update-ref", "refs/pull/7/head", &pushed]);
        let LandError::Blocked(blocks) = refused(f.signed()) else {
            panic!("not held")
        };
        let pushed = GitObjectId::from_hex(1, &pushed).expect("oid");
        assert!(blocks.contains(&Block::Held(Hold::StaleHead(pushed))));
        git(&f.dir(), &["update-ref", "refs/pull/7/head", &f.head]);

        // The branch moved after validation.
        let moved = git(&f.dir(), &["commit-tree", &tree, "-p", &f.base, "-m", "o"]);
        git(&f.dir(), &["update-ref", "refs/heads/pilot", &moved]);
        let LandError::Blocked(blocks) = refused(f.signed()) else {
            panic!("not held")
        };
        assert_eq!(blocks, [Block::NotOnTip, Block::Spent]);
        assert_eq!(forge.0.sent.get(), 0);
    });
}

#[test]
fn an_approval_dismissed_after_the_grant_stops_the_merge() {
    let f = Fixture::new();
    let forge = f.forge(Reply::Merged);
    f.validated(|attempts| {
        let mut book = f.book();
        // The check, the grant, the preparation and the merge each read once.
        for reads in 0..4 {
            *forge.0.reviewer.borrow_mut() = "reviewer";
            forge.0.trusted_reads.set(Some(reads));
            let held = attempts.land(&mut book, &forge);
            assert!(held.is_err(), "after {reads}: {held:?}");
            assert_eq!(*forge.0.reviewer.borrow(), "stranger", "all were read");
            assert_eq!(forge.0.sent.get(), 0);
        }
        *forge.0.reviewer.borrow_mut() = "reviewer";
        let trace = attempts.land(&mut book, &forge).expect("lands");
        assert_eq!(trace.phase, Phase::Confirmed);
    });
}

#[test]
fn a_lost_answer_is_settled_by_reading_and_never_by_sending_again() {
    let f = Fixture::new();
    let forge = f.forge(Reply::LostAndLate);
    f.validated(|attempts| {
        let mut book = f.book();
        let trace = attempts.land(&mut book, &forge).expect("asked");
        assert_ne!(trace.phase, Phase::Confirmed);
        assert_eq!(trace.merged, None);

        // A new process finds GitHub merged it but the branch still lags.
        drop(book);
        let mut book = f.book();
        let waits = book.settle(&mut attempts.objects, &forge);
        assert!(
            matches!(waits, Err(LandError::Unsettled(PULL))),
            "{waits:?}"
        );
        *forge.0.lagging.borrow_mut() = None;
        book.settle(&mut attempts.objects, &forge).expect("settled");
        assert_eq!(forge.0.sent.get(), 1);
    });

    let f = Fixture::new();
    let forge = f.forge(Reply::Lost);
    f.validated(|attempts| {
        let trace = attempts.land(&mut f.book(), &forge);
        let trace = trace.expect("lands");
        assert_eq!(trace.phase, Phase::Confirmed);
        assert_eq!(hex(trace.merged.as_ref()), Some(forge.tip()));
    });
}

/// A request without an answer may merge at any later time, so an open pull
/// request at an unmoved tip does not count as "it did nothing".
#[test]
fn a_merge_still_on_its_way_stops_everything_until_it_cannot_happen() {
    for closed in [false, true] {
        let f = Fixture::new();
        let forge = f.forge(Reply::Delayed);
        f.validated(|attempts| {
            let mut book = f.book();
            let trace = attempts.land(&mut book, &forge).expect("asked");
            assert_eq!(trace.merged, None);
            for _ in 0..2 {
                drop(book);
                book = f.book();
                let waits = attempts.land(&mut book, &forge);
                assert!(
                    matches!(waits, Err(LandError::Unsettled(PULL))),
                    "{waits:?}"
                );
            }
            if closed {
                forge.0.closed.set(true);
            } else {
                forge.merge();
            }
            book.settle(&mut attempts.objects, &forge).expect("settled");
            assert_eq!(forge.0.sent.get(), 1, "never sent again");
        });
    }
}

#[test]
fn a_refused_merge_can_be_tried_again_later() {
    let f = Fixture::new();
    let forge = f.forge(Reply::Refused);
    f.validated(|attempts| {
        let mut book = f.book();
        let trace = attempts.land(&mut book, &forge).expect("asked");
        assert_eq!(trace.merged, None);
        assert_eq!(forge.tip(), f.base, "nothing moved");

        // A longer window or other pull requests may not reuse this book.
        drop(book);
        for (field, value) in [("ends", json!(f.now + 7200)), ("pulls", json!([7, 8]))] {
            let other = f.signed_with(field, value);
            let other = other.book().err();
            assert!(matches!(other, Some(LandError::OtherPlan)), "{other:?}");
        }
        let mut book = f.book();

        forge.0.reply.set(Reply::Merged);
        let trace = attempts.land(&mut book, &forge).expect("lands");
        assert_eq!(trace.phase, Phase::Confirmed);
        assert_eq!(forge.0.sent.get(), 2);
    });
}

#[test]
fn a_plan_counts_only_with_its_signers_signature_of_its_exact_bytes() {
    let f = Fixture::new();
    let signed = f.signed();
    let path = f.root.join("plan.json");
    let refused = || f.site().signed(&path).expect_err("refused");
    let unsigned = || matches!(refused(), SignError::Unsigned(who, _) if who.as_str() == "one");

    // Any change after signing, even one that reads as the same plan.
    let text = std::fs::read_to_string(&path).expect("plan");
    std::fs::write(&path, format!("{text}\n")).expect("write");
    assert!(unsigned(), "{}", refused());
    std::fs::write(&path, &text).expect("write");
    let again = f.site().signed(&path).expect("signed");
    assert_eq!(again.plan(), signed.plan());

    // Another trusted person's key, a signature for another purpose, none at all.
    f.sign(&path, "two", "converge-pilot");
    assert!(unsigned(), "{}", refused());
    f.sign(&path, "one", "git");
    assert!(unsigned(), "{}", refused());
    std::fs::remove_file(f.root.join("plan.json.sig")).expect("remove");
    assert!(unsigned(), "{}", refused());
}

#[test]
fn a_branch_has_one_journal_and_a_lost_one_is_not_replaced() {
    let f = Fixture::new();
    let book = f.book();
    let second = f.signed().book().err();
    assert!(matches!(second, Some(LandError::Failed(_))), "it is locked");
    drop(book);
    // GitHub reads this as the same repository.
    f.signed_with("repository", json!("O/R"))
        .book()
        .expect("nothing is recorded yet");
    let books = f.root.join("books");
    assert_eq!(std::fs::read_dir(&books).expect("books").count(), 1);

    std::fs::remove_dir_all(&books).expect("remove");
    assert!(f.signed().book().is_err());
    assert!(!books.exists());
}

/// Keys and a journal of one's own do not pass for another site's.
#[test]
fn a_signed_plan_belongs_to_the_site_that_checked_it() {
    let (ours, theirs) = (Fixture::new(), Fixture::new());
    let signed = theirs.signed();
    let foreign = ours.site().signed(&theirs.root.join("plan.json"));
    assert!(matches!(foreign, Err(SignError::Unsigned(..))));

    drop(signed.book().expect("book"));
    let kept = |f: &Fixture| {
        std::fs::read_dir(f.root.join("books"))
            .expect("dir")
            .count()
    };
    assert_eq!((kept(&ours), kept(&theirs)), (0, 1));
}

/// Switched off, switched to another plan, or opened to others after any of the
/// reads before the merge request: it is not sent, and that is known.
#[test]
fn switching_off_works_until_the_request_is_sent() {
    let f = Fixture::new();
    let forge = f.forge(Reply::Merged);
    let active = f.root.join("active");
    type Act = fn(&Path);
    let ways: &[Act] = &[
        |path| std::fs::remove_file(path).expect("off"),
        |path| std::fs::write(path, "0".repeat(64)).expect("another plan"),
        #[cfg(unix)]
        |path| {
            let open = std::os::unix::fs::PermissionsExt::from_mode(0o666);
            std::fs::set_permissions(path, open).expect("mode");
        },
        #[cfg(unix)]
        |path| {
            let real = path.with_extension("real");
            std::fs::rename(path, &real).expect("move");
            std::os::unix::fs::symlink(&real, path).expect("link");
        },
    ];
    f.validated(|attempts| {
        let mut book = f.book();
        for reads in 0.. {
            for &way in ways {
                let path = active.clone();
                let act = Box::new(move || way(&path));
                *forge.0.meanwhile.borrow_mut() = Some((reads, act));
                let result = attempts.land(&mut book, &forge);
                if forge.0.meanwhile.take().is_some() || forge.0.sent.get() > 0 {
                    // It was sent before this read, so switching off came too late.
                    assert_eq!(result.expect("lands").phase, Phase::Confirmed);
                    assert!(reads > 10, "{reads}");
                    return;
                }
                let Err(LandError::Failed(e)) = result else {
                    panic!("after {reads} reads: {result:?}")
                };
                assert!(e.is::<SignError>(), "after {reads} reads: {e}");
                let _ = std::fs::remove_file(&active);
                f.signed().active().expect("on again");
            }
        }
    });
    assert_eq!(forge.0.sent.get(), 1);
}

#[test]
fn a_book_serves_only_the_plan_it_was_opened_with() {
    let f = Fixture::new();
    let book = f.signed_with("pulls", json!([7, 8])).book().expect("book");
    assert_eq!(book.plan().pulls, [PULL, PullNumber(8)].into());
}

#[cfg(unix)]
#[test]
fn places_that_others_can_change_are_refused() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let f = Fixture::new();
    let books = f.root.join("books");
    let open = |mode| {
        std::fs::set_permissions(&books, std::fs::Permissions::from_mode(mode)).expect("mode");
    };
    let refused = |r: Result<(), SignError>| matches!(r, Err(SignError::Unprotected(_)));

    protected(Path::new("/")).expect("root's");
    open(0o777);
    assert!(refused(owned(&books)) && refused(protected(&books)));
    assert!(f.signed().book().is_err());
    open(0o755);
    owned(&books).expect("its owner's");

    // The branch's own journal directory is a link to another one.
    drop(f.book());
    let mut entries = std::fs::read_dir(&books).expect("books");
    let journal = entries.next().expect("one").expect("entry").path();
    let elsewhere = f.root.join("elsewhere");
    std::fs::rename(&journal, &elsewhere).expect("move");
    symlink(&elsewhere, &journal).expect("link");
    assert!(refused(owned(&journal)) && refused(protected(&journal)));
    assert!(f.signed().book().is_err());
}
