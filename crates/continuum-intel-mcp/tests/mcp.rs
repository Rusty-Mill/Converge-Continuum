//! The adapter end to end: JSON-RPC lines in, JSON-RPC lines out, over the real
//! `rusty_mcp_server` stdio loop on in-memory pipes.

use continuum_closure::{Target, resolve};
use continuum_conflict::assess;
use continuum_git::{Error as GitError, ObjectFormat, ObjectKind, ObjectReader};
use continuum_graph::*;
use continuum_intel::{Scope, Snapshot};
use continuum_intel_mcp::{Host, server};
use continuum_kernel::{
    Annotations, ChangeId, Dependency, DependencyKind, FileMode, FileState, GitBase, GitObjectId,
    GitPath, Modification, Provenance, PublishedChange, WorkingChange,
};
use continuum_ports::{AuthContext, Permission, Principal, RepositoryId};
use continuum_store::{ChangeStore, Publication, StoreError};
use rusty_mcp_server::json::Value;
use rusty_mcp_server::{StdioConfig, serve_lines};
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::sync::{Arc, Mutex};

const MILL: &str = "repo:mill";
const OTHER: &str = "repo:other";

#[derive(Default)]
struct Memory(Mutex<BTreeMap<ChangeId, PublishedChange>>);
impl ChangeStore for Memory {
    fn publish(&self, change: &PublishedChange) -> Result<Publication, StoreError> {
        let mut map = self.0.lock().expect("lock");
        map.insert(change.id().clone(), change.clone());
        Ok(Publication::Created)
    }
    fn get(&self, id: &ChangeId) -> Result<Option<PublishedChange>, StoreError> {
        Ok(self.0.lock().expect("lock").get(id).cloned())
    }
}

fn key(text: &str) -> Key {
    Key::new(text).expect("key")
}
fn path(text: &str) -> GitPath {
    GitPath::new(text.as_bytes().to_vec()).expect("path")
}
fn commit(byte: u8) -> GitObjectId {
    GitObjectId::Sha1([byte; 20])
}
fn file(text: &str) -> NodeId {
    NodeId::File {
        repository: key(MILL),
        path: path(text),
    }
}

fn change(blob: u8, paths: &[&str], dependencies: Vec<Dependency>) -> PublishedChange {
    change_in(MILL, blob, paths, dependencies)
}

/// A change of the other repository, which a mill observation talks about.
fn outsider() -> PublishedChange {
    change_in(OTHER, 9, &["lib.rs"], vec![])
}

fn change_in(
    repository: &str,
    blob: u8,
    paths: &[&str],
    dependencies: Vec<Dependency>,
) -> PublishedChange {
    WorkingChange {
        base: GitBase {
            repository: repository.into(),
            revision: commit(0x11),
            tree: commit(0x22),
        },
        modifications: paths
            .iter()
            .map(|p| Modification {
                path: path(p),
                before: None,
                after: Some(FileState {
                    mode: FileMode::Regular,
                    object: commit(blob),
                }),
            })
            .collect(),
        parents: vec![],
        dependencies,
        provenance: Provenance {
            actor: "agent:intel-mcp-test".into(),
            work_items: vec!["mill:904".into()],
        },
        annotations: Annotations::default(),
    }
    .publish()
    .expect("publish")
}

