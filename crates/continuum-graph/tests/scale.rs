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
    let first = component_observations(shape, 1, SEED);
    let mut current = Vec::new();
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
    // The churn changed edges: some first-round dependency is gone.
    let dropped = first
        .iter()
        .flat_map(|fact| match fact {
            Fact::Observation(observation) => observation.edges().to_vec(),
            _ => Vec::new(),
        })
        .filter(|observed| observed.edge.kind() == EdgeKind::UsesComponent)
        .any(|observed| graph.origins(&observed.edge).is_empty());
    assert!(dropped, "re-observation never removed an edge");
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
        // Each edge joins its node to one reached a level earlier.
        for reached in &traversal.reached[1..] {
            let via = reached.via.as_ref().expect("explained");
            let other = if *via.to() == reached.node {
                via.from()
            } else {
                assert_eq!(*via.from(), reached.node);
                via.to()
            };
            assert!(
                traversal
                    .reached
                    .iter()
                    .any(|r| r.node == *other && r.depth + 1 == reached.depth)
            );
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
    // Pinned answers for seed 905, so a platform or toolchain that orders
    // differently fails here rather than agreeing with itself.
    assert_eq!(expected.reached.len(), GOLDEN_REACHED);
    assert_eq!(fnv1a(&format!("{:?}", expected.reached)), GOLDEN_TRAVERSAL);
    assert_eq!(fnv1a(&baseline.to_string()), GOLDEN_DUMP);
}

const GOLDEN_REACHED: usize = 150;
const GOLDEN_TRAVERSAL: u64 = 0x7012_6f2d_df90_a042;
const GOLDEN_DUMP: u64 = 0x9aba_6517_af98_9fa2;

/// 64-bit FNV-1a: a stable digest with no dependency.
fn fnv1a(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

#[test]
fn a_large_batch_applies_and_rebuilds_identically() {
    let shape = Shape {
        components: 100,
        files_per_component: 40,
        changes: 1_000,
    };
    let facts = all(shape, 1, SEED);
    let mut graph = Graph::new();
    for fact in &facts {
        assert_eq!(graph.apply(fact), Applied::Added);
    }
    assert!(facts.iter().all(|fact| graph.contains_fact(&fact.key())));
    let count = |kind: fn(&NodeId) -> bool| graph.nodes().filter(|n| kind(n)).count();
    assert_eq!(count(|n| matches!(n, NodeId::Change(_))), shape.changes);
    assert_eq!(
        count(|n| matches!(n, NodeId::Component { .. })),
        shape.components
    );
    assert_eq!(count(|n| matches!(n, NodeId::Test(_))), shape.components);
    assert_eq!(
        count(|n| matches!(n, NodeId::File { .. })),
        shape.components * shape.files_per_component
    );
    let mut reversed = facts;
    reversed.reverse();
    assert_eq!(Graph::rebuild(reversed), graph);
}
