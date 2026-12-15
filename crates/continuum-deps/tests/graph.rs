//! Projection of dependency evidence into `continuum-graph` observations, over
//! real `cargo metadata` output for this repository at 66575ba.
use continuum_deps::{
    Analyzer, COMPONENT_SOURCE, Declared, DepKind, Metadata, OWNERSHIP_SOURCE, Package, Side,
    Snapshot, Source, Target, Workspace, attribute, component_observations, ownership_observations,
    parse_metadata,
};
use continuum_graph::{
    Applied, Basis, Direction, Edge, EdgeKind, Fact, FactKey, Graph, Key, NodeId, Observation,
    TraversalLimits,
};
use continuum_kernel::{FileMode, FileState, GitObjectId, GitPath, Modification};

const FIXTURE: &str = include_str!("fixtures/converge-continuum-66575ba.json");
const REPO: &str = "repo:converge-continuum";

fn repo() -> Key {
    Key::new(REPO).expect("repo key")
}

fn snapshot(byte: u8, workspace: Workspace) -> Snapshot {
    Snapshot {
        revision: GitObjectId::Sha1([byte; 20]),
        metadata: Metadata::Observed {
            analyzer: Analyzer {
                tool: "cargo".to_owned(),
                version: "cargo 1.99.1".to_owned(),
                args: vec!["metadata".to_owned()],
            },
            workspace,
        },
    }
}

fn this_repo() -> Workspace {
    parse_metadata(FIXTURE).expect("fixture parses")
}

fn component(name: &str) -> NodeId {
    NodeId::Component {
        repository: repo(),
        name: Key::new(name).expect("name"),
    }
}

fn file(path: &str) -> NodeId {
    NodeId::File {
        repository: repo(),
        path: GitPath::new(path.as_bytes().to_vec()).expect("path"),
    }
}

fn edge(from: NodeId, kind: EdgeKind, to: NodeId) -> Edge {
    Edge::new(from, kind, to).expect("edge")
}

fn graph_of(observations: &[Observation]) -> Graph {
    Graph::rebuild(observations.iter().cloned().map(Fact::Observation))
}

fn bases(graph: &Graph, edge: &Edge) -> Vec<Basis> {
    graph
        .origins(edge)
        .iter()
        .map(|origin| origin.basis)
        .collect()
}

fn edit(path: &str) -> Modification {
    let state = |byte| {
        Some(FileState {
            mode: FileMode::Regular,
            object: GitObjectId::Sha1([byte; 20]),
        })
    };
    Modification {
        path: GitPath::new(path.as_bytes().to_vec()).expect("path"),
        before: state(1),
        after: state(2),
    }
}

#[test]
fn every_member_becomes_one_component_observation() {
    let observations = component_observations(&repo(), &snapshot(0xbb, this_repo())).expect("ok");
    let subjects: Vec<&NodeId> = observations.iter().map(Observation::subject).collect();
    assert_eq!(subjects.len(), 6);
    assert!(
        observations
            .iter()
            .all(|o| o.source().as_str() == COMPONENT_SOURCE)
    );
    assert!(observations.iter().all(|o| *o.at()
        == NodeId::Revision {
            repository: repo(),
            commit: GitObjectId::Sha1([0xbb; 20]),
        }));

    let graph = graph_of(&observations);
    let api = component("continuum-api");
    let expected = [
        edge(
            api.clone(),
            EdgeKind::ComponentOf,
            NodeId::Repository(repo()),
        ),
        edge(
            api.clone(),
            EdgeKind::Owns,
            file("crates/continuum-api/Cargo.toml"),
        ),
        edge(
            api.clone(),
            EdgeKind::Owns,
            file("crates/continuum-api/src/lib.rs"),
        ),
        edge(
            api.clone(),
            EdgeKind::Owns,
            file("crates/continuum-api/tests/api.rs"),
        ),
        edge(
            api.clone(),
            EdgeKind::UsesComponent,
            component("continuum-kernel"),
        ),
        edge(
            api.clone(),
            EdgeKind::UsesComponent,
            component("continuum-store"),
        ),
    ];
    let outgoing: Vec<Edge> = graph
        .neighbors(&api, Direction::Outgoing)
        .into_iter()
        .cloned()
        .collect();
    assert_eq!(outgoing, expected);
    for edge in &expected {
        assert_eq!(bases(&graph, edge), [Basis::Observed]);
    }
    // conformance dev-depends on four members: still one edge each.
    let conformance = graph.neighbors(&component("continuum-conformance"), Direction::Outgoing);
    let uses = conformance
        .iter()
        .filter(|e| e.kind() == EdgeKind::UsesComponent)
        .count();
    assert_eq!(uses, 4);
}

