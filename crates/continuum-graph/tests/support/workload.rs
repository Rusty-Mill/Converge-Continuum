//! Deterministic synthetic workloads for the graph acceptance suite and the
//! `bench` example. A fixed LCG drives every choice, so a (shape, seed) pair
//! always yields the same facts; no RNG dependency. The generators panic on
//! invalid identities on purpose: their inputs are fixed and valid, and this
//! file is compiled only into tests and benchmark examples.
#![allow(dead_code)]

use continuum_graph::{Basis, Edge, EdgeKind, Fact, Key, NodeId, Observation, ObservedEdge};
use continuum_kernel::{
    Annotations, ChangeId, Dependency, DependencyKind, FileMode, FileState, GitBase, GitObjectId,
    GitPath, Modification, Provenance, WorkingChange,
};

pub const REPO: &str = "repo:bench";
pub const COMPONENTS: &str = "bench/components";
pub const TESTS: &str = "bench/tests";

/// How large a workload is.
#[derive(Clone, Copy, Debug)]
pub struct Shape {
    pub components: usize,
    pub files_per_component: usize,
    pub changes: usize,
}

impl Shape {
    pub const SMALL: Self = Self {
        components: 20,
        files_per_component: 10,
        changes: 200,
    };
    pub const MEDIUM: Self = Self {
        components: 100,
        files_per_component: 40,
        changes: 2_000,
    };
    pub const LARGE: Self = Self {
        components: 200,
        files_per_component: 100,
        changes: 10_000,
    };
}

/// Linear congruential generator (Knuth's MMIX constants).
pub struct Lcg(u64);

impl Lcg {
    pub fn new(seed: u64) -> Self {
        Self(seed ^ 0x9e37_79b9_7f4a_7c15)
    }
    pub fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }
    pub fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound.max(1) as u64) as usize
    }
}

/// Deterministic Fisher-Yates permutation.
pub fn shuffled<T>(mut items: Vec<T>, seed: u64) -> Vec<T> {
    let mut lcg = Lcg::new(seed);
    for i in (1..items.len()).rev() {
        let j = lcg.below(i + 1);
        items.swap(i, j);
    }
    items
}

fn key(text: &str) -> Key {
    Key::new(text).expect("workload key")
}

pub fn revision(n: u32) -> GitObjectId {
    let mut bytes = [0u8; 20];
    bytes[..4].copy_from_slice(&n.to_be_bytes());
    GitObjectId::Sha1(bytes)
}

pub fn component(i: usize) -> NodeId {
    NodeId::Component {
        repository: key(REPO),
        name: key(&format!("crate-{i:04}")),
    }
}

pub fn path(component: usize, file: usize) -> String {
    format!("crates/crate-{component:04}/src/m{file:03}.rs")
}

pub fn file(component: usize, file: usize) -> NodeId {
    NodeId::File {
        repository: key(REPO),
        path: GitPath::new(path(component, file).into_bytes()).expect("workload path"),
    }
}

fn edge(from: NodeId, kind: EdgeKind, to: NodeId) -> Edge {
    Edge::new(from, kind, to).expect("workload edge")
}

/// Published changes. Most extend the previous change (long ancestry chains);
/// a third depend on a random earlier change. Each touches three files.
pub fn changes(shape: Shape, seed: u64) -> Vec<Fact> {
    let mut lcg = Lcg::new(seed);
    let mut ids: Vec<ChangeId> = Vec::with_capacity(shape.changes);
    let mut facts = Vec::with_capacity(shape.changes);
    for n in 0..shape.changes {
        let mut paths: Vec<String> = (0..3)
            .map(|_| {
                path(
                    lcg.below(shape.components),
                    lcg.below(shape.files_per_component),
                )
            })
            .collect();
        paths.sort();
        paths.dedup();
        let parents = match ids.last() {
            Some(last) if n % 10 != 0 => vec![last.clone()],
            _ => Vec::new(),
        };
        let dependencies = match lcg.below(3) {
            0 if !ids.is_empty() => vec![Dependency {
                change: ids[lcg.below(ids.len())].clone(),
                kind: DependencyKind::Required,
            }],
            _ => Vec::new(),
        };
        let published = WorkingChange {
            base: GitBase {
                repository: REPO.into(),
                revision: revision(n as u32),
                tree: revision(u32::MAX - n as u32),
            },
            modifications: paths
                .into_iter()
                .map(|p| Modification {
                    path: GitPath::new(p.into_bytes()).expect("workload path"),
                    before: None,
                    after: Some(FileState {
                        mode: FileMode::Regular,
                        object: revision(n as u32),
                    }),
                })
                .collect(),
            parents,
            dependencies,
            provenance: Provenance {
                actor: format!("agent:bench-{}", n % 7),
                work_items: vec![format!("mill:{}", n % 50)],
            },
            annotations: Annotations::default(),
        }
        .publish()
        .expect("workload publish");
        ids.push(published.id().clone());
        facts.push(Fact::Change(published));
    }
    facts
}

/// One component observation per component at `at`: `ComponentOf`, `Owns` of
/// every file, and `UsesComponent` to the next component (a ring, so the
/// dependency graph is cyclic) plus one seed-chosen component, inferred.
pub fn component_observations(shape: Shape, at: u32, seed: u64) -> Vec<Fact> {
    let mut lcg = Lcg::new(seed);
    (0..shape.components)
        .map(|i| {
            let subject = component(i);
            let mut edges = vec![ObservedEdge {
                edge: edge(
                    subject.clone(),
                    EdgeKind::ComponentOf,
                    NodeId::Repository(key(REPO)),
                ),
                basis: Basis::Observed,
            }];
            for f in 0..shape.files_per_component {
                edges.push(ObservedEdge {
                    edge: edge(subject.clone(), EdgeKind::Owns, file(i, f)),
                    basis: Basis::Observed,
                });
            }
            let ring = (i + 1) % shape.components;
            let extra = lcg.below(shape.components);
            for (to, basis) in [(ring, Basis::Observed), (extra, Basis::Inferred)] {
                let duplicate = edges.iter().any(|e| *e.edge.to() == component(to));
                if to == i || duplicate {
                    continue;
                }
                edges.push(ObservedEdge {
                    edge: edge(subject.clone(), EdgeKind::UsesComponent, component(to)),
                    basis,
                });
            }
            Fact::Observation(
                Observation::new(key(COMPONENTS), subject, key(REPO), revision(at), edges)
                    .expect("workload observation"),
            )
        })
        .collect()
}

/// One test observation per component: a test covering the component and its
/// first file.
pub fn test_observations(shape: Shape, at: u32) -> Vec<Fact> {
    (0..shape.components)
        .map(|i| {
            let test = NodeId::Test(key(&format!("test-{i:04}")));
            let edges = vec![
                ObservedEdge {
                    edge: edge(test.clone(), EdgeKind::Covers, component(i)),
                    basis: Basis::Observed,
                },
                ObservedEdge {
                    edge: edge(test.clone(), EdgeKind::Covers, file(i, 0)),
                    basis: Basis::Inferred,
                },
            ];
            Fact::Observation(
                Observation::new(key(TESTS), test, key(REPO), revision(at), edges)
                    .expect("workload observation"),
            )
        })
        .collect()
}

/// Every fact of a workload at observation revision `at`.
pub fn all(shape: Shape, at: u32, seed: u64) -> Vec<Fact> {
    let mut facts = changes(shape, seed);
    facts.extend(component_observations(shape, at, seed));
    facts.extend(test_observations(shape, at));
    facts
}
