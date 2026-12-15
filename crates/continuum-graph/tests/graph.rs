use continuum_graph::*;
use continuum_kernel::{
    Annotations, ChangeId, Dependency, DependencyKind, Disposition, FileMode, FileState, GitBase,
    GitObjectId, GitPath, Modification, Provenance, PublishedChange, SupersessionRecord,
    WorkingChange,
};

const REPO: &str = "repo:mill";

fn key(text: &str) -> Key {
    Key::new(text).expect("test key")
}
fn path(text: &str) -> GitPath {
    GitPath::new(text.as_bytes().to_vec()).expect("test path")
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
    Edge::new(from, kind, to).expect("test edge")
}

fn change(
    blob: u8,
    paths: &[&str],
    parents: &[&PublishedChange],
    dependencies: &[(ChangeId, DependencyKind)],
) -> PublishedChange {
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
        parents: parents.iter().map(|p| p.id().clone()).collect(),
        dependencies: dependencies
            .iter()
            .map(|(change, kind)| Dependency {
                change: change.clone(),
                kind: *kind,
            })
            .collect(),
        provenance: Provenance {
            actor: "agent:graph-test".into(),
            work_items: vec!["mill:900".into()],
        },
        annotations: Annotations::default(),
    }
    .publish()
    .expect("publish")
}

fn observe(source: &str, subject: NodeId, edges: Vec<(Edge, Basis)>) -> Fact {
    let edges = edges
        .into_iter()
        .map(|(edge, basis)| ObservedEdge { edge, basis })
        .collect();
    Fact::Observation(
        Observation::new(key(source), subject, key(REPO), commit(0x11), edges)
            .expect("observation"),
    )
}

/// A replayable sample: three changes, a dangling optional dependency, a supersession
/// record and one observation of every enrichment kind.
struct Sample {
    a: PublishedChange,
    b: PublishedChange,
    c: PublishedChange,
    missing: ChangeId,
    core: Vec<Fact>,
    enrichment: Vec<Fact>,
}

fn sample() -> Sample {
    let a = change(0x01, &["src/lib.rs"], &[], &[]);
    let b = change(0x02, &["Cargo.toml", "src/lib.rs"], &[&a], &[]);
    let missing = ChangeId::from_parts(1, 1, [0xdd; 32]).expect("id");
    let c = change(
        0x03,
        &["src/cli.rs"],
        &[&a],
        &[
            (b.id().clone(), DependencyKind::Required),
            (missing.clone(), DependencyKind::Optional),
        ],
    );
    let replaced = SupersessionRecord::new(
        a.id().clone(),
        Disposition::Replaced(b.id().clone()),
        Provenance {
            actor: "agent:graph-test".into(),
            work_items: vec![],
        },
    )
    .expect("record");
    let withdrawn = SupersessionRecord::new(
        c.id().clone(),
        Disposition::Withdrawn,
        Provenance {
            actor: "agent:reviewer".into(),
            work_items: vec!["mill:900".into()],
        },
    )
    .expect("record");
    let core = vec![
        Fact::Change(a.clone()),
        Fact::Change(b.clone()),
        Fact::Change(c.clone()),
        Fact::Supersession(replaced),
        Fact::Supersession(withdrawn),
    ];
    let lib = file("src/lib.rs");
    let symbol = NodeId::Symbol(key("core::run"));
    let test = NodeId::Test(key("core::tests::run"));
    let txn = NodeId::TransactionVersion(key("txn:1@v1"));
    let enrichment = vec![
        observe(
            "cargo",
            component("core"),
            vec![
                (
                    edge(
                        component("core"),
                        EdgeKind::ComponentOf,
                        NodeId::Repository(key(REPO)),
                    ),
                    Basis::Observed,
                ),
                (
                    edge(component("core"), EdgeKind::Owns, lib.clone()),
                    Basis::Observed,
                ),
            ],
        ),
        observe(
            "cargo",
            component("cli"),
            vec![(
                edge(component("cli"), EdgeKind::UsesComponent, component("core")),
                Basis::Observed,
            )],
        ),
        observe(
            "symbols",
            lib.clone(),
            vec![(
                edge(lib.clone(), EdgeKind::Defines, symbol.clone()),
                Basis::Inferred,
            )],
        ),
        observe(
            "tests",
            test.clone(),
            vec![(
                edge(test.clone(), EdgeKind::Covers, symbol),
                Basis::Observed,
            )],
        ),
        observe(
            "integration",
            txn.clone(),
            vec![
                (
                    edge(txn.clone(), EdgeKind::Includes, node(&b)),
                    Basis::Observed,
                ),
                (
                    edge(
                        NodeId::IntegrationGroup(key("group:1")),
                        EdgeKind::Groups,
                        txn,
                    ),
                    Basis::Observed,
                ),
            ],
        ),
        observe(
            "ci",
            NodeId::Evidence(key("ci:run-7")),
            vec![(
                edge(
                    NodeId::Evidence(key("ci:run-7")),
                    EdgeKind::Supports,
                    node(&b),
                ),
                Basis::Observed,
            )],
        ),
        observe(
            "ci",
            NodeId::Metric(key("ci:run-7/duration")),
            vec![(
                edge(
                    NodeId::Metric(key("ci:run-7/duration")),
                    EdgeKind::Measures,
                    node(&b),
                ),
                Basis::Observed,
            )],
        ),
    ];
    Sample {
        a,
        b,
        c,
        missing,
        core,
        enrichment,
    }
}