#[test]
fn reverse_dependencies_are_a_graph_traversal() {
    let graph =
        graph_of(&component_observations(&repo(), &snapshot(0xbb, this_repo())).expect("ok"));
    let limits = TraversalLimits {
        max_depth: 8,
        max_nodes: 64,
    };
    let reached = graph.traverse(
        &component("continuum-kernel"),
        Direction::Incoming,
        &[EdgeKind::UsesComponent],
        limits,
    );
    let names: Vec<String> = reached
        .reached
        .iter()
        .filter_map(|r| match &r.node {
            NodeId::Component { name, .. } => Some(name.as_str().to_owned()),
            _ => None,
        })
        .collect();
    assert_eq!(
        names,
        [
            "continuum-kernel",
            "continuum-api",
            "continuum-conformance",
            "continuum-git",
            "continuum-store"
        ]
    );
    assert!(!reached.truncated);
}

#[test]
fn rebuild_is_order_independent_and_retraction_empties_the_graph() {
    let observations = component_observations(&repo(), &snapshot(0xbb, this_repo())).expect("ok");
    let forward = graph_of(&observations);
    let mut reversed = observations.clone();
    reversed.reverse();
    assert_eq!(graph_of(&reversed), forward);
    assert_eq!(graph_of(&reversed).to_string(), forward.to_string());

    let mut graph = forward;
    for observation in &observations {
        let key = FactKey::Observation {
            source: observation.source().clone(),
            subject: observation.subject().clone(),
        };
        assert!(graph.retract(&key));
    }
    assert_eq!(graph, Graph::new());
}

#[test]
fn re_observing_a_later_revision_replaces_the_statement() {
    let mut graph =
        graph_of(&component_observations(&repo(), &snapshot(0xaa, this_repo())).expect("ok"));
    let mut later = this_repo();
    let api = later
        .members
        .iter_mut()
        .find(|p| p.name == "continuum-api")
        .expect("api");
    api.dependencies.retain(|d| d.name != "continuum-store");
    let observations = component_observations(&repo(), &snapshot(0xbb, later)).expect("ok");
    let outcomes: Vec<Applied> = observations
        .iter()
        .map(|o| graph.apply(&Fact::Observation(o.clone())))
        .collect();
    // Every statement moved to a new revision, so every one is replaced.
    assert!(outcomes.iter().all(|o| *o == Applied::Replaced));
    let dropped = edge(
        component("continuum-api"),
        EdgeKind::UsesComponent,
        component("continuum-store"),
    );
    assert!(graph.edges().all(|e| *e != dropped));
    assert_eq!(graph, graph_of(&observations));
}

fn package(name: &str, dependencies: Vec<Declared>) -> Package {
    Package {
        name: name.to_owned(),
        version: "0.1.0".to_owned(),
        dir: name.to_owned(),
        targets: vec![
            Target {
                name: name.to_owned(),
                kinds: vec!["lib".to_owned()],
                src: format!("{name}/src/lib.rs"),
            },
            Target {
                name: "outside".to_owned(),
                kinds: vec!["bin".to_owned()],
                src: String::new(),
            },
        ],
        features: Default::default(),
        dependencies,
    }
}

fn on(name: &str, kind: DepKind, optional: bool, source: Source) -> Declared {
    Declared {
        name: name.to_owned(),
        req: "*".to_owned(),
        kind,
        optional,
        platform: None,
        features: Vec::new(),
        default_features: true,
        source,
    }
}

