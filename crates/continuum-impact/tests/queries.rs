use continuum_closure::{Availability, Closure, Target, resolve};
use continuum_graph::*;
use continuum_impact::*;
use continuum_kernel::{
    Annotations, ChangeId, Dependency, DependencyKind, FileMode, FileState, GitBase, GitObjectId,
    GitPath, Modification, Provenance, PublishedChange, WorkingChange,
};
use continuum_store::{ChangeStore, Publication, StoreError};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Mutex;

const REPO: &str = "repo:mill";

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
        repository: key(REPO),
        path: path(text),
    }
}
fn component(name: &str) -> NodeId {
    NodeId::Component {
        repository: key(REPO),
        name: key(name),
    }
}
fn node(change: &PublishedChange) -> NodeId {
    NodeId::Change(change.id().clone())
}
fn edge(from: NodeId, kind: EdgeKind, to: NodeId) -> Edge {
    Edge::new(from, kind, to).expect("edge")
}
fn dep(id: &ChangeId, kind: DependencyKind) -> Dependency {
    Dependency {
        change: id.clone(),
        kind,
    }
}

fn change(blob: u8, paths: &[&str], dependencies: Vec<Dependency>) -> PublishedChange {
    WorkingChange {
        base: GitBase {
            repository: REPO.into(),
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
            actor: "agent:impact-test".into(),
            work_items: vec!["mill:903".into()],
        },
        annotations: Annotations::default(),
    }
    .publish()
    .expect("publish")
}

fn observe(source: &str, subject: NodeId, at: u8, edges: Vec<(Edge, Basis)>) -> Fact {
    let edges = edges
        .into_iter()
        .map(|(edge, basis)| ObservedEdge { edge, basis })
        .collect();
    Fact::Observation(
        Observation::new(key(source), subject, key(REPO), commit(at), edges).expect("observation"),
    )
}

/// a <- b <- c (required), c -optional-> missing; e independent; g outside the closure.
struct Fixture {
    a: PublishedChange,
    b: PublishedChange,
    c: PublishedChange,
    e: PublishedChange,
    g: PublishedChange,
    missing: ChangeId,
    target: Target,
    closure: Closure,
    facts: Vec<Fact>,
}

fn fixture() -> Fixture {
    let a = change(1, &["src/lib.rs"], vec![]);
    let b = change(
        2,
        &["Cargo.toml", "src/lib.rs"],
        vec![dep(a.id(), DependencyKind::Required)],
    );
    let missing = ChangeId::from_parts(1, 1, [0xdd; 32]).expect("id");
    let c = change(
        3,
        &["src/cli.rs"],
        vec![
            dep(b.id(), DependencyKind::Required),
            dep(&missing, DependencyKind::Optional),
        ],
    );
    let e = change(4, &["docs/x.md"], vec![]);
    let g = change(5, &["src/util.rs"], vec![]);
    let store = Memory::default();
    for published in [&a, &b, &c, &e, &g] {
        store.publish(published).expect("store");
    }
    let target = Target {
        repository: REPO.into(),
        revision: commit(0x11),
    };
    let closure = resolve(&store, &target, &[c.id().clone(), e.id().clone()]).expect("closure");
    let lib = file("src/lib.rs");
    let symbol = NodeId::Symbol(key("core::run"));
    let test = NodeId::Test(key("core::tests::run"));
    let mut facts: Vec<Fact> = [&a, &b, &c, &e, &g]
        .into_iter()
        .map(|p| Fact::Change(p.clone()))
        .collect();
    facts.extend([
        observe(
            "cargo",
            component("core"),
            0x11,
            vec![
                (
                    edge(component("core"), EdgeKind::Owns, lib.clone()),
                    Basis::Observed,
                ),
                (
                    edge(component("core"), EdgeKind::Owns, file("src/util.rs")),
                    Basis::Observed,
                ),
            ],
        ),
        observe(
            "cargo",
            component("cli"),
            0x10,
            vec![
                (
                    edge(component("cli"), EdgeKind::Owns, file("src/cli.rs")),
                    Basis::Observed,
                ),
                (
                    edge(component("cli"), EdgeKind::UsesComponent, component("core")),
                    Basis::Observed,
                ),
            ],
        ),
        observe(
            "symbols",
            lib.clone(),
            0x11,
            vec![(
                edge(lib, EdgeKind::Defines, symbol.clone()),
                Basis::Inferred,
            )],
        ),
        observe(
            "tests",
            test.clone(),
            0x11,
            vec![(edge(test, EdgeKind::Covers, symbol), Basis::Observed)],
        ),
    ]);
    Fixture {
        a,
        b,
        c,
        e,
        g,
        missing,
        target,
        closure,
        facts,
    }
}

const WIDE: TraversalLimits = TraversalLimits {
    max_depth: 8,
    max_nodes: 256,
};

