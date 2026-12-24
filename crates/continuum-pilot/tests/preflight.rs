use continuum_merge::{Fetch, FetchError, Hold, PullNumber};
use continuum_pilot::{Block, Plan, ReadOnly, preflight, render};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const BASE: &str = "1111111111111111111111111111111111111111";
const HEAD: &str = "2222222222222222222222222222222222222222";
const NOW: u64 = 150;

fn plan_json() -> Value {
    json!({
        "schema": "continuum-pilot/v2", "repository": "o/r", "branch": "pilot", "from": BASE,
        "pulls": [7], "starts": 100, "ends": 200, "min_approvals": 1,
        "required_checks": [{"name": "gate", "app": 15368}],
        "approvers": ["Reviewer"], "signers": ["one", "two"],
    })
}

fn plan() -> Plan {
    Plan::from_json(&plan_json().to_string()).expect("plan")
}

/// Canned GitHub responses by path; anything else is a 404. A `PUT` is a bug.
struct Canned(BTreeMap<String, Value>);

impl Fetch for Canned {
    fn get(&self, path: &str) -> Result<Vec<u8>, FetchError> {
        let found = self.0.get(path).map(|v| v.to_string().into_bytes());
        found.ok_or(FetchError {
            status: Some(404),
            message: format!("no {path}"),
        })
    }

    fn put(&self, path: &str, _: &[u8]) -> Result<Vec<u8>, FetchError> {
        panic!("PUT {path} was sent");
    }
}

/// A pull request that is ready, on a strict branch without a merge queue.
fn github() -> Canned {
    let strict = json!([{"type": "required_status_checks",
        "parameters": {"strict_required_status_checks_policy": true}}]);
    let pages = [
        ("rules/branches/pilot?per_page=100&page=1", strict),
        (
            "git/ref/heads/pilot",
            json!({"ref": "refs/heads/pilot", "object": {"type": "commit", "sha": BASE}}),
        ),
        (
            "pulls/7",
            json!({"number": 7, "state": "open", "merged": false, "draft": false,
                "user": {"login": "author"}, "base": {"ref": "pilot"}, "head": {"sha": HEAD},
                "mergeable_state": "clean", "merge_commit_sha": null}),
        ),
        (
            &format!("commits/{HEAD}/check-runs?per_page=100&page=1"),
            json!({"check_runs": [{"id": 1, "name": "gate", "app": {"id": 15368},
                "head_sha": HEAD, "status": "completed", "conclusion": "success"}]}),
        ),
        (
            &format!("git/commits/{HEAD}"),
            json!({"sha": HEAD, "parents": [{"sha": BASE}]}),
        ),
        (
            "pulls/7/reviews?per_page=100&page=1",
            json!([{"id": 1, "user": {"login": "reviewer"}, "commit_id": HEAD,
                "state": "APPROVED"}]),
        ),
    ];
    Canned(
        pages
            .into_iter()
            .map(|(p, v)| (format!("repos/o/r/{p}"), v))
            .collect(),
    )
}

fn rules_page(page: usize) -> String {
    format!("repos/o/r/rules/branches/pilot?per_page=100&page={page}")
}

fn blocks(github: Canned, now: u64) -> Vec<Block> {
    let mut found = preflight(&plan(), &github, now).expect("preflight");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].pull, PullNumber(7));
    found.remove(0).blocks
}

#[test]
fn a_pull_request_that_meets_the_plan_is_ready() {
    let found = preflight(&plan(), &github(), NOW).expect("preflight");
    let text = render(&plan(), &found);
    assert!(text.contains("1 of 1 could land now"), "{text}");
    assert!(text.contains("#7 ready"), "{text}");
}

#[test]
fn the_window_ends_exactly_at_its_end() {
    assert!(blocks(github(), 199).is_empty());
    assert_eq!(blocks(github(), 200), [Block::OutsideWindow]);
    assert_eq!(blocks(github(), 99), [Block::OutsideWindow]);
}

#[test]
fn every_hold_is_listed_together() {
    let mut g = github();
    // As on Rusty Mill's main: a merge queue, and heads may be behind.
    let rules = json!([{"type": "merge_queue"}, {"type": "required_status_checks",
        "parameters": {"strict_required_status_checks_policy": false}}]);
    g.0.insert(rules_page(1), rules);
    let reviews = "repos/o/r/pulls/7/reviews?per_page=100&page=1";
    g.0.insert(reviews.into(), json!([]));
    assert_eq!(
        blocks(g, NOW),
        [
            Block::MergeQueue,
            Block::Held(Hold::BaseUnenforced),
            Block::Held(Hold::Approvals { have: 0, need: 1 }),
        ]
    );
}