#[test]
fn gated_and_patched_edges_are_inferred_and_kinds_collapse() {
    let member = |n: &str| Source::Member(n.to_owned());
    let workspace = Workspace {
        members: vec![
            package(
                "a",
                vec![
                    on("b", DepKind::Normal, true, member("b")),
                    on("c", DepKind::Dev, false, member("c")),
                    on("c", DepKind::Build, true, member("c")),
                    on(
                        "d",
                        DepKind::Normal,
                        false,
                        Source::NamedLikeMember("d".to_owned()),
                    ),
                    on("serde", DepKind::Normal, false, Source::External),
                ],
            ),
            package("b", vec![]),
            package("c", vec![]),
            package("d", vec![]),
        ],
    };
    let graph = graph_of(&component_observations(&repo(), &snapshot(1, workspace)).expect("ok"));
    let uses = |to: &str| edge(component("a"), EdgeKind::UsesComponent, component(to));
    assert_eq!(bases(&graph, &uses("b")), [Basis::Inferred]);
    assert_eq!(bases(&graph, &uses("c")), [Basis::Observed]);
    assert_eq!(bases(&graph, &uses("d")), [Basis::Inferred]);
    // External declarations and targets outside the repository are not projected.
    assert_eq!(
        graph.neighbors(&component("a"), Direction::Outgoing).len(),
        6
    );
}

#[test]
fn absent_metadata_projects_no_components() {
    let absent = Snapshot {
        revision: GitObjectId::Sha1([1; 20]),
        metadata: Metadata::Absent {
            reason: "no Cargo.toml at the repository root".to_owned(),
            analyzer: None,
        },
    };
    assert!(
        component_observations(&repo(), &absent)
            .expect("ok")
            .is_empty()
    );
}

#[test]
fn changed_paths_state_their_owners_per_side() {
    let workspace = this_repo();
    let evidence = attribute(
        snapshot(0xaa, workspace.clone()),
        snapshot(0xbb, workspace),
        &[
            edit("crates/continuum-kernel/src/wire.rs"),
            edit("crates/continuum-git/src/lib.rs"),
            edit("docs/git-import-v1.md"),
            edit("Cargo.lock"),
        ],
    );
    let observations = ownership_observations(&repo(), &evidence, Side::Result).expect("ok");
    assert_eq!(observations.len(), 4);
    assert!(
        observations
            .iter()
            .all(|o| o.source().as_str() == OWNERSHIP_SOURCE)
    );
    assert!(observations.iter().all(|o| *o.at()
        == NodeId::Revision {
            repository: repo(),
            commit: GitObjectId::Sha1([0xbb; 20]),
        }));
    let by_subject = |path: &str| {
        observations
            .iter()
            .find(|o| *o.subject() == file(path))
            .expect("observation")
            .edges()
            .iter()
            .map(|e| (e.edge.clone(), e.basis))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        by_subject("crates/continuum-kernel/src/wire.rs"),
        [(
            edge(
                component("continuum-kernel"),
                EdgeKind::Owns,
                file("crates/continuum-kernel/src/wire.rs")
            ),
            Basis::Inferred
        )]
    );
    assert_eq!(
        by_subject("crates/continuum-git/src/lib.rs"),
        [(
            edge(
                component("continuum-git"),
                EdgeKind::Owns,
                file("crates/continuum-git/src/lib.rs")
            ),
            Basis::Observed
        )]
    );
    // No owner is a statement too: it replaces any earlier owner.
    assert!(by_subject("docs/git-import-v1.md").is_empty());
    assert!(by_subject("Cargo.lock").is_empty());

    // Ownership and component statements agree on a target source.
    let mut facts: Vec<Fact> = observations.into_iter().map(Fact::Observation).collect();
    let components = component_observations(&repo(), &evidence.result).expect("ok");
    facts.extend(components.into_iter().map(Fact::Observation));
    let graph = Graph::rebuild(facts);
    let owns = edge(
        component("continuum-git"),
        EdgeKind::Owns,
        file("crates/continuum-git/src/lib.rs"),
    );
    assert_eq!(bases(&graph, &owns), [Basis::Observed, Basis::Observed]);
}

#[test]
fn deleted_paths_are_stated_at_the_base_revision() {
    let workspace = this_repo();
    let deleted = Modification {
        after: None,
        ..edit("crates/continuum-store/src/local.rs")
    };
    let evidence = attribute(
        snapshot(0xaa, workspace.clone()),
        snapshot(0xbb, workspace),
        &[deleted],
    );
    assert!(
        ownership_observations(&repo(), &evidence, Side::Result)
            .expect("ok")
            .is_empty()
    );
    let base = ownership_observations(&repo(), &evidence, Side::Base).expect("ok");
    assert_eq!(base.len(), 1);
    assert_eq!(
        *base[0].at(),
        NodeId::Revision {
            repository: repo(),
            commit: GitObjectId::Sha1([0xaa; 20]),
        }
    );
}