/// `a` touches three files owned by `core`; `b` requires `a`.
fn host(scope: &[&str], snapshot: u64) -> (Host, PublishedChange, PublishedChange) {
    let a = change(1, &["src/a.rs", "src/b.rs", "src/c.rs"], vec![]);
    let required = Dependency {
        change: a.id().clone(),
        kind: DependencyKind::Required,
    };
    let b = change(2, &["src/d.rs"], vec![required]);
    let store = Memory::default();
    store.publish(&a).expect("store");
    store.publish(&b).expect("store");
    let target = Target {
        repository: MILL.into(),
        revision: commit(0x11),
    };
    let closure = resolve(&store, &target, &[b.id().clone()]).expect("closure");
    let core = NodeId::Component {
        repository: key(MILL),
        name: key("core"),
    };
    let owns = ["src/a.rs", "src/b.rs", "src/c.rs", "src/d.rs"]
        .map(|p| ObservedEdge {
            edge: Edge::new(core.clone(), EdgeKind::Owns, file(p)).expect("edge"),
            basis: Basis::Observed,
        })
        .to_vec();
    let observation = Observation::new(key("cargo"), core.clone(), key(MILL), commit(0x11), owns);
    // `other:ext` uses `core`: reachable from `a`, but in another repository.
    let ext = NodeId::Component {
        repository: key(OTHER),
        name: key("ext"),
    };
    let uses = ObservedEdge {
        edge: Edge::new(ext.clone(), EdgeKind::UsesComponent, core.clone()).expect("edge"),
        basis: Basis::Observed,
    };
    let foreign = Observation::new(key("cargo"), ext, key(OTHER), commit(0x33), vec![uses]);
    // Observed at mill's revision between mill nodes, but about the other change.
    let about = Observation::new(
        key("review"),
        NodeId::Change(outsider().id().clone()),
        key(MILL),
        commit(0x11),
        vec![ObservedEdge {
            edge: Edge::new(core.clone(), EdgeKind::Owns, file("src/a.rs")).expect("edge"),
            basis: Basis::Inferred,
        }],
    );
    let graph = Graph::rebuild([
        Fact::Change(a.clone()),
        Fact::Change(b.clone()),
        Fact::Change(outsider()),
        Fact::Observation(observation.expect("observation")),
        Fact::Observation(foreign.expect("observation")),
        Fact::Observation(about.expect("observation")),
    ]);
    let host = Host {
        graph,
        closure,
        snapshot: Snapshot(snapshot),
        scope: Scope::granted(&reader(scope)),
        assessment: None,
    };
    (host, a, b)
}

/// An authenticated caller allowed to read intelligence in `repositories`.
fn reader(repositories: &[&str]) -> AuthContext {
    let grant = |r: &&str| {
        (
            Permission::ReadIntelligence,
            RepositoryId::new(*r).expect("repository"),
        )
    };
    AuthContext::new(
        Principal::new("agent:mcp").expect("principal"),
        repositories.iter().map(grant),
    )
}

/// No snapshots are supplied, so assessment never reads Git.
struct NoGit;
impl ObjectReader for NoGit {
    fn format(&self) -> ObjectFormat {
        ObjectFormat::Sha1
    }
    fn read(&mut self, id: &GitObjectId) -> Result<Option<(ObjectKind, Vec<u8>)>, GitError> {
        Err(GitError::MissingObject(id.clone()))
    }
    fn kind(&mut self, id: &GitObjectId) -> Result<Option<ObjectKind>, GitError> {
        Err(GitError::MissingObject(id.clone()))
    }
}

/// `b` requires `a`; `c` is concurrent and also writes `src/a.rs`. The assessment
/// is of `assessed_roots`, which may differ from the closure's roots.
fn conflict_host(assessed_roots: &[usize]) -> (Host, [PublishedChange; 3]) {
    let a = change(1, &["src/a.rs"], vec![]);
    let required = Dependency {
        change: a.id().clone(),
        kind: DependencyKind::Required,
    };
    let b = change(2, &["src/b.rs"], vec![required]);
    let c = change(3, &["src/a.rs", "src/c.rs"], vec![]);
    let store = Memory::default();
    for published in [&a, &b, &c] {
        store.publish(published).expect("store");
    }
    let target = Target {
        repository: MILL.into(),
        revision: commit(0x11),
    };
    let changes = [a, b, c];
    let roots = [changes[1].id().clone(), changes[2].id().clone()];
    let closure = resolve(&store, &target, &roots).expect("closure");
    let assessed: Vec<ChangeId> = assessed_roots
        .iter()
        .map(|i| changes[*i].id().clone())
        .collect();
    let assessment = assess(&store, &mut NoGit, &target, &assessed, &BTreeMap::new());
    let host = Host {
        graph: Graph::rebuild(changes.clone().map(Fact::Change)),
        closure,
        snapshot: Snapshot(1),
        scope: Scope::granted(&reader(&[MILL])),
        assessment: Some(assessment.expect("assess")),
    };
    (host, changes)
}

