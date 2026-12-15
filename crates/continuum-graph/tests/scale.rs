//! Acceptance suite at scale (Mill Board #905): cold rebuild versus incremental
//! updates, stale edges under re-observation churn, cycles, large batches and
//! deterministic ordering, over generated workloads. Timings live in the
//! `bench` example; these tests check correctness only.
#[path = "support/workload.rs"]
mod workload;

use continuum_graph::{
    Applied, Direction, EdgeKind, Fact, FactKey, Graph, NodeId, Reached, TraversalLimits,
};
use workload::{Shape, all, component, component_observations, shuffled, test_observations};

const SEED: u64 = 905;
const UNBOUNDED: TraversalLimits = TraversalLimits {
    max_depth: usize::MAX,
    max_nodes: usize::MAX,
};

fn key_of(fact: &Fact) -> FactKey {
    fact.key()
}

#[test]
fn incremental_apply_in_any_order_equals_cold_rebuild() {
    let facts = all(Shape::SMALL, 1, SEED);
    let cold = Graph::rebuild(facts.clone());
    let dump = cold.to_string();
    for seed in 0..4 {
        let mut graph = Graph::new();
        for fact in shuffled(facts.clone(), seed) {
            assert_eq!(graph.apply(&fact), Applied::Added);
        }
        assert_eq!(graph, cold, "seed {seed}");
        assert_eq!(graph.to_string(), dump, "seed {seed}");
    }
}

#[test]
fn interleaved_retract_and_reapply_converges_to_the_same_graph() {
    let facts = all(Shape::SMALL, 1, SEED);
    let cold = Graph::rebuild(facts.clone());
    let mut graph = cold.clone();
    // Retract every other fact, check against a rebuild of the rest, reapply.
    let (gone, kept): (Vec<_>, Vec<_>) = facts
        .iter()
        .cloned()
        .enumerate()
        .partition(|(i, _)| i % 2 == 0);
    for (_, fact) in &gone {
        assert!(graph.retract(&key_of(fact)));
    }
    let rest = Graph::rebuild(kept.into_iter().map(|(_, f)| f));
    assert_eq!(graph, rest);
    for (_, fact) in shuffled(gone, SEED) {
        assert_eq!(graph.apply(&fact), Applied::Added);
    }
    assert_eq!(graph, cold);
}

#[test]
fn re_observation_churn_leaves_no_stale_edges() {
    let shape = Shape::SMALL;
    let mut graph = Graph::rebuild(all(shape, 1, SEED));
    let mut current = component_observations(shape, 1, SEED);
    // Ten rounds of re-observation at new revisions with new dependency choices.
    for round in 2..12u32 {
        current = component_observations(shape, round, SEED + u64::from(round));
        for fact in &current {
            assert_eq!(graph.apply(fact), Applied::Replaced);
        }
    }
    let mut expected = workload::changes(shape, SEED);
    expected.extend(current);
    expected.extend(test_observations(shape, 1));
    let expected = Graph::rebuild(expected);
    assert_eq!(graph, expected);
    // No edge survives without an origin, and no origin is stale.
    for edge in graph.edges() {
        let origins = graph.origins(edge);
        assert!(!origins.is_empty());
        for origin in origins {
            assert!(graph.contains_fact(origin.fact));
        }
    }
}

#[test]
fn retracting_all_observations_leaves_exactly_the_core() {
    let shape = Shape::SMALL;
    let mut graph = Graph::rebuild(all(shape, 1, SEED));
    let observations: Vec<Fact> = component_observations(shape, 1, SEED)
        .into_iter()
        .chain(test_observations(shape, 1))
        .collect();
    for fact in &observations {
        assert!(graph.retract(&key_of(fact)));
    }
    assert_eq!(graph, Graph::rebuild(workload::changes(shape, SEED)));
}

fn names(reached: &[Reached]) -> Vec<NodeId> {
    reached.iter().map(|r| r.node.clone()).collect()
}

#[test]
fn cyclic_dependencies_terminate_and_reach_each_node_once() {
    let shape = Shape::SMALL;
    let graph = Graph::rebuild(component_observations(shape, 1, SEED));
    for direction in [Direction::Outgoing, Direction::Incoming, Direction::Both] {
        let traversal = graph.traverse(
            &component(0),
            direction,
            &[EdgeKind::UsesComponent],
            UNBOUNDED,
        );
        // The ring makes every component reachable in every direction.
        assert_eq!(traversal.reached.len(), shape.components, "{direction:?}");
        let mut unique = names(&traversal.reached);
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), shape.components);
        assert!(!traversal.truncated);
        // Breadth-first: depth never decreases, and each edge explains its node.
        assert!(
            traversal
                .reached
                .windows(2)
                .all(|w| w[0].depth <= w[1].depth)
        );
        for reached in &traversal.reached[1..] {
            let via = reached.via.as_ref().expect("explained");
            assert!(*via.from() == reached.node || *via.to() == reached.node);
        }
    }
}

#[test]
fn traversal_order_is_independent_of_apply_order() {
    let facts = all(Shape::SMALL, 1, SEED);
    let baseline = Graph::rebuild(facts.clone());
    let limits = TraversalLimits {
        max_depth: 3,
        max_nodes: 150,
    };
    let start = component(3);
    let expected = baseline.traverse(&start, Direction::Both, &[], limits);
    assert!(expected.truncated, "the limit should bind on this workload");
    for seed in 0..4 {
        let graph = Graph::rebuild(shuffled(facts.clone(), seed));
        assert_eq!(
            graph.traverse(&start, Direction::Both, &[], limits),
            expected
        );
    }
}

#[test]
fn a_large_batch_applies_and_rebuilds_identically() {
    let shape = Shape {
        components: 100,
        files_per_component: 40,
        changes: 1_000,
    };
    let facts = all(shape, 1, SEED);
    let graph = Graph::rebuild(facts.clone());
    // 1 repository, components, their files, tests and the changes' own nodes.
    assert!(graph.node_count() > shape.components * shape.files_per_component);
    assert!(graph.edge_count() > shape.components * (shape.files_per_component + 1));
    let mut reversed = facts;
    reversed.reverse();
    assert_eq!(Graph::rebuild(reversed), graph);
}
