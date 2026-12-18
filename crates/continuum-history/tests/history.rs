use continuum_history::capture::{self, Error, Fetch, PER_PAGE, Request};
use continuum_history::dataset::{self, Dataset};
use continuum_history::metrics::{self, Gap, Measure, Metric};
use continuum_history::model::{Attribution, Event, Kind, Pr, Run, Trigger};
use continuum_history::raw::{PinError, RawDir};
use continuum_history::report::{self, summarize};
use continuum_history::time::{self, DAY, Ts};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::{fs, process};

const REPO: &str = "o/r";

fn t(text: &str) -> Ts {
    time::parse(text).expect("test time")
}

fn start() -> Ts {
    t("2026-12-07T00:00:00Z")
}

fn request() -> Request {
    Request {
        dataset: "test".into(),
        repo: REPO.into(),
        base: "main".into(),
        window_start: start(),
        cutoff: start() + DAY,
        run_lookback_days: 0,
        captured_at: start() + 2 * DAY,
    }
}

/// Serves canned responses by exact path; unknown paths are errors.
#[derive(Default)]
struct Fake {
    routes: BTreeMap<String, Value>,
    log: RefCell<Vec<String>>,
}

impl Fake {
    fn route(&mut self, path: impl Into<String>, body: Value) {
        self.routes.insert(path.into(), body);
    }
}

impl Fetch for Fake {
    fn get(&self, path: &str) -> Result<Vec<u8>, String> {
        self.log.borrow_mut().push(path.to_owned());
        self.routes
            .get(path)
            .map(|v| v.to_string().into_bytes())
            .ok_or_else(|| format!("no route {path}"))
    }
}

fn pull(number: u64, updated: Ts, merged: Option<Ts>) -> Value {
    json!({
        "number": number,
        "created_at": time::format(start() - 3600),
        "updated_at": time::format(updated),
        "merged_at": merged.map(time::format),
        "merge_commit_sha": format!("m{number}"),
        "base": {"ref": "main"},
        "head": {"sha": format!("h{number}")},
        "body": "SECRET body text",
        "user": {"login": "someone"},
    })
}

fn pulls_path(page: u32) -> String {
    format!(
        "repos/{REPO}/pulls?state=closed&base=main&sort=updated&direction=desc&per_page={PER_PAGE}&page={page}"
    )
}

fn search_path() -> String {
    "search/issues?q=repo:o/r+is:pr+is:merged+base:main+merged:2026-12-07T00:00:00Z..2026-12-07T23:59:59Z&per_page=1".into()
}

fn timeline_path(n: u64) -> String {
    format!("repos/{REPO}/issues/{n}/timeline?per_page={PER_PAGE}&page=1")
}

fn runs_path(trigger: &str) -> String {
    format!(
        "repos/{REPO}/actions/runs?event={trigger}&created=2026-12-07T00:00:00Z..2026-12-07T23:59:59Z&per_page={PER_PAGE}&page=1"
    )
}

fn merged_timeline(at: Ts) -> Value {
    timeline_with_commit(at, "c1")
}

fn timeline_with_commit(at: Ts, sha: &str) -> Value {
    json!([
        {"event": "committed", "sha": sha, "committer": {"date": time::format(at - 600), "name": "x"}, "message": "SECRET"},
        {"event": "added_to_merge_queue", "created_at": time::format(at - 300)},
        {"event": "merged", "created_at": time::format(at)},
        {"event": "removed_from_merge_queue", "created_at": time::format(at)},
    ])
}

fn raw_run(id: u64, event: &str, head_sha: &str, branch: &str, prs: &[u64]) -> Value {
    let created = start() + 100;
    json!({
        "id": id, "workflow_id": 9, "event": event, "head_sha": head_sha,
        "head_branch": branch, "run_attempt": 1,
        "pull_requests": prs.iter().map(|n| json!({"number": n})).collect::<Vec<_>>(),
        "created_at": time::format(created),
        "run_started_at": time::format(created + 5),
        "updated_at": time::format(created + 65),
        "conclusion": "success",
    })
}