fn ids(changes: &[&PublishedChange]) -> Vec<ChangeId> {
    changes.iter().map(|c| c.id().clone()).collect()
}

#[test]
fn dependencies_come_from_the_closure() {
    let f = fixture();
    let deps = dependencies(&f.closure, f.c.id()).expect("member");
    assert_eq!(deps.upstream, ids(&[&f.a, &f.b]));
    assert_eq!(deps.closure, *f.closure.id());
    assert_eq!(deps.deferred.len(), 1);
    assert_eq!(deps.deferred[0].optional, f.missing);
    assert_eq!(deps.deferred[0].availability, Availability::Absent);

    let root = dependencies(&f.closure, f.a.id()).expect("member");
    assert!(root.upstream.is_empty() && root.deferred.is_empty());
    assert_eq!(
        dependencies(&f.closure, f.g.id()),
        Err(QueryError::NotAMember(f.g.id().clone()))
    );
}

#[test]
fn candidate_order_explains_each_position() {
    let f = fixture();
    let candidate = order(&f.closure);
    let steps: Vec<ChangeId> = candidate.steps.iter().map(|s| s.change.clone()).collect();
    let members: Vec<ChangeId> = f.closure.members().iter().map(|m| m.id().clone()).collect();
    assert_eq!(steps, members);
    let b = candidate
        .steps
        .iter()
        .find(|s| s.change == *f.b.id())
        .expect("b");
    assert_eq!(b.after, vec![(f.a.id().clone(), DependencyKind::Required)]);
    let position = |id: &ChangeId| steps.iter().position(|s| s == id).expect("position");
    for step in &candidate.steps {
        for (dependency, _) in &step.after {
            assert!(position(dependency) < position(&step.change));
        }
    }
    assert_eq!(
        candidate.overlaps,
        vec![Overlap {
            first: f.a.id().clone(),
            second: f.b.id().clone(),
            paths: vec![path("src/lib.rs")],
        }]
    );
    assert_eq!(candidate.unknowns, vec![Unknown::InteractionUnassessed]);
    assert_eq!(candidate.deferred, f.closure.deferred());
}

#[test]
fn single_member_order_has_nothing_to_assess() {
    let store = Memory::default();
    let solo = change(9, &["a"], vec![]);
    store.publish(&solo).expect("store");
    let target = Target {
        repository: REPO.into(),
        revision: commit(0x11),
    };
    let closure = resolve(&store, &target, &[solo.id().clone()]).expect("closure");
    let candidate = order(&closure);
    assert!(candidate.unknowns.is_empty() && candidate.overlaps.is_empty());
}

#[test]
fn impact_reaches_interfaces_and_dependents_with_freshness() {
    let f = fixture();
    let graph = Graph::rebuild(f.facts.clone());
    let out = impact(&graph, &f.target, f.a.id(), WIDE).expect("impact");
    assert!(!out.truncated);
    assert!(out.unknowns.is_empty(), "{:?}", out.unknowns);

    let reached = |n: &NodeId| {
        out.interfaces
            .iter()
            .find(|x| &x.node == n)
            .expect("reached")
    };
    let lib = reached(&file("src/lib.rs"));
    assert_eq!(lib.path[0].freshness, Freshness::Declared);
    let core = reached(&component("core"));
    assert_eq!(
        core.path.last().map(|s| &s.freshness),
        Some(&Freshness::Current)
    );
    let cli = reached(&component("cli"));
    let stale = NodeId::Revision {
        repository: key(REPO),
        commit: commit(0x10),
    };
    assert_eq!(
        cli.path.last().map(|s| &s.freshness),
        Some(&Freshness::Stale(stale))
    );
    let symbol = reached(&NodeId::Symbol(key("core::run")));
    assert_eq!(symbol.path.last().map(|s| s.basis), Some(Basis::Inferred));
    reached(&NodeId::Test(key("core::tests::run")));
    // Only a's own paths: b's Cargo.toml and other changes' files are not interfaces.
    assert!(!out.interfaces.iter().any(|x| x.node == file("Cargo.toml")));

    let dependents: Vec<NodeId> = out.dependents.iter().map(|x| x.node.clone()).collect();
    assert_eq!(dependents, vec![node(&f.b), node(&f.c)]);
    assert_eq!(out.dependents[1].path.len(), 2);
}

