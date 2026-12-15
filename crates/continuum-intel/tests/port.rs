use continuum_closure::{Closure, Target, resolve};
use continuum_graph::*;
use continuum_intel::{Intelligence, Snapshot};
use continuum_kernel::{
    Annotations, ChangeId, Dependency, DependencyKind, FileMode, FileState, GitBase, GitObjectId,
    GitPath, Modification, Provenance, PublishedChange, WorkingChange,
};
use continuum_ports::{
    AuthContext, Finding, IntelQuery, IntelligencePort, Permission, PortError, Principal,
    RepositoryId, Subject, compat,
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

fn repo(name: &str) -> RepositoryId {
    RepositoryId::new(name).expect("repository")
}

fn reader(repositories: &[&str]) -> AuthContext {
    let grants = repositories
        .iter()
        .map(|r| (Permission::ReadIntelligence, repo(r)));
    AuthContext::new(Principal::new("agent:reader").expect("principal"), grants)
}

fn interfaces(findings: &[Finding]) -> Vec<&str> {
    findings
        .iter()
        .filter_map(|f| match f {
            Finding::Interface(name) => Some(name.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn intelligence_passes_the_port_suite() {
    let f = fixture();
    let intel = Intelligence::new(&f.graph, &f.closure, Snapshot(1));
    for query in [
        IntelQuery::Impact(f.a.id().clone()),
        IntelQuery::Dependencies(f.b.id().clone()),
        IntelQuery::Conflicts(f.b.id().clone()),
    ] {
        compat::intelligence_port(&intel, &repo(MILL), &query).expect("compatible");
    }
}

#[test]
fn scope_comes_from_grants_not_the_caller() {
    let f = fixture();
    let intel = Intelligence::new(&f.graph, &f.closure, Snapshot(1));
    let query = IntelQuery::Impact(f.a.id().clone());
    let narrow =
        IntelligencePort::query(&intel, &reader(&[MILL]), &repo(MILL), &query).expect("mill");
    let wide = IntelligencePort::query(&intel, &reader(&[MILL, OTHER]), &repo(MILL), &query)
        .expect("both");
    let app = component(MILL, "app").to_string();
    assert!(!interfaces(&narrow.value.findings).contains(&app.as_str()));
    assert!(interfaces(&wide.value.findings).contains(&app.as_str()));
    assert!(
        !narrow.value.complete,
        "withheld findings must mark the page incomplete"
    );
    assert_eq!(narrow.revision.revision, commit(0x11));
    assert_eq!(
        narrow.evidence.len(),
        1,
        "the closure identity backs the answer"
    );
}

#[test]
fn queries_map_to_port_findings() {
    let f = fixture();
    let intel = Intelligence::new(&f.graph, &f.closure, Snapshot(1));
    let auth = reader(&[MILL]);
    let deps = IntelligencePort::query(
        &intel,
        &auth,
        &repo(MILL),
        &IntelQuery::Dependencies(f.b.id().clone()),
    )
    .expect("dependencies");
    assert_eq!(deps.value.findings, [Finding::Upstream(f.a.id().clone())]);
    let conflicts = IntelligencePort::query(
        &intel,
        &auth,
        &repo(MILL),
        &IntelQuery::Conflicts(f.b.id().clone()),
    )
    .expect("conflicts");
    assert!(conflicts.value.findings.is_empty());
    assert!(
        !conflicts.value.complete,
        "unassessed interaction is not a complete answer"
    );
}

#[test]
fn port_errors_are_typed() {
    let f = fixture();
    let intel = Intelligence::new(&f.graph, &f.closure, Snapshot(1));
    let query = IntelQuery::Impact(f.a.id().clone());
    let none = reader(&[]);
    assert!(matches!(
        IntelligencePort::query(&intel, &none, &repo(MILL), &query),
        Err(PortError::Forbidden { .. })
    ));
    let other = IntelligencePort::query(&intel, &reader(&[OTHER]), &repo(OTHER), &query);
    assert!(matches!(other, Err(PortError::Invalid(_))));
    let stranger = change(9, &["src/z.rs"], vec![]);
    let missing = IntelligencePort::query(
        &intel,
        &reader(&[MILL]),
        &repo(MILL),
        &IntelQuery::Dependencies(stranger.id().clone()),
    );
    assert_eq!(
        missing,
        Err(PortError::NotFound(Subject::Change(stranger.id().clone())))
    );
}