/// A one-page cohort of PRs 1 and 2 (3 merged before the window, 4 unmerged).
fn small_fake() -> Fake {
    let mut f = Fake::default();
    let merged = start() + 3600;
    f.route(
        pulls_path(1),
        json!([
            pull(1, merged, Some(merged)),
            pull(2, merged, Some(merged + 60)),
            pull(4, merged, None),
            pull(3, start() - 10, Some(start() - 20)),
        ]),
    );
    f.route(search_path(), json!({"total_count": 2, "items": []}));
    f.route(timeline_path(1), merged_timeline(merged));
    f.route(timeline_path(2), timeline_with_commit(merged + 60, "c2"));
    f.route(
        runs_path("pull_request"),
        json!({"total_count": 5, "workflow_runs": [
            raw_run(10, "pull_request", "zz", "feature", &[1]),
            raw_run(11, "pull_request", "c1", "fork", &[]),
            raw_run(12, "pull_request", "zz", "other", &[99]),
            raw_run(13, "pull_request", "zz", "shared", &[1, 2]),
            // Names only an out-of-cohort PR but shares PR 1's commit: stays unlinked.
            raw_run(14, "pull_request", "c1", "other", &[99]),
        ]}),
    );
    f.route(
        runs_path("merge_group"),
        json!({"total_count": 1, "workflow_runs": [
            raw_run(20, "merge_group", "m2", "gh-readonly-queue/main/pr-2-abc", &[]),
        ]}),
    );
    f
}

#[test]
fn captures_selects_links_and_drops_bodies() {
    let f = small_fake();
    let cap = capture::capture(&f, &request()).expect("capture");
    let d = &cap.dataset;
    assert_eq!(d.prs.iter().map(|p| p.number).collect::<Vec<_>>(), [1, 2]);
    let links: Vec<(u64, u64, Attribution)> =
        d.runs.iter().map(|r| (r.id, r.pr, r.attribution)).collect();
    // Run 11 names no PR (a fork) and falls back to commit SHA c1 on PR 1's
    // timeline; run 20 is a merge group anchored on PR 2, nothing more.
    assert_eq!(
        links,
        [
            (10, 1, Attribution::PullRequestField),
            (11, 1, Attribution::HeadSha),
            (20, 2, Attribution::QueueAnchor),
        ]
    );
    assert_eq!(d.manifest.unlinked_runs.get("outside_cohort"), Some(&2));
    assert_eq!(d.manifest.unlinked_runs.get("ambiguous"), Some(&1));
    assert_eq!(d.manifest.pages.len(), f.log.borrow().len());
    assert!(d.manifest.pages.iter().all(|p| p.sha256.len() == 64));
    let text: String = d.prs.iter().map(|p| p.to_json().to_string()).collect();
    assert!(!text.contains("SECRET") && !text.contains("someone"));
}

#[test]
fn paginates_until_updates_predate_window_and_keeps_newest_duplicate() {
    let mut f = Fake::default();
    let merged = start() + 3600;
    // Page 1 is full; PR 100 reappears on page 2 after an update shifted the list.
    let mut page1: Vec<Value> = (1..=PER_PAGE as u64)
        .map(|n| pull(n, merged + 1000 - n as i64, Some(merged)))
        .collect();
    page1[99] = pull(100, merged, Some(merged));
    let page2 = json!([
        pull(100, merged + 5, Some(merged)),
        pull(101, start() - 1, Some(start() - 2))
    ]);
    f.route(pulls_path(1), Value::Array(page1));
    f.route(pulls_path(2), page2);
    f.route(search_path(), json!({"total_count": PER_PAGE}));
    for n in 1..=PER_PAGE as u64 {
        f.route(timeline_path(n), merged_timeline(merged));
    }
    f.route(
        runs_path("pull_request"),
        json!({"total_count": 0, "workflow_runs": []}),
    );
    f.route(
        runs_path("merge_group"),
        json!({"total_count": 0, "workflow_runs": []}),
    );
    let cap = capture::capture(&f, &request()).expect("capture");
    assert_eq!(cap.dataset.prs.len(), PER_PAGE);
    assert!(
        !f.log.borrow().contains(&pulls_path(3)),
        "stopped after the older page"
    );
}

#[test]
fn refuses_a_cohort_the_search_count_contradicts() {
    let mut f = small_fake();
    f.route(search_path(), json!({"total_count": 3}));
    let err = capture::capture(&f, &request()).err().expect("refused");
    assert!(
        matches!(err, Error::Dataset(dataset::Error::Inconsistent(_))),
        "{err}"
    );
}

