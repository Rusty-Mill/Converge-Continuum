use continuum_closure::{Closure, Target, resolve};
use continuum_graph::*;
use continuum_impact::{Freshness, QueryError, Unknown};
use continuum_intel::*;
use continuum_kernel::{
    Annotations, ChangeId, Dependency, DependencyKind, FileMode, FileState, GitBase, GitObjectId,
    GitPath, Modification, Provenance, PublishedChange, WorkingChange,
};
use continuum_store::{ChangeStore, Publication, StoreError};
use std::collections::BTreeMap;
use std::sync::Mutex;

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
fn component(repository: &str, name: &str) -> NodeId {
    NodeId::Component {
        repository: key(repository),
        name: key(name),
    }
}
fn edge(from: NodeId, kind: EdgeKind, to: NodeId) -> Edge {
    Edge::new(from, kind, to).expect("edge")
}

fn change(blob: u8, paths: &[&str], dependencies: Vec<Dependency>) -> PublishedChange {
    change_in(MILL, blob, paths, dependencies)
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
            actor: "agent:intel-test".into(),
            work_items: vec!["mill:904".into()],
        },
        annotations: Annotations::default(),
    }
    .publish()
    .expect("publish")
}

fn observe(repository: &str, subject: NodeId, at: u8, edges: Vec<Edge>) -> Fact {
    let edges = edges
        .into_iter()
        .map(|edge| ObservedEdge {
            edge,
            basis: Basis::Observed,
        })
        .collect();
    let observation = Observation::new(key("cargo"), subject, key(repository), commit(at), edges);
    Fact::Observation(observation.expect("observation"))
}

/// `a` touches three files owned by `mill:core`; `b` requires `a`. `other:ext` (another
/// repository) uses `mill:core`, and `mill:app` uses `other:ext`, so `mill:app` is only
/// explained through the other repository.
struct Fixture {
    a: PublishedChange,
    b: PublishedChange,
    closure: Closure,
    graph: Graph,
}

fn fixture() -> Fixture {
    let a = change(1, &["src/a.rs", "src/b.rs", "src/c.rs"], vec![]);
    let required = Dependency {
        change: a.id().clone(),
        kind: DependencyKind::Required,
    };
    let b = change(2, &["src/d.rs"], vec![required]);
    let store = Memory::default();
    for published in [&a, &b] {
        store.publish(published).expect("store");
    }
    let target = Target {
        repository: MILL.into(),
        revision: commit(0x11),
    };
    let closure = resolve(&store, &target, &[b.id().clone()]).expect("closure");
    let core = component(MILL, "core");
    let owns = ["src/a.rs", "src/b.rs", "src/c.rs", "src/d.rs"]
        .map(|p| edge(core.clone(), EdgeKind::Owns, file(p)));
    let ext = component(OTHER, "ext");
    let app = component(MILL, "app");
    let graph = Graph::rebuild([
        Fact::Change(a.clone()),
        Fact::Change(b.clone()),
        observe(MILL, core.clone(), 0x11, owns.to_vec()),
        observe(
            OTHER,
            ext.clone(),
            0x33,
            vec![edge(ext.clone(), EdgeKind::UsesComponent, core)],
        ),
        observe(
            MILL,
            app.clone(),
            0x10,
            vec![edge(app, EdgeKind::UsesComponent, ext)],
        ),
    ]);
    Fixture {
        a,
        b,
        closure,
        graph,
    }
}

fn mill() -> Scope {
    Scope::new([MILL.to_owned()])
}
fn both() -> Scope {
    Scope::new([MILL.to_owned(), OTHER.to_owned()])
}
fn budget(page: usize) -> Budget {
    Budget::new(8, 256, page).expect("budget")
}

