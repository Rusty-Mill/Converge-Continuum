//! Mainline capture and signals over canned GitHub responses.

use continuum_history::capture::{Error, Fetch, PER_PAGE};
use continuum_history::dataset;
use continuum_history::mainline::{
    self, Breakage, Check, Dataset, Gap, Outcome, Recovery, Request, RevertedBy, outcomes,
};
use continuum_history::time::{self, DAY, Ts};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::{fs, process};

const REPO: &str = "o/r";
const HOUR: Ts = 3600;

fn start() -> Ts {
    time::parse("2026-12-07T00:00:00Z").expect("test time")
}

/// A 40-digit SHA that starts with `n`.
fn sha(n: u32) -> String {
    format!("{n:08x}{}", "0".repeat(32))
}

/// A branch history and its runs, served as GitHub would.
struct Fake {
    commits: Vec<Value>,
    runs: Vec<Value>,
    jobs: BTreeMap<u64, Value>,
    tip: String,
    captured_at: Ts,
}

impl Fake {
    /// Starts from revision 0, which predates the window and is never listed.
    fn new() -> Self {
        Fake {
            commits: Vec::new(),
            runs: Vec::new(),
            jobs: BTreeMap::new(),
            tip: sha(0),
            captured_at: start() + DAY,
        }
    }

    fn commit(&mut self, n: u32, parents: &[u32], at: Ts, message: &str) {
        self.commits.push(json!({
            "sha": sha(n),
            "parents": parents.iter().map(|p| json!({"sha": sha(*p)})).collect::<Vec<_>>(),
            "commit": {
                "message": message,
                "author": {"name": "SECRET"},
                "committer": {"name": "SECRET", "date": time::format(at)},
            },
        }));
    }

    /// Lands revision `n`, `n` hours into the window, on `n - 1`.
    fn land(&mut self, n: u32, message: &str) {
        self.commit(n, &[n - 1], start() + Ts::from(n) * HOUR, message);
        self.tip = sha(n);
    }

    fn run(&mut self, id: u64, on: u32, attempt: u32, conclusion: Option<&str>) {
        let at = start() + Ts::from(on) * HOUR;
        self.runs.push(json!({
            "id": id, "workflow_id": 1, "head_sha": sha(on), "run_attempt": attempt,
            "created_at": time::format(at), "updated_at": time::format(at + 60),
            "conclusion": conclusion,
        }));
    }

    /// A failed run whose only job has these step conclusions.
    fn failed_run(&mut self, id: u64, on: u32, steps: &[&str]) {
        self.run(id, on, 1, Some("failure"));
        let steps: Vec<Value> = steps.iter().map(|c| json!({"conclusion": c})).collect();
        self.jobs.insert(
            id,
            json!({"total_count": 1, "jobs": [{"conclusion": "failure", "steps": steps}]}),
        );
    }

    /// Lands 1..=N with one run each: `+` passed, `-` failed, `.` no run.
    fn history(pattern: &str) -> Self {
        let mut f = Fake::new();
        for (n, c) in (1u32..).zip(pattern.chars()) {
            f.land(n, "work");
            match c {
                '+' => f.run(u64::from(n), n, 1, Some("success")),
                '-' => f.failed_run(u64::from(n), n, &["success", "failure"]),
                _ => {}
            }
        }
        f
    }

    fn capture(&self) -> Result<mainline::Capture, Error> {
        let req = Request {
            dataset: "test".into(),
            repo: REPO.into(),
            branch: "main".into(),
            window_start: start(),
            follow_up_days: 1,
            captured_at: self.captured_at,
        };
        mainline::capture(self, &req)
    }

    fn outcomes(&self) -> Vec<Outcome> {
        outcomes(&self.capture().expect("capture").dataset)
    }
}

impl Fetch for Fake {
    fn get(&self, path: &str) -> Result<Vec<u8>, String> {
        let first = path.ends_with("&page=1");
        let body = if path == format!("repos/{REPO}/git/ref/heads/main") {
            json!({"object": {"sha": self.tip}})
        } else if path.starts_with(&format!("repos/{REPO}/commits?sha={}&since=", self.tip)) {
            let page: usize = path
                .rsplit_once('=')
                .and_then(|(_, n)| n.parse().ok())
                .ok_or("page")?;
            Value::Array(
                self.commits
                    .iter()
                    .skip((page - 1) * PER_PAGE)
                    .take(PER_PAGE)
                    .cloned()
                    .collect(),
            )
        } else if path == format!("repos/{REPO}/git/commits/{}", sha(0)) {
            json!({"committer": {"date": time::format(start() - 1)}})
        } else if path.contains("/git/commits/") {
            json!({"committer": {"date": time::format(start() + 1)}})
        } else if path.contains("/actions/runs?event=push&branch=main&created=") {
            let day = path.contains(&format!("created={}", time::format(start())));
            let runs = if day && first { &self.runs[..] } else { &[] };
            json!({"total_count": runs.len(), "workflow_runs": runs})
        } else {
            let id = path
                .strip_prefix(&format!("repos/{REPO}/actions/runs/"))
                .and_then(|p| p.split('/').next()?.parse().ok())
                .ok_or_else(|| format!("no route {path}"))?;
            self.jobs.get(&id).cloned().ok_or("no jobs")?
        };
        Ok(body.to_string().into_bytes())
    }
}