#[test]
fn refuses_truncated_and_short_run_listings() {
    let mut f = small_fake();
    f.route(
        runs_path("merge_group"),
        json!({"total_count": 1000, "workflow_runs": []}),
    );
    let err = capture::capture(&f, &request()).err().expect("refused");
    assert!(matches!(err, Error::Truncated { total: 1000, .. }), "{err}");

    let mut f = small_fake();
    f.route(
        runs_path("merge_group"),
        json!({"total_count": 5, "workflow_runs": []}),
    );
    let err = capture::capture(&f, &request()).err().expect("refused");
    assert!(
        matches!(
            err,
            Error::Short {
                total: 5,
                listed: 0,
                ..
            }
        ),
        "{err}"
    );
}

#[test]
fn fetch_failure_aborts_without_partial_data() {
    let mut f = small_fake();
    f.routes.remove(&timeline_path(2));
    let err = capture::capture(&f, &request()).err().expect("refused");
    assert!(matches!(err, Error::Fetch { .. }), "{err}");
}

fn ev(at: Ts, kind: Kind) -> Event {
    Event { at: Some(at), kind }
}

fn pr_with(events: Vec<Event>, created: Option<Ts>, merged: Option<Ts>) -> Pr {
    Pr {
        number: 7,
        created_at: created,
        merged_at: merged,
        base: "main".into(),
        head_sha: "h".into(),
        merge_commit_sha: None,
        commits: vec![],
        events,
    }
}

fn get(ms: &[(Metric, Measure)], m: Metric) -> Measure {
    ms.iter()
        .find(|(k, _)| *k == m)
        .map(|(_, v)| *v)
        .expect("metric present")
}

#[test]
fn queue_ejection_and_out_of_queue_time() {
    let events = vec![
        ev(100, Kind::ReadyForReview),
        ev(150, Kind::Reviewed),
        ev(200, Kind::Enqueued),
        ev(260, Kind::Dequeued),
        ev(300, Kind::ForcePushed),
        ev(310, Kind::Committed),
        ev(400, Kind::Enqueued),
        ev(500, Kind::Merged),
        ev(500, Kind::Dequeued),
    ];
    let ms = metrics::pr(&pr_with(events, Some(0), Some(500)), &[], 0);
    assert_eq!(get(&ms, Metric::PrElapsed), Measure::Value(500));
    assert_eq!(get(&ms, Metric::ReviewReadyToMerge), Measure::Value(400));
    assert_eq!(get(&ms, Metric::IntegrationLatency), Measure::Value(300));
    assert_eq!(get(&ms, Metric::FinalQueueWait), Measure::Value(100));
    assert_eq!(get(&ms, Metric::OutOfQueue), Measure::Value(140));
    assert_eq!(get(&ms, Metric::QueueEntries), Measure::Value(2));
    assert_eq!(get(&ms, Metric::QueueEjections), Measure::Value(1));
    assert_eq!(get(&ms, Metric::HeadRewrites), Measure::Value(1));
    assert_eq!(get(&ms, Metric::CommitsAfterReview), Measure::Value(1));
}

#[test]
fn merged_without_queue_is_not_applicable_not_zero() {
    let ms = metrics::pr(
        &pr_with(vec![ev(50, Kind::Merged)], Some(0), Some(50)),
        &[],
        0,
    );
    assert_eq!(get(&ms, Metric::IntegrationLatency), Measure::NotApplicable);
    assert_eq!(get(&ms, Metric::QueueEntries), Measure::Value(0));
}

#[test]
fn incomplete_timelines_and_clock_gaps_are_missing() {
    let ms = metrics::pr(
        &pr_with(vec![ev(10, Kind::Enqueued)], Some(0), Some(50)),
        &[],
        0,
    );
    assert_eq!(get(&ms, Metric::PrElapsed), Measure::Value(50));
    for m in [
        Metric::IntegrationLatency,
        Metric::HeadRewrites,
        Metric::ReviewReadyToMerge,
    ] {
        assert_eq!(
            get(&ms, m),
            Measure::Missing(Gap::TimelineIncomplete),
            "{m:?}"
        );
    }

    let ms = metrics::pr(
        &pr_with(vec![ev(50, Kind::Merged)], Some(90), Some(50)),
        &[],
        0,
    );
    assert_eq!(
        get(&ms, Metric::PrElapsed),
        Measure::Missing(Gap::ClockOrder)
    );

    let ms = metrics::pr(&pr_with(vec![ev(50, Kind::Merged)], None, Some(50)), &[], 0);
    assert_eq!(
        get(&ms, Metric::PrElapsed),
        Measure::Missing(Gap::MissingTime)
    );
    assert_eq!(
        get(&ms, Metric::PrCiRuns),
        Measure::Missing(Gap::MissingTime)
    );

    let drafted = vec![ev(10, Kind::ConvertToDraft), ev(50, Kind::Merged)];
    let ms = metrics::pr(&pr_with(drafted, Some(0), Some(50)), &[], 0);
    assert_eq!(
        get(&ms, Metric::ReviewReadyToMerge),
        Measure::Missing(Gap::ReadyUndetermined)
    );

    let untimed = vec![
        Event {
            at: None,
            kind: Kind::Enqueued,
        },
        ev(50, Kind::Merged),
    ];
    let ms = metrics::pr(&pr_with(untimed, Some(0), Some(50)), &[], 0);
    assert_eq!(
        get(&ms, Metric::IntegrationLatency),
        Measure::Missing(Gap::MissingTime)
    );
}