#[derive(Clone, Default)]
struct Out(Arc<Mutex<Vec<u8>>>);
impl Write for Out {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().expect("lock").extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A classic session: `initialize`, then `calls` as `tools/call` with ids 2...
/// Returns the replies by id.
fn session(host: Host, requests: &[Value]) -> BTreeMap<u64, Value> {
    let mut lines = vec![
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#.to_owned(),
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_owned(),
    ];
    for (i, params) in requests.iter().enumerate() {
        let mut request = Value::object();
        request
            .insert("jsonrpc", "2.0")
            .insert("id", (i + 2) as u64)
            .insert("method", method(params))
            .insert("params", params.clone());
        lines.push(request.to_json_string());
    }
    let input = io::Cursor::new(lines.join("\n") + "\n");
    let out = Out::default();
    let server = Arc::new(server(host).expect("server"));
    serve_lines(server, input, out.clone(), StdioConfig::default()).expect("serve");
    let bytes = out.0.lock().expect("lock").clone();
    String::from_utf8(bytes)
        .expect("utf8")
        .lines()
        .map(|line| Value::parse(line).expect("json"))
        .filter_map(|reply| Some((reply.get("id")?.as_u64()?, reply)))
        .collect()
}

fn method(params: &Value) -> &'static str {
    match params.get("name") {
        Some(_) => "tools/call",
        None => "tools/list",
    }
}

fn call(tool: &str, arguments: Value) -> Value {
    let mut params = Value::object();
    params.insert("name", tool).insert("arguments", arguments);
    params
}

fn args(pairs: &[(&str, Value)]) -> Value {
    let mut out = Value::object();
    for (k, v) in pairs {
        out.insert(*k, v.clone());
    }
    out
}

/// The `structuredContent` of reply `id`, and whether it is an error.
fn structured(replies: &BTreeMap<u64, Value>, id: u64) -> (Value, bool) {
    let result = replies
        .get(&id)
        .and_then(|r| r.get("result"))
        .expect("result");
    let failed = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    (
        result.get("structuredContent").expect("structured").clone(),
        failed,
    )
}

fn str_of<'v>(value: &'v Value, key: &str) -> &'v str {
    value.get(key).and_then(Value::as_str).expect("string")
}

#[test]
fn lists_five_read_only_tools() {
    let (host, _, _) = host(&[MILL], 1);
    let replies = session(host, &[Value::object()]);
    let tools = replies[&2]
        .pointer("/result/tools")
        .and_then(Value::as_array)
        .expect("tools");
    let names: Vec<&str> = tools.iter().map(|t| str_of(t, "name")).collect();
    assert_eq!(
        names,
        [
            "change_impact",
            "related_changes",
            "change_dependencies",
            "integration_order",
            "change_conflicts"
        ]
    );
    for tool in tools {
        let hint = tool.pointer("/annotations/readOnlyHint");
        assert_eq!(hint.and_then(Value::as_bool), Some(true));
    }
}

#[test]
fn pages_follow_next_and_carry_evidence() {
    let (whole_host, a, _) = host(&[MILL], 1);
    let id = Value::from(a.id().to_string());
    let whole = session(
        whole_host,
        &[call("change_impact", args(&[("change", id.clone())]))],
    );
    let (whole, failed) = structured(&whole, 2);
    assert!(!failed);
    let all = whole.get("items").and_then(Value::as_array).expect("items");
    assert!(all.len() > 3);
    assert_eq!(whole.get("next"), Some(&Value::Null));
    assert_eq!(
        str_of(&whole, "revision"),
        format!("revision:\"{MILL}\"@{}", "11".repeat(20))
    );

    let mut joined = vec![];
    let mut request = args(&[("change", id), ("page", Value::from(2u64))]);
    loop {
        let (h, _, _) = host(&[MILL], 1);
        let replies = session(h, &[call("change_impact", request)]);
        let (page, failed) = structured(&replies, 2);
        assert!(!failed);
        let items = page.get("items").and_then(Value::as_array).expect("items");
        assert!(items.len() <= 2);
        joined.extend(items.iter().cloned());
        let Some(next) = page.get("next").and_then(Value::as_str) else {
            break;
        };
        request = args(&[("cursor", Value::from(next))]);
    }
    assert_eq!(&joined, all);

    let owner = all
        .iter()
        .find(|item| str_of(item, "node") == format!("component:\"{MILL}\":\"core\""))
        .expect("owner reached");
    let step = owner.pointer("/path/1").expect("second step");
    assert_eq!(str_of(step, "basis"), "observed");
    assert_eq!(str_of(step, "freshness"), "current");
    let evidence = step.pointer("/evidence/0").expect("evidence");
    assert_eq!(str_of(evidence, "basis"), "observed");
    assert_eq!(str_of(evidence, "at"), str_of(&whole, "revision"));
}