fn recovery(landing: usize, by_revert: bool, hours: Ts) -> Breakage {
    Breakage::New(Ok(Recovery {
        landing,
        by_revert,
        landing_gap: hours * HOUR,
    }))
}

#[test]
fn a_red_streak_is_one_new_failure_recovered_by_the_next_green_landing() {
    let o = Fake::history("+--+").outcomes();
    let checks: Vec<Check> = o.iter().map(|o| o.check).collect();
    assert_eq!(
        checks,
        [Check::Passed, Check::Failed, Check::Failed, Check::Passed]
    );
    assert_eq!(o[0].breakage, Breakage::None);
    assert_eq!(o[1].breakage, recovery(3, false, 2));
    assert_eq!(o[2].breakage, Breakage::AlreadyRed);
    assert_eq!(o[1].runs, [2]);
}

#[test]
fn a_red_landing_without_a_known_predecessor_or_recovery_is_missing_not_guessed() {
    // The first landing's predecessor is outside the dataset; the third's had no run.
    let o = Fake::history("-.-+-").outcomes();
    let unknown = Breakage::Missing(Gap::PredecessorUnobserved);
    assert_eq!(o[0].breakage, unknown);
    assert_eq!(o[1].check, Check::Missing(Gap::NoRun));
    assert_eq!(o[1].breakage, Breakage::Missing(Gap::NoRun));
    assert_eq!(o[2].breakage, unknown);
    assert_eq!(o[4].breakage, Breakage::New(Err(Gap::StillRed)));
}

#[test]
fn runs_that_prove_nothing_leave_ci_missing() {
    let mut f = Fake::history("........");
    f.failed_run(1, 1, &[]);
    f.run(2, 2, 1, None);
    f.run(3, 3, 1, Some("cancelled"));
    f.run(4, 4, 1, Some("timed_out"));
    f.run(5, 5, 1, Some("skipped"));
    f.run(6, 6, 2, Some("success"));
    // A pass beside an unfinished run is not a pass; a failed step decides either way.
    f.run(7, 7, 1, Some("success"));
    f.run(8, 7, 1, None);
    f.run(9, 8, 1, None);
    f.failed_run(10, 8, &["failure"]);
    let checks: Vec<Check> = f.outcomes().iter().map(|o| o.check).collect();
    assert_eq!(
        checks,
        [
            Check::Missing(Gap::NoStepFailed),
            Check::Missing(Gap::RunUnfinished),
            Check::Missing(Gap::Inconclusive),
            Check::Missing(Gap::Inconclusive),
            Check::Missing(Gap::NoRun),
            Check::PassedOnRerun,
            Check::Missing(Gap::RunUnfinished),
            Check::Failed,
        ]
    );
}

#[test]
fn a_revert_names_the_landing_that_brought_the_commit_in() {
    let mut f = Fake::new();
    f.land(1, "Add a (#41)");
    f.run(1, 1, 1, Some("success"));
    // Landing 2 merges commits 100 and 101.
    f.commit(100, &[1], start() + HOUR, "part one");
    f.commit(101, &[100], start() + HOUR, "part two");
    f.commit(
        2,
        &[1, 101],
        start() + 2 * HOUR,
        "Merge pull request #42 from o/b",
    );
    f.failed_run(2, 2, &["failure"]);
    // Landing 3 merges a commit that reverts 100 by abbreviated SHA.
    let revert = format!("Back out\n\nThis reverts commit {}.", &sha(100)[..9]);
    f.commit(102, &[2], start() + 2 * HOUR, &revert);
    f.commit(
        3,
        &[2, 102],
        start() + 3 * HOUR,
        "Merge pull request #43 from o/c",
    );
    f.run(3, 3, 1, Some("success"));
    f.land(4, "Revert \"Add a (#41)\" (#44)\n\nReverts o/r#41");
    let o = f.outcomes();
    let by = |landing, commit| {
        Ok(vec![RevertedBy {
            landing,
            commit: sha(commit),
        }])
    };
    assert_eq!(o[0].reverted, by(3, 4));
    assert_eq!(o[1].reverted, by(2, 102));
    assert_eq!(o[1].breakage, recovery(2, true, 1));
    assert!(o.iter().all(|o| o.unlinked_reverts == 0));
}