fn run(id: u64, trigger: Trigger, attempt: u32, conclusion: &str) -> Run {
    Run {
        id,
        workflow_id: 1,
        trigger,
        pr: 7,
        attribution: match trigger {
            Trigger::PullRequest => Attribution::PullRequestField,
            Trigger::MergeGroup => Attribution::QueueAnchor,
        },
        head_sha: "h".into(),
        attempt,
        created_at: Some(10),
        started_at: Some(15),
        updated_at: Some(75),
        conclusion: Some(conclusion.into()),
    }
}

#[test]
fn ci_counts_and_run_timing() {
    let runs = [
        run(1, Trigger::PullRequest, 2, "success"),
        run(2, Trigger::MergeGroup, 1, "failure"),
        run(3, Trigger::MergeGroup, 3, "success"),
    ];
    let refs: Vec<&Run> = runs.iter().collect();
    let p = pr_with(vec![ev(50, Kind::Merged)], Some(5), Some(50));
    let ms = metrics::pr(&p, &refs, 0);
    assert_eq!(get(&ms, Metric::PrCiRuns), Measure::Value(1));
    assert_eq!(get(&ms, Metric::QueueAnchorRuns), Measure::Value(2));
    assert_eq!(get(&ms, Metric::FailedQueueAnchorRuns), Measure::Value(1));
    // Only pull_request re-runs count; the anchor run's 2 extra attempts do not.
    assert_eq!(get(&ms, Metric::PrCiReruns), Measure::Value(1));
    let early = metrics::pr(&p, &refs, 6);
    assert_eq!(
        get(&early, Metric::PrCiRuns),
        Measure::Missing(Gap::BeforeRunWindow)
    );

    assert_eq!(
        get(&metrics::run(&runs[1]), Metric::CiQueue),
        Measure::Value(5)
    );
    assert_eq!(
        get(&metrics::run(&runs[1]), Metric::CiExecution),
        Measure::Value(60)
    );
    assert_eq!(
        get(&metrics::run(&runs[2]), Metric::CiExecution),
        Measure::Missing(Gap::LaterAttempt)
    );
}

#[test]
fn aggregation_separates_values_not_applicable_and_gaps() {
    let s = summarize(
        Metric::PrElapsed,
        [
            Measure::Value(30),
            Measure::Value(10),
            Measure::Value(20),
            Measure::NotApplicable,
            Measure::Missing(Gap::ClockOrder),
            Measure::Missing(Gap::ClockOrder),
            Measure::Missing(Gap::MissingTime),
        ],
    );
    assert_eq!((s.n, s.not_applicable), (3, 1));
    assert_eq!(
        s.missing,
        BTreeMap::from([(Gap::MissingTime, 1), (Gap::ClockOrder, 2)])
    );
    assert_eq!(
        (s.p50, s.p90, s.min, s.max),
        (Some(20), Some(30), Some(10), Some(30))
    );
    let empty = summarize(Metric::PrElapsed, []);
    assert_eq!((empty.n, empty.p50), (0, None));
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("continuum-history-{tag}-{}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn repeat_import_is_byte_identical_and_tampering_is_refused() {
    let mut data = capture::capture(&small_fake(), &request())
        .expect("capture")
        .dataset;
    let a = TempDir::new("a");
    let b = TempDir::new("b");
    data.write(&a.0).expect("write a");
    let mut loaded = Dataset::load(&a.0).expect("load");
    assert_eq!(loaded, data);
    loaded.write(&b.0).expect("write b");
    for file in ["manifest.json", "prs.jsonl", "runs.jsonl"] {
        assert_eq!(
            fs::read(a.0.join(file)).ok(),
            fs::read(b.0.join(file)).ok(),
            "{file}"
        );
    }
    assert_eq!(report::render(&loaded), report::render(&data));

    let prs = a.0.join("prs.jsonl");
    let text = fs::read_to_string(&prs).expect("read");
    fs::write(&prs, text.replace("\"h1\"", "\"h9\"")).expect("tamper");
    let err = Dataset::load(&a.0).expect_err("refused");
    assert!(matches!(err, dataset::Error::Digest { .. }), "{err}");
}

#[test]
fn pinned_fixture_reproduces_its_report() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/rusty-mill-2026w50");
    let data = Dataset::load(&dir).expect("fixture loads with pinned digests");
    let expected = fs::read_to_string(dir.join("report.txt")).expect("report.txt");
    assert_eq!(report::render(&data), expected.replace("\r\n", "\n"));
}

