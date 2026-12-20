//! Matched synthetic workloads drawn from the frozen baseline. Pure.
//!
//! One seed yields two workloads that differ only in path overlap: every
//! change has the same arrival time, footprint size and merge-gate cost in
//! both. In the **disjoint** workload no two changes share a path. In the
//! **overlapping** workload each change's first `min(shared_paths, size)`
//! paths are the same hot paths, so every pair of non-empty changes overlaps.
//!
//! Sizes, gate costs and inter-arrival gaps are resampled (with replacement)
//! from observed values of the baseline, not modeled:
//!
//! - footprint: paths of each single replayed change (Git diff, base to head);
//! - gate cost: first-attempt `ci_execution` of `merge_group` runs (an upper
//!   bound, see `docs/history-ingest-v1.md`);
//! - arrival gap: seconds between consecutive PR creations in the cohort.

use crate::compare::Pin;
use crate::frozen::Frozen;
use crate::rng::SplitMix64;
use continuum_history::dataset::sha256;
use continuum_history::metrics::{self, Measure, Metric};
use continuum_history::model::Trigger;
use continuum_replay::plan::Case;
use serde_json::json;
use std::collections::BTreeSet;
use std::fmt;
use std::num::NonZeroU32;

/// Version of the generator's draws and output layout. Any change to either
/// changes this string, so a pinned workload never silently shifts.
pub const GENERATOR: &str = "continuum-bench/workload/v1";

/// Why a workload cannot be generated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// An empirical distribution has no values to resample.
    Empty(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Empty(what) => write!(f, "no observed {what} to resample"),
        }
    }
}

impl std::error::Error for Error {}

/// Observed values to resample, with the source they came from. Each list is
/// non-empty by construction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Empirical {
    source: String,
    footprints: Vec<u64>,
    gate_costs: Vec<i64>,
    arrival_gaps: Vec<i64>,
}

impl Empirical {
    pub fn new(
        source: String,
        footprints: Vec<u64>,
        gate_costs: Vec<i64>,
        arrival_gaps: Vec<i64>,
    ) -> Result<Self, Error> {
        if footprints.is_empty() {
            return Err(Error::Empty("footprints"));
        }
        if gate_costs.is_empty() {
            return Err(Error::Empty("gate costs"));
        }
        if arrival_gaps.is_empty() {
            return Err(Error::Empty("arrival gaps"));
        }
        Ok(Empirical {
            source,
            footprints,
            gate_costs,
            arrival_gaps,
        })
    }

    /// The baseline's observed distributions, in record order.
    pub fn from_frozen(frozen: &Frozen) -> Result<Self, Error> {
        let footprints = frozen
            .replay
            .changes
            .iter()
            .filter(|c| c.variant == Case::Single.name())
            .map(|c| c.paths)
            .collect();
        let gate_costs = frozen
            .history
            .runs
            .iter()
            .filter(|r| r.trigger == Trigger::MergeGroup)
            .flat_map(metrics::run)
            .filter_map(|(m, v)| match (m, v) {
                (Metric::CiExecution, Measure::Value(s)) => Some(s),
                _ => None,
            })
            .collect();
        let mut created: Vec<i64> = frozen
            .history
            .prs
            .iter()
            .filter_map(|p| p.created_at)
            .collect();
        created.sort_unstable();
        let arrival_gaps = created.windows(2).map(|w| w[1] - w[0]).collect();
        let pin = frozen.cohort();
        Empirical::new(pin.to_string(), footprints, gate_costs, arrival_gaps)
    }
}

/// What to generate. Every field is pinned in the output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spec {
    pub seed: u64,
    pub changes: NonZeroU32,
    /// Size of the hot path set the overlapping workload shares.
    pub shared_paths: NonZeroU32,
}

/// Which of the matched pair a workload is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    Disjoint,
    Overlapping,
}

impl Shape {
    pub fn name(self) -> &'static str {
        match self {
            Shape::Disjoint => "disjoint",
            Shape::Overlapping => "overlapping",
        }
    }
}

