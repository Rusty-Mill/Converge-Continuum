//! Impact and relatedness queries over the synthetic #905 workload: answers
//! do not depend on how the graph was built, freshness follows re-observation,
//! cycles terminate and limits are reported.
#[path = "../../continuum-graph/tests/support/workload.rs"]
mod workload;

use continuum_closure::Target;
use continuum_graph::{EdgeKind, Fact, Graph, NodeId, TraversalLimits};
use continuum_impact::{Freshness, Impact, Relatedness, impact, related};
use continuum_kernel::ChangeId;
use workload::{REPO, Shape, component, component_observations, revision, shuffled};

const SEED: u64 = 905;
const SHAPE: Shape = Shape::SMALL;
const WIDE: TraversalLimits = TraversalLimits {
    max_depth: 8,
    max_nodes: 4_096,
};

fn target(at: u32) -> Target {
    Target {
        repository: REPO.into(),
        revision: revision(at),
    }
}

fn change_ids(facts: &[Fact]) -> Vec<ChangeId> {
    facts
        .iter()
        .filter_map(|fact| match fact {
            Fact::Change(change) => Some(change.id().clone()),
            _ => None,
        })
        .collect()
}

/// Every tenth change: chain roots, chain members and dependency targets.
fn sample(ids: &[ChangeId]) -> Vec<ChangeId> {
    ids.iter().step_by(10).cloned().collect()
}

fn answers(graph: &Graph, ids: &[ChangeId], at: u32) -> Vec<(Impact, Relatedness)> {
    ids.iter()
        .map(|id| {
            (
                impact(graph, &target(at), id, WIDE).expect("impact"),
                related(graph, &target(at), id, WIDE).expect("related"),
            )
        })
        .collect()
}

#[test]
fn answers_do_not_depend_on_apply_order() {
    let facts = workload::all(SHAPE, 1, SEED);
    let ids = sample(&change_ids(&facts));
    let cold = Graph::rebuild(facts.clone());
    let mut incremental = Graph::new();
    for fact in shuffled(facts, SEED) {
        incremental.apply(&fact);
    }
    assert_eq!(answers(&cold, &ids, 1), answers(&incremental, &ids, 1));
}

#[test]
fn re_observation_moves_observed_steps_from_current_to_stale() {
    let facts = workload::all(SHAPE, 1, SEED);
    let ids = sample(&change_ids(&facts));
    let mut graph = Graph::rebuild(facts);
    // Observed steps by whether a test observation (`Covers`) asserts them.
    let observed = |graph: &Graph, at: u32| -> Vec<(bool, Freshness)> {
        answers(graph, &ids, at)
            .into_iter()
            .flat_map(|(found, _)| found.interfaces)
            .flat_map(|finding| finding.path)
            .filter(|step| step.freshness != Freshness::Declared)
            .map(|step| (step.edge.kind() == EdgeKind::Covers, step.freshness))
            .collect()
    };
    let current = observed(&graph, 1);
    assert!(current.iter().any(|(covers, _)| *covers));
    assert!(current.iter().any(|(covers, _)| !covers));
    assert!(current.iter().all(|(_, f)| *f == Freshness::Current));

    // Components are re-observed at revision 2; tests still stand at revision 1.
    for fact in component_observations(SHAPE, 2, SEED) {
        graph.apply(&fact);
    }
    let at_two = observed(&graph, 2);
    let stale = NodeId::Revision {
        repository: continuum_graph::Key::new(REPO).expect("key"),
        commit: revision(1),
    };
    for (covers, freshness) in at_two {
        let expected = match covers {
            true => Freshness::Stale(stale.clone()),
            false => Freshness::Current,
        };
        assert_eq!(freshness, expected);
    }
}

#[test]
fn cyclic_component_uses_terminate_without_repeats() {
    let graph = Graph::rebuild(workload::all(SHAPE, 1, SEED));
    let ids = change_ids(&workload::changes(SHAPE, SEED));
    let found = impact(&graph, &target(1), &ids[0], WIDE).expect("impact");
    assert!(!found.truncated);
    let mut nodes: Vec<&NodeId> = found.interfaces.iter().map(|f| &f.node).collect();
    let reached = nodes.len();
    nodes.sort();
    nodes.dedup();
    assert_eq!(nodes.len(), reached, "a node was reported twice");
    // The ring makes every component a transitive user of every other.
    let components = (0..SHAPE.components)
        .filter(|i| nodes.contains(&&component(*i)))
        .count();
    assert_eq!(components, SHAPE.components);
}

#[test]
fn tight_limits_are_reported_as_truncation() {
    let graph = Graph::rebuild(workload::all(SHAPE, 1, SEED));
    let ids = change_ids(&workload::changes(SHAPE, SEED));
    let tight = TraversalLimits {
        max_depth: 8,
        max_nodes: 4,
    };
    let found = impact(&graph, &target(1), &ids[0], tight).expect("impact");
    assert!(found.truncated);
    // The limit binds exactly: `max_nodes` interfaces, then truncation.
    assert_eq!(found.interfaces.len(), tight.max_nodes);
    // A long ancestry chain gives the chain root more related changes than allowed.
    let near = related(&graph, &target(1), &ids[0], tight).expect("related");
    assert!(near.truncated);
    assert_eq!(near.related.len(), tight.max_nodes);
}