fn interface_nodes(answer: &Answer) -> Vec<NodeId> {
    answer
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Interface(f) => Some(f.node.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn budgets_are_validated() {
    assert!(Budget::new(MAX_DEPTH, MAX_NODES, MAX_PAGE).is_ok());
    assert!(Budget::new(0, 0, 1).is_ok());
    for (depth, nodes, page) in [
        (MAX_DEPTH + 1, 1, 1),
        (1, MAX_NODES + 1, 1),
        (1, 1, 0),
        (1, 1, MAX_PAGE + 1),
    ] {
        assert_eq!(
            Budget::new(depth, nodes, page),
            Err(IntelError::InvalidBudget)
        );
    }
}

#[test]
fn a_scope_without_the_target_repository_is_refused() {
    let f = fixture();
    let intel = Intelligence::new(&f.graph, &f.closure, Snapshot(1));
    let scope = Scope::new([OTHER.to_owned()]);
    for request in [
        Request::Order,
        Request::Dependencies(f.b.id().clone()),
        Request::Impact(f.a.id().clone()),
    ] {
        let refused = intel.query(&scope, request, budget(8));
        assert_eq!(refused, Err(IntelError::Unauthorized));
    }
}

#[test]
fn answers_name_snapshot_closure_and_revision() {
    let f = fixture();
    let intel = Intelligence::new(&f.graph, &f.closure, Snapshot(7));
    let answer = intel
        .query(&mill(), Request::Order, budget(8))
        .expect("order");
    assert_eq!(answer.snapshot, Snapshot(7));
    assert_eq!(&answer.closure, f.closure.id());
    let expected = NodeId::Revision {
        repository: key(MILL),
        commit: commit(0x11),
    };
    assert_eq!(answer.revision, expected);
    let order: Vec<ChangeId> = answer
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Step(s) => Some(s.change.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(order, vec![f.a.id().clone(), f.b.id().clone()]);
    assert!(answer.unknowns.contains(&Unknown::InteractionUnassessed));
}

#[test]
fn pages_concatenate_to_the_whole_answer() {
    let f = fixture();
    let intel = Intelligence::new(&f.graph, &f.closure, Snapshot(1));
    let request = Request::Impact(f.a.id().clone());
    let whole = intel
        .query(&both(), request.clone(), budget(MAX_PAGE))
        .expect("whole");
    assert!(whole.next.is_none());
    assert!(whole.total > 4, "fixture yields several items");

    let mut pages = vec![intel.query(&both(), request, budget(2)).expect("first")];
    while let Some(cursor) = pages.last().and_then(|p| p.next.clone()) {
        pages.push(intel.resume(&both(), &cursor).expect("next"));
    }
    assert!(pages.iter().all(|p| p.items.len() <= 2));
    assert!(pages.iter().all(|p| p.total == whole.total));
    let joined: Vec<Item> = pages.into_iter().flat_map(|p| p.items).collect();
    assert_eq!(joined, whole.items);
}

#[test]
fn a_cursor_from_another_snapshot_is_stale() {
    let f = fixture();
    let old = Intelligence::new(&f.graph, &f.closure, Snapshot(1));
    let first = old
        .query(&mill(), Request::Impact(f.a.id().clone()), budget(1))
        .expect("first");
    let cursor = first.next.expect("more pages");
    let new = Intelligence::new(&f.graph, &f.closure, Snapshot(2));
    assert_eq!(new.resume(&mill(), &cursor), Err(IntelError::StaleCursor));
}

#[test]
fn scope_is_checked_again_on_resume() {
    let f = fixture();
    let intel = Intelligence::new(&f.graph, &f.closure, Snapshot(1));
    let first = intel
        .query(&mill(), Request::Impact(f.a.id().clone()), budget(1))
        .expect("first");
    let cursor = first.next.expect("more pages");
    let narrowed = Scope::new([]);
    assert_eq!(
        intel.resume(&narrowed, &cursor),
        Err(IntelError::Unauthorized)
    );
}

#[test]
fn out_of_scope_nodes_and_paths_are_withheld() {
    let f = fixture();
    let intel = Intelligence::new(&f.graph, &f.closure, Snapshot(1));
    let request = Request::Impact(f.a.id().clone());
    let open = intel
        .query(&both(), request.clone(), budget(MAX_PAGE))
        .expect("open");
    let ext = component(OTHER, "ext");
    let app = component(MILL, "app");
    assert!(interface_nodes(&open).contains(&ext));
    assert!(interface_nodes(&open).contains(&app));
    assert!(!open.partial);
    assert!(!open.withheld);

    let narrow = intel
        .query(&mill(), request, budget(MAX_PAGE))
        .expect("narrow");
    let nodes = interface_nodes(&narrow);
    assert!(!nodes.contains(&ext), "other-repository node withheld");
    assert!(
        !nodes.contains(&app),
        "path through other repository withheld"
    );
    assert!(nodes.contains(&component(MILL, "core")));
    assert!(narrow.partial);
    assert!(narrow.withheld);
    assert_eq!(narrow.total, open.total - 2);
}

#[test]
fn budget_truncation_marks_the_answer_partial() {
    let f = fixture();
    let intel = Intelligence::new(&f.graph, &f.closure, Snapshot(1));
    let tight = Budget::new(1, 256, 8).expect("budget");
    let answer = intel
        .query(&both(), Request::Impact(f.a.id().clone()), tight)
        .expect("impact");
    assert!(answer.partial);
    assert!(!answer.withheld);
}

#[test]
fn freshness_is_relative_to_the_answer_revision() {
    let f = fixture();
    let intel = Intelligence::new(&f.graph, &f.closure, Snapshot(1));
    let answer = intel
        .query(&both(), Request::Impact(f.a.id().clone()), budget(MAX_PAGE))
        .expect("impact");
    let app = answer
        .items
        .iter()
        .find_map(|item| match item {
            Item::Interface(f) if f.node == component(MILL, "app") => Some(f),
            _ => None,
        })
        .expect("app reached");
    let last = app.path.last().expect("path");
    let observed_at = NodeId::Revision {
        repository: key(MILL),
        commit: commit(0x10),
    };
    assert_eq!(last.freshness, Freshness::Stale(observed_at));
}

#[test]
fn provenance_names_facts_with_basis_and_revision() {
    let f = fixture();
    let intel = Intelligence::new(&f.graph, &f.closure, Snapshot(1));
    let owns = edge(component(MILL, "core"), EdgeKind::Owns, file("src/a.rs"));
    let answer = intel
        .query(&mill(), Request::Provenance(owns), budget(8))
        .expect("provenance");
    let expected = Item::Evidence(Evidence {
        fact: FactKey::Observation {
            source: key("cargo"),
            subject: component(MILL, "core"),
        },
        basis: Basis::Observed,
        at: Some(NodeId::Revision {
            repository: key(MILL),
            commit: commit(0x11),
        }),
    });
    assert_eq!(answer.items, vec![expected]);

    let uses = edge(
        component(OTHER, "ext"),
        EdgeKind::UsesComponent,
        component(MILL, "core"),
    );
    let hidden = intel
        .query(&mill(), Request::Provenance(uses), budget(8))
        .expect("provenance");
    assert!(hidden.items.is_empty());
    assert!(hidden.withheld);
}

#[test]
fn query_errors_pass_through() {
    let f = fixture();
    let intel = Intelligence::new(&f.graph, &f.closure, Snapshot(1));
    let stranger = ChangeId::from_parts(1, 1, [0xee; 32]).expect("id");
    let answer = intel.query(&mill(), Request::Dependencies(stranger.clone()), budget(8));
    assert_eq!(
        answer,
        Err(IntelError::Query(QueryError::NotAMember(stranger)))
    );
}

fn test_node(name: &str) -> NodeId {
    NodeId::Test(key(name))
}

#[test]
fn steps_rest_only_on_visible_origins() {
    let mut f = fixture();
    // A test observed at another repository's revision covers a mill file.
    let covers = edge(test_node("t1"), EdgeKind::Covers, file("src/a.rs"));
    f.graph
        .apply(&observe(OTHER, test_node("t1"), 0x44, vec![covers]));
    let intel = Intelligence::new(&f.graph, &f.closure, Snapshot(1));
    let request = Request::Impact(f.a.id().clone());

    let open = intel
        .query(&both(), request.clone(), budget(MAX_PAGE))
        .expect("open");
    assert!(interface_nodes(&open).contains(&test_node("t1")));
    let uncovered = Unknown::Uncovered(file("src/a.rs"));
    assert!(!open.unknowns.contains(&uncovered));

    let narrow = intel
        .query(&mill(), request, budget(MAX_PAGE))
        .expect("narrow");
    assert!(!interface_nodes(&narrow).contains(&test_node("t1")));
    assert!(narrow.withheld && narrow.partial);
    assert!(
        narrow.unknowns.contains(&uncovered),
        "coverage seen only out of scope is a gap"
    );
    let text = format!("{narrow:?}");
    assert!(!text.contains("other"), "no other-repository data: {text}");
}

#[test]
fn provenance_of_an_edge_touching_another_repository_is_withheld() {
    let mut f = fixture();
    let covers = edge(test_node("t2"), EdgeKind::Covers, component(OTHER, "ext"));
    f.graph
        .apply(&observe(MILL, test_node("t2"), 0x11, vec![covers.clone()]));
    let intel = Intelligence::new(&f.graph, &f.closure, Snapshot(1));
    let answer = intel
        .query(&mill(), Request::Provenance(covers.clone()), budget(8))
        .expect("provenance");
    assert!(answer.items.is_empty());
    assert!(answer.withheld);
    let steps = intel.evidence(&mill(), &covers).expect("evidence");
    assert!(steps.evidence.is_empty());
    let open = intel.evidence(&both(), &covers).expect("evidence");
    assert_eq!(open.evidence.len(), 1);
    assert!(!open.truncated);
}

#[test]
fn an_out_of_scope_change_reads_as_unknown() {
    let mut f = fixture();
    let foreign = change_in(OTHER, 9, &["lib.rs"], vec![]);
    f.graph.apply(&Fact::Change(foreign.clone()));
    let intel = Intelligence::new(&f.graph, &f.closure, Snapshot(1));
    let stranger = ChangeId::from_parts(1, 1, [0xee; 32]).expect("id");
    for request in [Request::Impact, Request::Related] {
        let hidden = intel
            .query(&mill(), request(foreign.id().clone()), budget(8))
            .expect("hidden");
        let unknown = intel
            .query(&mill(), request(stranger.clone()), budget(8))
            .expect("unknown");
        assert_eq!(hidden.items, unknown.items);
        assert_eq!(
            (hidden.partial, hidden.withheld),
            (unknown.partial, unknown.withheld)
        );
        assert_eq!(
            hidden.unknowns,
            vec![Unknown::NotInGraph(foreign.id().clone())]
        );
        assert_eq!(
            unknown.unknowns,
            vec![Unknown::NotInGraph(stranger.clone())]
        );
    }
    let visible = intel.query(&both(), Request::Impact(foreign.id().clone()), budget(8));
    assert_eq!(
        visible,
        Err(IntelError::Query(QueryError::RepositoryMismatch))
    );
}

#[test]
fn deferred_storage_elsewhere_is_withheld() {
    let foreign = change_in(OTHER, 9, &["lib.rs"], vec![]);
    let optional = Dependency {
        change: foreign.id().clone(),
        kind: DependencyKind::Optional,
    };
    let member = change(3, &["src/e.rs"], vec![optional]);
    let store = Memory::default();
    store.publish(&member).expect("store");
    store.publish(&foreign).expect("store");
    let target = Target {
        repository: MILL.into(),
        revision: commit(0x11),
    };
    let closure = resolve(&store, &target, &[member.id().clone()]).expect("closure");
    let graph = Graph::rebuild([Fact::Change(member.clone()), Fact::Change(foreign.clone())]);
    let intel = Intelligence::new(&graph, &closure, Snapshot(1));
    let request = Request::Dependencies(member.id().clone());
    let narrow = intel
        .query(&mill(), request.clone(), budget(8))
        .expect("narrow");
    assert!(narrow.items.is_empty());
    assert!(narrow.withheld);
    let open = intel.query(&both(), request, budget(8)).expect("open");
    assert!(matches!(open.items.as_slice(), [Item::Deferred(_)]));
    // Without the graph naming its repository, storage elsewhere stays hidden.
    let bare = Graph::rebuild([Fact::Change(member.clone())]);
    let intel = Intelligence::new(&bare, &closure, Snapshot(1));
    let blind = intel
        .query(
            &both(),
            Request::Dependencies(member.id().clone()),
            budget(8),
        )
        .expect("blind");
    assert!(blind.items.is_empty() && blind.withheld);
}

#[test]
fn related_reasons_through_another_repository_are_withheld() {
    let mut f = fixture();
    let sharer = change(5, &["src/z.rs"], vec![]);
    f.graph.apply(&Fact::Change(sharer.clone()));
    // Only an observation made at another repository's revision says `core` owns z.rs.
    let owns = edge(component(MILL, "core"), EdgeKind::Owns, file("src/z.rs"));
    f.graph
        .apply(&observe(OTHER, test_node("scan"), 0x44, vec![owns]));
    let intel = Intelligence::new(&f.graph, &f.closure, Snapshot(1));
    let related = |scope: &Scope| -> Vec<NodeId> {
        let answer = intel
            .query(scope, Request::Related(f.a.id().clone()), budget(MAX_PAGE))
            .expect("related");
        answer
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Related(r) => Some(r.change.clone()),
                _ => None,
            })
            .collect()
    };
    let sharer = NodeId::Change(sharer.id().clone());
    assert!(related(&both()).contains(&sharer));
    assert!(!related(&mill()).contains(&sharer));
}

#[test]
fn an_observation_about_a_hidden_change_is_not_evidence() {
    let mut f = fixture();
    let foreign = change_in(OTHER, 9, &["lib.rs"], vec![]);
    f.graph.apply(&Fact::Change(foreign.clone()));
    // Observed at a mill revision, between mill nodes, but about a change of `other`.
    let owns = edge(component(MILL, "core"), EdgeKind::Owns, file("src/a.rs"));
    let subject = NodeId::Change(foreign.id().clone());
    f.graph
        .apply(&observe(MILL, subject.clone(), 0x11, vec![owns.clone()]));
    let intel = Intelligence::new(&f.graph, &f.closure, Snapshot(1));
    let mentions = |answer: &Answer| format!("{answer:?}").contains(&foreign.id().to_string());

    let steps = intel.evidence(&mill(), &owns).expect("evidence");
    assert_eq!(steps.evidence.len(), 1, "only the mill observation");
    assert!(!format!("{steps:?}").contains(&foreign.id().to_string()));
    let provenance = intel
        .query(&mill(), Request::Provenance(owns.clone()), budget(8))
        .expect("provenance");
    assert!(provenance.withheld && !mentions(&provenance));
    let impact = intel
        .query(&mill(), Request::Impact(f.a.id().clone()), budget(MAX_PAGE))
        .expect("impact");
    assert!(!mentions(&impact));

    let open = intel.evidence(&both(), &owns).expect("evidence");
    assert_eq!(open.evidence.len(), 2);
}