/// One synthetic change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub index: u32,
    /// Seconds after the first arrival.
    pub arrival_s: i64,
    pub paths: Vec<String>,
    /// Merge-gate validation cost, seconds.
    pub gate_cost_s: i64,
}

/// One workload of the matched pair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workload {
    pub shape: Shape,
    pub changes: Vec<Change>,
}

impl Workload {
    /// Pairs of changes that share at least one path.
    pub fn overlapping_pairs(&self) -> usize {
        let sets: Vec<BTreeSet<&String>> = self
            .changes
            .iter()
            .map(|c| c.paths.iter().collect())
            .collect();
        let mut n = 0;
        for (i, a) in sets.iter().enumerate() {
            n += sets[i + 1..].iter().filter(|b| !a.is_disjoint(b)).count();
        }
        n
    }
}

/// The matched pair, with its spec and source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Matched {
    pub spec: Spec,
    pub source: String,
    pub disjoint: Workload,
    pub overlapping: Workload,
}

struct Draw {
    arrival_s: i64,
    size: u64,
    gate_cost_s: i64,
}

fn pick<T: Copy>(rng: &mut SplitMix64, values: &[T]) -> Option<T> {
    rng.below(values.len()).and_then(|i| values.get(i).copied())
}

/// Generates the matched pair. Deterministic in `spec` and `empirical`.
pub fn generate(spec: &Spec, empirical: &Empirical) -> Matched {
    let mut rng = SplitMix64::new(spec.seed);
    let mut clock = 0i64;
    let mut draws = Vec::new();
    for i in 0..spec.changes.get() {
        if i > 0 {
            clock = clock.saturating_add(pick(&mut rng, &empirical.arrival_gaps).unwrap_or(0));
        }
        draws.push(Draw {
            arrival_s: clock,
            size: pick(&mut rng, &empirical.footprints).unwrap_or(0),
            gate_cost_s: pick(&mut rng, &empirical.gate_costs).unwrap_or(0),
        });
    }
    let build = |shape: Shape| Workload {
        shape,
        changes: draws
            .iter()
            .zip(0..)
            .map(|(d, index)| Change {
                index,
                arrival_s: d.arrival_s,
                paths: paths(shape, index, d.size, spec.shared_paths.get()),
                gate_cost_s: d.gate_cost_s,
            })
            .collect(),
    };
    Matched {
        spec: *spec,
        source: empirical.source.clone(),
        disjoint: build(Shape::Disjoint),
        overlapping: build(Shape::Overlapping),
    }
}

fn paths(shape: Shape, index: u32, size: u64, shared: u32) -> Vec<String> {
    let hot = match shape {
        Shape::Disjoint => 0,
        Shape::Overlapping => size.min(u64::from(shared)),
    };
    (0..size)
        .map(|j| {
            if j < hot {
                format!("shared/f{j}")
            } else {
                format!("c{index}/f{j}")
            }
        })
        .collect()
}

impl Matched {
    /// JSON lines: a header pinning generator, spec and source, then one line
    /// per change of the disjoint workload, then of the overlapping one.
    pub fn to_jsonl(&self) -> String {
        let mut out = format!(
            "{}\n",
            json!({
                "generator": GENERATOR,
                "seed": self.spec.seed,
                "changes": self.spec.changes.get(),
                "shared_paths": self.spec.shared_paths.get(),
                "source": self.source,
                "overlapping_pairs": {
                    "disjoint": self.disjoint.overlapping_pairs(),
                    "overlapping": self.overlapping.overlapping_pairs(),
                },
            })
        );
        for w in [&self.disjoint, &self.overlapping] {
            for c in &w.changes {
                let line = json!({
                    "shape": w.shape.name(),
                    "index": c.index,
                    "arrival_s": c.arrival_s,
                    "gate_cost_s": c.gate_cost_s,
                    "paths": c.paths,
                });
                out.push_str(&format!("{line}\n"));
            }
        }
        out
    }

    /// SHA-256 of [`Matched::to_jsonl`]: the workload pin trials record.
    pub fn digest(&self) -> String {
        sha256(self.to_jsonl().as_bytes())
    }