fn all(sample: &Sample) -> Vec<Fact> {
    sample
        .core
        .iter()
        .chain(&sample.enrichment)
        .cloned()
        .collect()
}

/// Deterministic permutation (Fisher-Yates over a fixed LCG); no RNG dependency.
fn shuffled(mut facts: Vec<Fact>, seed: u64) -> Vec<Fact> {
    let mut state = seed;
    for i in (1..facts.len()).rev() {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let j = (state >> 33) as usize % (i + 1);
        facts.swap(i, j);
    }
    facts
}

const WIDE: TraversalLimits = TraversalLimits {
    max_depth: 16,
    max_nodes: 1024,
};

#[test]
fn incremental_orders_equal_cold_rebuild() {
    let s = sample();
    let cold = Graph::rebuild(all(&s));
    for seed in 0..32 {
        let mut graph = Graph::new();
        for fact in shuffled(all(&s), seed) {
            assert_eq!(graph.apply(&fact), Applied::Added);
        }
        assert_eq!(graph, cold, "seed {seed}");
        assert_eq!(graph.to_string(), cold.to_string());
    }
}

#[test]
fn replay_matches_fixture() {
    let s = sample();
    let dump = Graph::rebuild(all(&s)).to_string();
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/sample.graph");
    if std::env::var_os("CONTINUUM_BLESS").is_some() {
        std::fs::write(path, &dump).expect("bless fixture");
    }
    let expected = std::fs::read_to_string(path)
        .expect("fixture")
        .replace("\r\n", "\n");
    assert_eq!(dump, expected);
}

#[test]
fn reapplying_is_idempotent() {
    let s = sample();
    let mut graph = Graph::rebuild(all(&s));
    let before = graph.clone();
    for fact in all(&s) {
        assert_eq!(graph.apply(&fact), Applied::Unchanged);
    }
    assert_eq!(graph, before);
}

#[test]
fn reobservation_invalidates_only_its_own_edges() {
    let s = sample();
    let mut graph = Graph::rebuild(all(&s));
    let lib = file("src/lib.rs");
    let renamed = NodeId::Symbol(key("core::start"));
    let update = observe(
        "symbols",
        lib.clone(),
        vec![(
            edge(lib.clone(), EdgeKind::Defines, renamed.clone()),
            Basis::Observed,
        )],
    );
    assert_eq!(graph.apply(&update), Applied::Replaced);
    assert!(graph.contains(&renamed));
    // The old symbol stays only because the test analyzer's own observation names it;
    // the symbol analyzer's old Defines edge is gone.
    assert!(graph.contains(&NodeId::Symbol(key("core::run"))));
    assert!(
        !graph
            .neighbors(&lib, Direction::Outgoing)
            .iter()
            .any(|e| e.to() == &NodeId::Symbol(key("core::run")))
    );

    let mut expected = all(&s);
    expected.push(update);
    assert_eq!(graph, Graph::rebuild(expected));
}

#[test]
fn missing_enrichment_leaves_the_core_intact() {
    let s = sample();
    let core = Graph::rebuild(s.core.clone());
    let mut graph = Graph::rebuild(all(&s));
    for fact in &s.enrichment {
        assert!(graph.retract(&fact.key()));
    }
    assert_eq!(graph, core);
    assert!(!graph.retract(&s.enrichment[0].key()));
}

#[test]
fn shared_edges_survive_retracting_one_origin() {
    let s = sample();
    let mut graph = Graph::rebuild(s.core.clone());
    let file_of = edge(
        file("src/lib.rs"),
        EdgeKind::FileOf,
        NodeId::Repository(key(REPO)),
    );
    assert_eq!(graph.origins(&file_of).len(), 2);
    graph.retract(&FactKey::Change(s.a.id().clone()));
    let origins = graph.origins(&file_of);
    assert_eq!(origins.len(), 1);
    assert_eq!(origins[0].fact, &FactKey::Change(s.b.id().clone()));
}