#[test]
fn order_reports_unassessed_interaction() {
    let (host, a, b) = host(&[MILL], 1);
    let replies = session(host, &[call("integration_order", Value::object())]);
    let (order, failed) = structured(&replies, 2);
    assert!(!failed);
    let steps: Vec<&str> = order
        .get("items")
        .and_then(Value::as_array)
        .expect("items")
        .iter()
        .filter(|i| str_of(i, "kind") == "step")
        .map(|i| str_of(i, "change"))
        .collect();
    assert_eq!(steps, [a.id().to_string(), b.id().to_string()]);
    let unknown = order.pointer("/unknowns/0").expect("unknown");
    assert_eq!(str_of(unknown, "kind"), "interaction_unassessed");
}

#[test]
fn refusals_are_readable_tool_errors() {
    let (first_host, a, _) = host(&[MILL], 1);
    let id = Value::from(a.id().to_string());
    let first = session(
        first_host,
        &[call(
            "change_impact",
            args(&[("change", id.clone()), ("page", Value::from(1u64))]),
        )],
    );
    let (page, _) = structured(&first, 2);
    let cursor = page.get("next").and_then(Value::as_str).expect("next");
    let other_snapshot = cursor.replacen("c1.1.", "c1.2.", 1);

    let (h, _, _) = host(&[MILL], 1);
    let cases = [
        call(
            "change_dependencies",
            args(&[("change", Value::from("cc-change:v1:sha256:zz"))]),
        ),
        call(
            "change_impact",
            args(&[("change", id.clone()), ("verbose", Value::from(true))]),
        ),
        call(
            "change_impact",
            args(&[("change", id.clone()), ("page", Value::from(0u64))]),
        ),
        call("related_changes", args(&[("cursor", Value::from(cursor))])),
        call(
            "change_impact",
            args(&[("cursor", Value::from(other_snapshot.as_str()))]),
        ),
        call(
            "change_impact",
            args(&[("cursor", Value::from(cursor)), ("page", Value::from(3u64))]),
        ),
    ];
    let replies = session(h, &cases);
    let codes: Vec<String> = (2..2 + cases.len() as u64)
        .map(|id| {
            let (value, failed) = structured(&replies, id);
            assert!(failed, "reply {id} is an error");
            str_of(&value, "error").to_owned()
        })
        .collect();
    let expected = [
        "invalid_arguments",
        "invalid_arguments",
        "invalid_budget",
        "invalid_arguments",
        "stale_cursor",
        "invalid_arguments",
    ];
    assert_eq!(codes, expected);

    let (outsider, _, _) = host(&["repo:other"], 1);
    let refused = session(outsider, &[call("change_impact", args(&[("change", id)]))]);
    let (value, failed) = structured(&refused, 2);
    assert!(failed);
    assert_eq!(str_of(&value, "error"), "unauthorized");
}

fn items_of(value: &Value) -> Vec<Value> {
    value
        .get("items")
        .and_then(Value::as_array)
        .expect("items")
        .clone()
}

#[test]
fn other_repository_items_are_withheld_and_flagged() {
    let (open_host, a, _) = host(&[MILL, OTHER], 1);
    let id = Value::from(a.id().to_string());
    let request = call("change_impact", args(&[("change", id)]));
    let open = session(open_host, std::slice::from_ref(&request));
    let (open, _) = structured(&open, 2);
    let ext = format!("component:\"{OTHER}\":\"ext\"");
    let names = |v: &Value| -> Vec<String> {
        items_of(v)
            .iter()
            .map(|i| str_of(i, "node").to_owned())
            .collect()
    };
    assert!(names(&open).contains(&ext));
    assert_eq!(open.get("withheld").and_then(Value::as_bool), Some(false));

    let (narrow_host, _, _) = host(&[MILL], 1);
    let narrow = session(narrow_host, &[request]);
    let (narrow, _) = structured(&narrow, 2);
    assert!(!names(&narrow).contains(&ext));
    let text = narrow.to_json_string();
    assert!(!text.contains("repo:other"));
    assert!(
        !text.contains(&outsider().id().to_string()),
        "no hidden fact subject"
    );
    assert!(open.to_json_string().contains(&outsider().id().to_string()));
    assert_eq!(narrow.get("withheld").and_then(Value::as_bool), Some(true));
    assert_eq!(narrow.get("partial").and_then(Value::as_bool), Some(true));
}