    /// One workload of the pair, by shape.
    pub fn get(&self, shape: Shape) -> &Workload {
        match shape {
            Shape::Disjoint => &self.disjoint,
            Shape::Overlapping => &self.overlapping,
        }
    }

    /// The pin of a trial that ran `shape`: the pair's digest, with the spec
    /// and shape in the id, so the two shapes never compare with each other.
    pub fn pin(&self, shape: Shape) -> Pin {
        Pin {
            id: format!(
                "workload:{}-{}-{}/{}",
                self.spec.seed,
                self.spec.changes,
                self.spec.shared_paths,
                shape.name()
            ),
            sha256: self.digest(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empirical() -> Empirical {
        Empirical::new(
            "test".into(),
            vec![0, 1, 3, 5],
            vec![60, 600],
            vec![10, 100],
        )
        .unwrap()
    }

    fn spec(seed: u64) -> Spec {
        Spec {
            seed,
            changes: NonZeroU32::new(12).unwrap(),
            shared_paths: NonZeroU32::new(2).unwrap(),
        }
    }

    #[test]
    fn pair_differs_only_in_paths() {
        let m = generate(&spec(7), &empirical());
        assert_eq!(m.disjoint.changes.len(), 12);
        for (d, o) in m.disjoint.changes.iter().zip(&m.overlapping.changes) {
            assert_eq!(
                (d.index, d.arrival_s, d.gate_cost_s, d.paths.len()),
                (o.index, o.arrival_s, o.gate_cost_s, o.paths.len())
            );
        }
        assert_eq!(m.disjoint.overlapping_pairs(), 0);
        let non_empty = m
            .overlapping
            .changes
            .iter()
            .filter(|c| !c.paths.is_empty())
            .count();
        assert_eq!(
            m.overlapping.overlapping_pairs(),
            non_empty * (non_empty - 1) / 2
        );
    }

    #[test]
    fn seed_pins_the_output() {
        let e = empirical();
        assert_eq!(
            generate(&spec(7), &e).digest(),
            generate(&spec(7), &e).digest()
        );
        assert_ne!(
            generate(&spec(7), &e).digest(),
            generate(&spec(8), &e).digest()
        );
    }

    #[test]
    fn draws_only_observed_values() {
        let m = generate(&spec(3), &empirical());
        assert!(
            m.disjoint
                .changes
                .iter()
                .all(|c| [60, 600].contains(&c.gate_cost_s))
        );
        assert!(
            m.disjoint
                .changes
                .iter()
                .all(|c| [0, 1, 3, 5].contains(&c.paths.len()))
        );
        let gaps: Vec<i64> = m
            .disjoint
            .changes
            .windows(2)
            .map(|w| w[1].arrival_s - w[0].arrival_s)
            .collect();
        assert!(gaps.iter().all(|g| [10, 100].contains(g)));
        assert_eq!(m.disjoint.changes[0].arrival_s, 0);
    }

    #[test]
    fn pins_name_the_shape_and_share_the_digest() {
        let m = generate(&spec(7), &empirical());
        let (d, o) = (m.pin(Shape::Disjoint), m.pin(Shape::Overlapping));
        assert_eq!(d.id, "workload:7-12-2/disjoint");
        assert_eq!(o.id, "workload:7-12-2/overlapping");
        assert_eq!(
            (d.sha256.as_str(), o.sha256.as_str()),
            (m.digest().as_str(), m.digest().as_str())
        );
        assert_eq!(m.get(Shape::Overlapping), &m.overlapping);
    }

    #[test]
    fn refuses_empty_distributions() {
        assert_eq!(
            Empirical::new("x".into(), vec![], vec![1], vec![1]),
            Err(Error::Empty("footprints"))
        );
        assert_eq!(
            Empirical::new("x".into(), vec![1], vec![], vec![1]),
            Err(Error::Empty("gate costs"))
        );
        assert_eq!(
            Empirical::new("x".into(), vec![1], vec![1], vec![]),
            Err(Error::Empty("arrival gaps"))
        );
    }
}