#[test]
fn a_commit_naming_one_landing_by_sha_and_by_pr_reverts_it_once() {
    let mut f = Fake::new();
    f.land(1, "Add a (#41)");
    let both = format!("Undo\n\nThis reverts commit {}.\n\nReverts #41", sha(1));
    f.land(2, &both);
    let want = RevertedBy {
        landing: 1,
        commit: sha(2),
    };
    assert_eq!(f.outcomes()[0].reverted, Ok(vec![want]));
}

#[test]
fn a_revert_inside_one_landing_is_no_regression_and_an_unknown_target_is_counted() {
    let mut f = Fake::new();
    f.land(1, "base");
    f.commit(100, &[1], start() + HOUR, "try");
    let revert = format!("Revert \"try\"\n\nThis reverts commit {}.", sha(100));
    f.commit(101, &[100], start() + HOUR, &revert);
    f.commit(2, &[1, 101], start() + 2 * HOUR, "Merge branch");
    f.tip = sha(2);
    f.land(3, &format!("This reverts commit {}.", sha(999)));
    f.land(4, "Revert \"something\"");
    f.captured_at = start() + 30 * DAY;
    let o = f.outcomes();
    assert!(o.iter().all(|o| o.reverted == Ok(Vec::new())));
    let unlinked: Vec<usize> = o.iter().map(|o| o.unlinked_reverts).collect();
    assert_eq!(unlinked, [0, 0, 1, 1]);
}

#[test]
fn no_revert_reads_as_none_only_after_the_follow_up_window() {
    let mut f = Fake::history("++");
    // Landing 1 is exactly one day old at the capture; landing 2 is younger.
    f.captured_at = start() + HOUR + DAY;
    let o = f.outcomes();
    assert_eq!(o[0].reverted, Ok(Vec::new()));
    assert_eq!(o[1].reverted, Err(Gap::FollowUpOpen));
}

#[test]
fn capture_pages_counts_foreign_runs_and_keeps_no_message() {
    let mut f = Fake::new();
    for n in 1..=PER_PAGE as u32 + 1 {
        f.commit(n, &[n - 1], start() + Ts::from(n), "SECRET work");
        f.tip = sha(n);
    }
    f.run(1, 1, 1, Some("success"));
    f.run(2, 5000, 1, Some("success"));
    let cap = f.capture().expect("capture");
    let d = &cap.dataset;
    assert_eq!(d.landings.len(), PER_PAGE + 1);
    assert_eq!((d.runs.len(), d.manifest.unlinked_runs), (1, 1));
    assert_eq!(d.manifest.pages.len(), cap.raw.len());
    let dir = temp("roundtrip");
    let mut written = d.clone();
    written.write(&dir).expect("write");
    let loaded = Dataset::load(&dir).expect("load");
    let text: String = ["manifest.json", mainline::LANDINGS, mainline::RUNS]
        .iter()
        .map(|f| fs::read_to_string(dir.join(f)).expect("read"))
        .collect();
    fs::remove_dir_all(&dir).expect("clean");
    assert_eq!(loaded, written);
    assert!(!text.contains("SECRET"));
}

#[test]
fn a_hole_in_the_mainline_listing_is_refused() {
    let mut f = Fake::history("+++");
    f.commits.remove(1);
    let err = f.capture().err().expect("refused");
    assert!(
        matches!(err, Error::Dataset(dataset::Error::Inconsistent(_))),
        "{err}"
    );
}

#[test]
fn a_tampered_record_file_is_refused() {
    let mut d = Fake::history("+-").capture().expect("capture").dataset;
    let dir = temp("tamper");
    d.write(&dir).expect("write");
    let path = dir.join(mainline::RUNS);
    let text = fs::read_to_string(&path).expect("read");
    fs::write(&path, text.replace("failure", "success")).expect("write");
    let err = Dataset::load(&dir).expect_err("refused");
    fs::remove_dir_all(&dir).expect("clean");
    assert!(matches!(err, dataset::Error::Digest { .. }), "{err}");
}

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("continuum-mainline-{name}-{}", process::id()));
    let _ = fs::remove_dir_all(&dir);
    dir
}