#[test]
fn reprojects_offline_from_kept_raw_responses_only_when_pinned_bytes_match() {
    let cap = capture::capture(&small_fake(), &request()).expect("capture");
    let raw = TempDir::new("raw");
    fs::create_dir_all(&raw.0).expect("raw dir");
    for (_, bytes) in &cap.raw {
        fs::write(
            raw.0.join(format!("{}.json", dataset::sha256(bytes))),
            bytes,
        )
        .expect("keep");
    }
    let pages = &cap.dataset.manifest.pages;
    let again = capture::capture(
        &RawDir::new(raw.0.clone(), pages).expect("pins"),
        &request(),
    )
    .expect("offline");
    assert_eq!(again.dataset, cap.dataset);

    let first = &pages[0];
    fs::write(raw.0.join(format!("{}.json", first.sha256)), b"[]").expect("tamper");
    let err = capture::capture(
        &RawDir::new(raw.0.clone(), pages).expect("pins"),
        &request(),
    )
    .err()
    .expect("refused");
    assert!(matches!(err, Error::Fetch { .. }), "{err}");
    assert!(
        RawDir::new(raw.0.clone(), pages)
            .expect("pins")
            .get("repos/o/r/unpinned")
            .is_err()
    );
}

fn pin(path: &str, digest: &str) -> dataset::Page {
    dataset::Page {
        path: path.into(),
        sha256: digest.into(),
        items: 1,
    }
}

#[test]
fn raw_dir_refuses_bad_pins_before_any_io() {
    // The directory does not exist: refusing with a pin error proves nothing was read.
    let missing = std::env::temp_dir().join("continuum-history-never-created");
    for digest in [
        "../../etc/passwd",
        "ABC",
        &"A".repeat(64),
        &format!("{}/", "a".repeat(63)),
    ] {
        let err = RawDir::new(missing.clone(), &[pin("p", digest)]).expect_err("refused");
        assert!(matches!(err, PinError::Digest { .. }), "{digest}: {err}");
    }
    let (a, b) = ("a".repeat(64), "b".repeat(64));
    let err = RawDir::new(missing.clone(), &[pin("p", &a), pin("p", &b)]).expect_err("refused");
    assert!(matches!(err, PinError::Conflict { .. }), "{err}");
    // Repeating the same pin is fine; only then is the directory resolved.
    let err = RawDir::new(missing, &[pin("p", &a), pin("p", &a)]).expect_err("no dir");
    assert!(matches!(err, PinError::Dir { .. }), "{err}");
}

#[cfg(unix)]
#[test]
fn raw_dir_refuses_entries_resolving_outside_the_directory() {
    let root = TempDir::new("escape");
    let (raw, outside) = (root.0.join("raw"), root.0.join("outside"));
    fs::create_dir_all(&raw).expect("raw");
    fs::create_dir_all(&outside).expect("outside");
    let bytes = b"[]";
    let digest = dataset::sha256(bytes);
    let target = outside.join("page.json");
    fs::write(&target, bytes).expect("outside file");
    std::os::unix::fs::symlink(&target, raw.join(format!("{digest}.json"))).expect("link");
    let dir = RawDir::new(raw, &[pin("p", &digest)]).expect("pins");
    // The outside bytes would match the pin; the boundary refuses them anyway.
    let err = dir.get("p").expect_err("refused");
    assert!(err.contains("outside the raw directory"), "{err}");
}