#[test]
fn dangling_references_are_projected_and_released() {
    let s = sample();
    let mut graph = Graph::rebuild(s.core.clone());
    let missing = NodeId::Change(s.missing.clone());
    assert!(graph.contains(&missing));
    assert!(!graph.contains_fact(&FactKey::Change(s.missing.clone())));
    graph.retract(&FactKey::Change(s.c.id().clone()));
    assert!(!graph.contains(&missing));
}

#[test]
fn edges_carry_basis_and_revision() {
    let s = sample();
    let graph = Graph::rebuild(all(&s));
    let revision = NodeId::Revision {
        repository: key(REPO),
        commit: commit(0x11),
    };
    let derived = edge(node(&s.c), EdgeKind::DerivedFrom, node(&s.a));
    let origins = graph.origins(&derived);
    assert_eq!(origins.len(), 1);
    assert_eq!(origins[0].basis, Basis::Declared);
    assert_eq!(origins[0].at, Some(&revision));

    let replaced = edge(node(&s.a), EdgeKind::ReplacedBy, node(&s.b));
    assert_eq!(graph.origins(&replaced)[0].at, None);

    let defines = edge(
        file("src/lib.rs"),
        EdgeKind::Defines,
        NodeId::Symbol(key("core::run")),
    );
    let origins = graph.origins(&defines);
    assert_eq!(origins[0].basis, Basis::Inferred);
    assert_eq!(origins[0].at, Some(&revision));
}

#[test]
fn schema_rejects_illegal_edges_and_observations() {
    let agent = NodeId::Agent(key("agent:x"));
    assert_eq!(
        Edge::new(agent.clone(), EdgeKind::Touches, file("a")),
        Err(SchemaError::InvalidEndpoints {
            kind: EdgeKind::Touches,
            from: NodeKind::Agent,
            to: NodeKind::File,
        })
    );
    assert!(
        Edge::new(
            NodeId::Metric(key("m")),
            EdgeKind::Measures,
            NodeId::Metric(key("n"))
        )
        .is_err()
    );
    assert_eq!(Key::new(""), Err(SchemaError::InvalidKey));
    assert_eq!(Key::new("a\0b"), Err(SchemaError::InvalidKey));

    let owns = edge(component("core"), EdgeKind::Owns, file("a"));
    let build = |edges: Vec<ObservedEdge>| {
        Observation::new(key("cargo"), component("core"), key(REPO), commit(1), edges)
    };
    assert_eq!(
        build(vec![ObservedEdge {
            edge: owns.clone(),
            basis: Basis::Declared
        }]),
        Err(SchemaError::DeclaredObservation)
    );
    assert_eq!(
        build(vec![
            ObservedEdge {
                edge: owns.clone(),
                basis: Basis::Observed
            },
            ObservedEdge {
                edge: owns,
                basis: Basis::Inferred
            },
        ]),
        Err(SchemaError::Duplicate)
    );
}

#[test]
fn traversal_explains_affected_interfaces() {
    let s = sample();
    let graph = Graph::rebuild(all(&s));
    // Change -> touched files -> defined symbols <- covering tests.
    let out = graph.traverse(
        &node(&s.b),
        Direction::Both,
        &[EdgeKind::Touches, EdgeKind::Defines, EdgeKind::Covers],
        WIDE,
    );
    assert!(!out.truncated);
    let test = NodeId::Test(key("core::tests::run"));
    let reached = out
        .reached
        .iter()
        .find(|r| r.node == test)
        .expect("test reached");
    assert_eq!(reached.depth, 3);
    assert_eq!(
        reached.via,
        Some(edge(
            test.clone(),
            EdgeKind::Covers,
            NodeId::Symbol(key("core::run"))
        ))
    );
    // Deterministic: the same query over an independently built graph is identical.
    let again = Graph::rebuild(shuffled(all(&s), 7)).traverse(
        &node(&s.b),
        Direction::Both,
        &[EdgeKind::Touches, EdgeKind::Defines, EdgeKind::Covers],
        WIDE,
    );
    assert_eq!(out, again);
}