#[test]
fn related_and_dependencies_answer() {
    let (h, a, b) = host(&[MILL], 1);
    let replies = session(
        h,
        &[
            call(
                "related_changes",
                args(&[("change", Value::from(a.id().to_string()))]),
            ),
            call(
                "change_dependencies",
                args(&[("change", Value::from(b.id().to_string()))]),
            ),
        ],
    );
    let (related, failed) = structured(&replies, 2);
    assert!(!failed);
    let related = items_of(&related);
    let first = related.first().expect("b is related to a");
    assert_eq!(str_of(first, "change"), format!("change:{}", b.id()));
    let (deps, failed) = structured(&replies, 3);
    assert!(!failed);
    let upstream: Vec<String> = items_of(&deps)
        .iter()
        .map(|i| str_of(i, "change").to_owned())
        .collect();
    assert_eq!(upstream, [a.id().to_string()]);
}

#[test]
fn untrusted_numbers_and_cursors_are_refused() {
    let (first_host, a, _) = host(&[MILL], 1);
    let id = Value::from(a.id().to_string());
    let first = session(
        first_host,
        &[call(
            "change_impact",
            args(&[("change", id.clone()), ("page", Value::from(1u64))]),
        )],
    );
    let (page, _) = structured(&first, 2);
    let cursor = str_of(&page, "next").to_owned();
    let over_cap = cursor.replacen(".8.1024.1.", ".8.1024.9999.", 1);
    let far = cursor.replacen(".8.1024.1.1.", ".8.1024.1.99999.", 1);
    let extra = format!("{cursor}.x");

    let (h, _, _) = host(&[MILL], 1);
    let cases = [
        call(
            "change_impact",
            args(&[("change", id.clone()), ("page", Value::from(-1i64))]),
        ),
        call(
            "change_impact",
            args(&[("change", id.clone()), ("depth", Value::from(1.5f64))]),
        ),
        call(
            "change_impact",
            args(&[("change", id.clone()), ("nodes", Value::from(u64::MAX))]),
        ),
        call(
            "change_dependencies",
            args(&[("change", id), ("depth", Value::from(1u64))]),
        ),
        call(
            "change_impact",
            args(&[("cursor", Value::from(over_cap.as_str()))]),
        ),
        call(
            "change_impact",
            args(&[("cursor", Value::from(extra.as_str()))]),
        ),
        call(
            "change_impact",
            args(&[("cursor", Value::from(far.as_str()))]),
        ),
    ];
    let replies = session(h, &cases);
    let outcome = |n: u64| {
        let (value, failed) = structured(&replies, n);
        match failed {
            true => str_of(&value, "error").to_owned(),
            false => format!("ok:{}", items_of(&value).len()),
        }
    };
    let got: Vec<String> = (2..2 + cases.len() as u64).map(outcome).collect();
    assert_eq!(
        got,
        [
            "invalid_arguments",
            "invalid_arguments",
            "invalid_budget",
            "invalid_arguments",
            "invalid_budget",
            "invalid_arguments",
            "ok:0",
        ]
    );
}

