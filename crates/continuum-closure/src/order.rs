//! Deterministic dependency ordering. Pure: no I/O and no cycle resolution.

use continuum_kernel::ChangeId;
use std::collections::{BTreeMap, BTreeSet};

/// Order `graph` (member -> its dependencies) so dependencies come first, ties by ID.
/// Dependencies that are not members are ignored. A cycle is reported, never broken:
/// the error lists, sorted, every member that cannot be ordered.
pub(crate) fn order(
    graph: &BTreeMap<ChangeId, BTreeSet<ChangeId>>,
) -> Result<Vec<ChangeId>, Vec<ChangeId>> {
    let mut waiting: BTreeMap<&ChangeId, usize> = BTreeMap::new();
    let mut dependents: BTreeMap<&ChangeId, Vec<&ChangeId>> = BTreeMap::new();
    for (id, dependencies) in graph {
        let inside: Vec<&ChangeId> = dependencies
            .iter()
            .filter(|d| graph.contains_key(*d))
            .collect();
        waiting.insert(id, inside.len());
        for dependency in inside {
            dependents.entry(dependency).or_default().push(id);
        }
    }
    let mut ready: BTreeSet<&ChangeId> = waiting
        .iter()
        .filter(|(_, count)| **count == 0)
        .map(|(id, _)| *id)
        .collect();
    let mut ordered = Vec::with_capacity(graph.len());
    while let Some(id) = ready.pop_first() {
        ordered.push(id.clone());
        waiting.remove(id);
        for dependent in dependents.get(id).into_iter().flatten() {
            if let Some(count) = waiting.get_mut(dependent) {
                *count -= 1;
                if *count == 0 {
                    ready.insert(dependent);
                }
            }
        }
    }
    if waiting.is_empty() {
        Ok(ordered)
    } else {
        Err(waiting.into_keys().cloned().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u8) -> ChangeId {
        ChangeId::from_parts(1, 1, [n; 32]).expect("schema-1 id")
    }

    fn graph(edges: &[(u8, &[u8])]) -> BTreeMap<ChangeId, BTreeSet<ChangeId>> {
        edges
            .iter()
            .map(|(node, deps)| (id(*node), deps.iter().map(|d| id(*d)).collect()))
            .collect()
    }

    #[test]
    fn dependencies_first_ties_by_id() {
        // 9 -> {5, 3}, 5 -> 1, 3 -> 1, 2 independent.
        let g = graph(&[(9, &[5, 3]), (5, &[1]), (3, &[1]), (1, &[]), (2, &[])]);
        assert_eq!(order(&g), Ok(vec![id(1), id(2), id(3), id(5), id(9)]));
    }

    #[test]
    fn dependency_order_overrides_id_order() {
        let g = graph(&[(1, &[9]), (9, &[])]);
        assert_eq!(order(&g), Ok(vec![id(9), id(1)]));
    }

    #[test]
    fn non_members_are_ignored() {
        let g = graph(&[(1, &[7])]);
        assert_eq!(order(&g), Ok(vec![id(1)]));
    }

    #[test]
    fn two_cycle_is_reported_not_broken() {
        let g = graph(&[(1, &[2]), (2, &[1]), (3, &[])]);
        assert_eq!(order(&g), Err(vec![id(1), id(2)]));
    }

    #[test]
    fn self_cycle_is_reported() {
        let g = graph(&[(4, &[4])]);
        assert_eq!(order(&g), Err(vec![id(4)]));
    }

    #[test]
    fn dependents_of_a_cycle_are_reported_too() {
        // 1 <-> 2 cycle; 5 depends on 2; 3 is independent and still orderable.
        let g = graph(&[(1, &[2]), (2, &[1]), (5, &[2]), (3, &[])]);
        assert_eq!(order(&g), Err(vec![id(1), id(2), id(5)]));
    }

    #[test]
    fn empty_graph_orders_nothing() {
        assert_eq!(order(&BTreeMap::new()), Ok(vec![]));
    }
}