#[test]
fn impact_reports_missing_ownership_coverage_and_projection() {
    let f = fixture();
    let graph = Graph::rebuild(f.facts.clone());
    let out = impact(&graph, &f.target, f.e.id(), WIDE).expect("impact");
    assert_eq!(
        out.unknowns,
        vec![
            Unknown::Unowned(file("docs/x.md")),
            Unknown::Uncovered(file("docs/x.md")),
        ]
    );
    // cli.rs is owned (stale observation) but no test covers it or its owner.
    let c = impact(&graph, &f.target, f.c.id(), WIDE).expect("impact");
    assert_eq!(c.unknowns, vec![Unknown::Uncovered(file("src/cli.rs"))]);

    let absent = impact(&graph, &f.target, &f.missing, WIDE).expect("impact");
    assert_eq!(
        absent.unknowns,
        vec![Unknown::NotInGraph(f.missing.clone())]
    );
    assert!(absent.interfaces.is_empty() && absent.dependents.is_empty());
}

#[test]
fn impact_respects_limits() {
    let f = fixture();
    let graph = Graph::rebuild(f.facts.clone());
    let tight = TraversalLimits {
        max_depth: 1,
        max_nodes: 256,
    };
    let out = impact(&graph, &f.target, f.a.id(), tight).expect("impact");
    assert!(out.truncated);
    assert_eq!(out.interfaces.len(), 1);
    assert_eq!(out.dependents.len(), 1);
}

#[test]
fn related_changes_carry_every_reason() {
    let f = fixture();
    let graph = Graph::rebuild(f.facts.clone());
    let out = related(&graph, &f.target, f.a.id(), WIDE).expect("related");
    let find = |n: &NodeId| {
        out.related
            .iter()
            .find(|r| &r.change == n)
            .expect("related")
    };
    let relations = |r: &Related| r.reasons.iter().map(|x| x.relation).collect::<Vec<_>>();
    assert_eq!(
        relations(find(&node(&f.b))),
        vec![Relation::SharedPath, Relation::Dependency]
    );
    let via_component = find(&node(&f.g));
    assert_eq!(relations(via_component), vec![Relation::SharedComponent]);
    assert_eq!(via_component.reasons[0].via.len(), 4);
    assert!(!out.related.iter().any(|r| r.change == node(&f.c)));

    let c = related(&graph, &f.target, f.c.id(), WIDE).expect("related");
    let missing = NodeId::Change(f.missing.clone());
    assert!(c.related.iter().any(|r| r.change == missing));
    assert_eq!(c.unknowns, vec![Unknown::Unmaterialized(missing)]);

    let one = TraversalLimits {
        max_depth: 8,
        max_nodes: 1,
    };
    let cut = related(&graph, &f.target, f.a.id(), one).expect("related");
    assert!(cut.truncated);
    assert_eq!(cut.related.len(), 1);
}

#[test]
fn invalid_target_is_refused() {
    let f = fixture();
    let graph = Graph::rebuild(f.facts.clone());
    let bad = Target {
        repository: String::new(),
        revision: commit(0x11),
    };
    assert_eq!(
        impact(&graph, &bad, f.a.id(), WIDE).map(|_| ()),
        Err(QueryError::InvalidTarget)
    );
}

/// Every query's answer as text, for the golden fixture and order-independence.
fn answers(f: &Fixture, graph: &Graph) -> String {
    let mut out = String::new();
    let path = |steps: &[Step]| {
        steps
            .iter()
            .map(|s| format!("{} {} {:?}", s.edge.kind(), far_name(s), s.freshness))
            .collect::<Vec<_>>()
            .join(" / ")
    };
    for (name, change) in [("a", &f.a), ("c", &f.c), ("e", &f.e)] {
        let imp = impact(graph, &f.target, change.id(), WIDE).expect("impact");
        for x in imp.interfaces.iter().chain(&imp.dependents) {
            let _ = writeln!(out, "impact {name}: {} <= {}", x.node, path(&x.path));
        }
        for u in &imp.unknowns {
            let _ = writeln!(out, "impact {name} unknown: {u:?}");
        }
        let rel = related(graph, &f.target, change.id(), WIDE).expect("related");
        for r in &rel.related {
            for reason in &r.reasons {
                let _ = writeln!(out, "related {name}: {} {:?}", r.change, reason.relation);
            }
        }
    }
    let candidate = order(&f.closure);
    for step in &candidate.steps {
        let _ = writeln!(out, "order: {} after {}", step.change, step.after.len());
    }
    out
}
fn far_name(step: &Step) -> String {
    format!("{}->{}", step.edge.from(), step.edge.to())
}

#[test]
fn answers_are_stable_and_order_independent() {
    let f = fixture();
    let expected = answers(&f, &Graph::rebuild(f.facts.clone()));
    let mut reversed = f.facts.clone();
    reversed.reverse();
    assert_eq!(answers(&f, &Graph::rebuild(reversed)), expected);

    let fixture_path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/answers.txt");
    if std::env::var_os("CONTINUUM_BLESS").is_some() {
        std::fs::write(fixture_path, &expected).expect("bless");
    }
    let golden = std::fs::read_to_string(fixture_path)
        .expect("fixture")
        .replace("\r\n", "\n");
    assert_eq!(expected, golden);
}