#[test]
fn conflicts_explain_each_pair_with_its_evidence() {
    let (h, [a, b, c]) = conflict_host(&[1, 2]);
    let replies = session(h, &[call("change_conflicts", Value::object())]);
    let (answer, failed) = structured(&replies, 2);
    assert!(!failed);
    let assessment = answer.get("assessment").expect("assessment");
    assert!(str_of(assessment, "id").starts_with("cc-assessment:v1:"));
    assert_eq!(str_of(assessment, "detector"), "continuum-conflict");
    let items = answer
        .get("items")
        .and_then(Value::as_array)
        .expect("items");
    assert_eq!(items.len(), 3);
    let involves = |item: &&Value, x: &PublishedChange, y: &PublishedChange| {
        let ends = [str_of(item, "first"), str_of(item, "second")];
        ends.contains(&x.id().to_string().as_str()) && ends.contains(&y.id().to_string().as_str())
    };
    let classes = |item: &Value| -> Vec<String> {
        let list = item
            .get("classes")
            .and_then(Value::as_array)
            .expect("classes");
        list.iter()
            .map(|v| v.as_str().expect("class").to_owned())
            .collect()
    };

    let ab = items.iter().find(|i| involves(i, &a, &b)).expect("a-b");
    assert_eq!(classes(ab), ["structural_dependency"]);
    let ordered = ab.pointer("/relation/ordered").expect("ordered");
    assert_eq!(str_of(ordered, "dependency"), a.id().to_string());

    let ac = items.iter().find(|i| involves(i, &a, &c)).expect("a-c");
    assert_eq!(str_of(ac, "relation"), "concurrent");
    assert_eq!(classes(ac), ["structural", "unknown"]);
    let overlap = ac.pointer("/findings/0").expect("finding");
    assert_eq!(str_of(overlap, "kind"), "overlapping_path");
    assert_eq!(str_of(overlap, "path"), "src/a.rs");
    let side = ac.pointer("/evidence/first").expect("side");
    assert_eq!(str_of(side, "gap"), "no_evidence");
    assert_eq!(side.get("base"), Some(&Value::Null));
    assert!(
        answer
            .get("unknowns")
            .and_then(Value::as_array)
            .expect("unknowns")
            .is_empty()
    );
}

#[test]
fn conflict_cursors_round_trip_with_and_without_a_change() {
    let (h, [_, _, c]) = conflict_host(&[1, 2]);
    let whole = session(h, &[call("change_conflicts", Value::object())]);
    let (whole, _) = structured(&whole, 2);
    let all = whole
        .get("items")
        .and_then(Value::as_array)
        .expect("items")
        .clone();

    for first in [
        args(&[("page", Value::from(1u64))]),
        args(&[
            ("change", Value::from(c.id().to_string())),
            ("page", Value::from(1u64)),
        ]),
    ] {
        let narrowed = first.get("change").is_some();
        let mut joined = vec![];
        let mut request = first;
        loop {
            let (h, _) = conflict_host(&[1, 2]);
            let replies = session(h, &[call("change_conflicts", request)]);
            let (page, failed) = structured(&replies, 2);
            assert!(!failed);
            let items = page.get("items").and_then(Value::as_array).expect("items");
            joined.extend(items.iter().cloned());
            let Some(next) = page.get("next").and_then(Value::as_str) else {
                break;
            };
            request = args(&[("cursor", Value::from(next))]);
        }
        let expected: Vec<Value> = all
            .iter()
            .filter(|i| {
                !narrowed
                    || [str_of(i, "first"), str_of(i, "second")]
                        .contains(&c.id().to_string().as_str())
            })
            .cloned()
            .collect();
        assert_eq!(joined, expected);
    }
}

#[test]
fn bound_assessment_answers_order_and_mismatch_is_refused() {
    let (h, _) = conflict_host(&[1, 2]);
    let replies = session(h, &[call("integration_order", Value::object())]);
    let (order, failed) = structured(&replies, 2);
    assert!(!failed);
    let unknowns = order
        .get("unknowns")
        .and_then(Value::as_array)
        .expect("unknowns");
    assert!(unknowns.is_empty());

    let (h, _) = conflict_host(&[1]);
    let cases = [
        call("change_conflicts", Value::object()),
        call("integration_order", Value::object()),
    ];
    let replies = session(h, &cases);
    for id in [2, 3] {
        let (value, failed) = structured(&replies, id);
        assert!(failed);
        assert_eq!(str_of(&value, "error"), "assessment_mismatch");
    }
}

#[test]
fn without_an_assessment_conflicts_are_unassessed() {
    let (host, a, _) = host(&[MILL], 1);
    let id = Value::from(a.id().to_string());
    let cases = [
        call("change_conflicts", args(&[("change", id)])),
        call("change_conflicts", args(&[("depth", Value::from(2u64))])),
    ];
    let replies = session(host, &cases);
    let (answer, failed) = structured(&replies, 2);
    assert!(!failed);
    assert_eq!(answer.get("assessment"), Some(&Value::Null));
    let unknown = answer.pointer("/unknowns/0").expect("unknown");
    assert_eq!(str_of(unknown, "kind"), "interaction_unassessed");
    let (refused, failed) = structured(&replies, 3);
    assert!(failed);
    assert_eq!(str_of(&refused, "error"), "invalid_arguments");
}