#[test]
fn traversal_respects_limits() {
    let s = sample();
    let graph = Graph::rebuild(s.core.clone());
    let ancestry = [EdgeKind::DerivedFrom];
    let full = graph.traverse(&node(&s.c), Direction::Outgoing, &ancestry, WIDE);
    let nodes: Vec<_> = full.reached.iter().map(|r| r.node.clone()).collect();
    assert_eq!(nodes, vec![node(&s.c), node(&s.a)]);

    let shallow = TraversalLimits {
        max_depth: 0,
        max_nodes: 10,
    };
    let cut = graph.traverse(&node(&s.c), Direction::Outgoing, &ancestry, shallow);
    assert_eq!(cut.reached.len(), 1);
    assert!(cut.truncated);

    let tiny = TraversalLimits {
        max_depth: 16,
        max_nodes: 2,
    };
    let cut = graph.traverse(&node(&s.c), Direction::Outgoing, &[], tiny);
    assert_eq!(cut.reached.len(), 2);
    assert!(cut.truncated);

    let none = graph.traverse(
        &NodeId::Agent(key("agent:nobody")),
        Direction::Both,
        &[],
        WIDE,
    );
    assert_eq!(none, Traversal::default());
}

#[test]
fn retracting_any_fact_equals_rebuild_without_it() {
    let s = sample();
    let facts = all(&s);
    for (i, fact) in facts.iter().enumerate() {
        let mut graph = Graph::rebuild(facts.clone());
        assert!(graph.retract(&fact.key()));
        let rest = facts
            .iter()
            .enumerate()
            .filter(|(j, _)| *j != i)
            .map(|(_, f)| f.clone());
        assert_eq!(graph, Graph::rebuild(rest), "fact {i}");
    }
}

#[test]
fn withdrawal_points_at_the_recording_actor() {
    let s = sample();
    let graph = Graph::rebuild(s.core.clone());
    let withdrawn = edge(
        node(&s.c),
        EdgeKind::WithdrawnBy,
        NodeId::Agent(key("agent:reviewer")),
    );
    let origins = graph.origins(&withdrawn);
    assert_eq!(origins.len(), 1);
    assert!(matches!(origins[0].fact, FactKey::Supersession(_)));
    assert_eq!(origins[0].basis, Basis::Declared);
}

#[test]
fn a_new_revision_alone_replaces_an_observation() {
    let s = sample();
    let mut graph = Graph::rebuild(all(&s));
    let lib = file("src/lib.rs");
    let edges = vec![ObservedEdge {
        edge: edge(
            lib.clone(),
            EdgeKind::Defines,
            NodeId::Symbol(key("core::run")),
        ),
        basis: Basis::Inferred,
    }];
    let later = Observation::new(key("symbols"), lib.clone(), key(REPO), commit(0x33), edges)
        .expect("observation");
    assert_eq!(graph.apply(&Fact::Observation(later)), Applied::Replaced);
    let defines = edge(lib, EdgeKind::Defines, NodeId::Symbol(key("core::run")));
    let at = NodeId::Revision {
        repository: key(REPO),
        commit: commit(0x33),
    };
    assert_eq!(graph.origins(&defines)[0].at, Some(&at));
}

#[test]
fn observations_cannot_rewrite_identity_bound_relationships() {
    let s = sample();
    let forged = ObservedEdge {
        edge: edge(node(&s.a), EdgeKind::DerivedFrom, node(&s.c)),
        basis: Basis::Inferred,
    };
    assert_eq!(
        Observation::new(key("evil"), node(&s.a), key(REPO), commit(1), vec![forged]),
        Err(SchemaError::ReservedKind(EdgeKind::DerivedFrom))
    );
}

#[test]
fn repository_scoped_endpoints_must_agree() {
    let other = NodeId::File {
        repository: key("repo:other"),
        path: path("a"),
    };
    assert_eq!(
        Edge::new(component("core"), EdgeKind::Owns, other.clone()),
        Err(SchemaError::CrossRepository)
    );
    assert_eq!(
        Edge::new(
            other.clone(),
            EdgeKind::FileOf,
            NodeId::Repository(key(REPO))
        ),
        Err(SchemaError::CrossRepository)
    );
    let foreign = NodeId::Component {
        repository: key("repo:other"),
        name: key("x"),
    };
    assert!(Edge::new(component("cli"), EdgeKind::UsesComponent, foreign).is_ok());
    assert_eq!(
        Observation::new(key("cargo"), other, key(REPO), commit(1), vec![]),
        Err(SchemaError::CrossRepository)
    );
}

#[test]
fn keys_with_separators_print_distinctly() {
    let left = NodeId::Component {
        repository: key("a:b"),
        name: key("c"),
    };
    let right = NodeId::Component {
        repository: key("a"),
        name: key("b:c"),
    };
    assert_ne!(left.to_string(), right.to_string());
}

#[test]
fn zero_node_budget_reports_truncation() {
    let s = sample();
    let graph = Graph::rebuild(s.core.clone());
    let limits = TraversalLimits {
        max_depth: 4,
        max_nodes: 0,
    };
    let out = graph.traverse(&node(&s.a), Direction::Both, &[], limits);
    assert!(out.reached.is_empty());
    assert!(out.truncated);
}