#[test]
fn a_merge_queue_on_a_later_page_is_found_and_an_endless_list_is_an_error() {
    let mut full = vec![json!({"type": "deletion"}); 99];
    full.push(json!({"type": "required_status_checks",
        "parameters": {"strict_required_status_checks_policy": true}}));
    let mut g = github();
    g.0.insert(rules_page(1), json!(full));
    g.0.insert(rules_page(2), json!([{"type": "merge_queue"}]));
    assert_eq!(blocks(g, NOW), [Block::MergeQueue]);

    let mut g = github();
    for page in 1..=50 {
        g.0.insert(rules_page(page), json!(full));
    }
    assert!(preflight(&plan(), &g, NOW).is_err());
}

#[test]
fn a_missing_branch_holds_and_an_unreadable_pull_request_is_an_error() {
    let mut g = github();
    g.0.remove("repos/o/r/git/ref/heads/pilot");
    assert_eq!(blocks(g, NOW), [Block::NoBranch]);
    let mut g = github();
    g.0.remove("repos/o/r/pulls/7");
    assert!(preflight(&plan(), &g, NOW).is_err());
}

#[test]
fn a_write_is_refused_before_it_is_sent() {
    let refused = ReadOnly(&github()).put("repos/o/r/pulls/7/merge", b"{}");
    assert_eq!(refused.expect_err("refused").status, Some(403));
}

#[test]
fn a_plan_with_a_missing_unknown_or_empty_bound_is_refused() {
    let read = |v: &Value| Plan::from_json(&v.to_string());
    for field in [
        "repository",
        "branch",
        "pulls",
        "starts",
        "ends",
        "min_approvals",
    ] {
        let mut v = plan_json();
        v.as_object_mut().expect("object").remove(field);
        assert!(read(&v).is_err(), "without {field}");
    }
    for (field, bad) in [
        ("schema", json!("other")),
        ("expires", json!(1)),
        ("pulls", json!([])),
        ("pulls", json!([7, 7])),
        ("ends", json!(100)),
        ("min_approvals", json!(0)),
        ("required_checks", json!([])),
        ("required_checks", json!([{"name": "gate"}])),
    ] {
        let mut v = plan_json();
        v[field] = bad.clone();
        assert!(read(&v).is_err(), "{field} = {bad}");
    }
}

#[test]
fn a_head_that_is_not_one_commit_on_the_tip_holds() {
    let mut g = github();
    let commit = format!("repos/o/r/git/commits/{HEAD}");
    g.0.insert(commit, json!({"sha": HEAD, "parents": [{"sha": HEAD}]}));
    assert_eq!(blocks(g, NOW), [Block::NotOnTip]);
}

/// Counted on GitHub, so it holds after a restart or in another work directory.
#[test]
fn a_branch_that_took_every_planned_landing_is_spent() {
    let mut two = plan_json();
    two["pulls"] = json!([7, 8]);
    two["from"] = json!(HEAD);
    let two = Plan::from_json(&two.to_string()).expect("plan");
    let landed = |parents: Value| {
        let mut g = github();
        g.0.insert(
            format!("repos/o/r/git/commits/{BASE}"),
            json!({"sha": BASE, "parents": parents}),
        );
        let eight = json!({"number": 8, "state": "open", "merged": false, "draft": false,
            "user": {"login": "author"}, "base": {"ref": "pilot"}, "head": {"sha": HEAD},
            "mergeable_state": "clean", "merge_commit_sha": null});
        g.0.insert("repos/o/r/pulls/8".into(), eight);
        let reviews = g.0["repos/o/r/pulls/7/reviews?per_page=100&page=1"].clone();
        g.0.insert(
            "repos/o/r/pulls/8/reviews?per_page=100&page=1".into(),
            reviews,
        );
        let found = preflight(&two, &g, NOW).expect("preflight");
        found[0].blocks.clone()
    };
    assert_eq!(landed(json!([{"sha": HEAD}])), [], "one of two landed");
    assert_eq!(landed(json!([{"sha": BASE}])), [Block::Spent]);
    assert_eq!(landed(json!([])), [Block::Spent], "another history");
}

#[test]
fn a_plan_reads_back_as_written() {
    let plan = plan();
    assert_eq!(Plan::from_json(&plan.to_json()), Ok(plan));
}

#[test]
fn a_plan_outside_the_approved_bounds_is_refused() {
    let refused = [
        ("pulls", json!([1, 2, 3, 4, 5, 6])),
        ("ends", json!(100 + 7 * 86_400 + 1)),
        ("approvers", json!([])),
        ("approvers", json!(["ONE"])),
        ("signers", json!(["one"])),
        ("signers", json!(["one", "One"])),
        ("schema", json!("continuum-pilot/v1")),
    ];
    for (field, value) in refused {
        let mut plan = plan_json();
        plan[field] = value.clone();
        let parsed = Plan::from_json(&plan.to_string());
        assert!(parsed.is_err(), "{field}: {value}");
    }
    let mut most = plan_json();
    most["pulls"] = json!([1, 2, 3, 4, 5]);
    most["ends"] = json!(100 + 7 * 86_400);
    assert!(Plan::from_json(&most.to_string()).is_ok());
}
