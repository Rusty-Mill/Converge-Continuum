//! M5 comparison and staged-rollout recommendation (Mill Board #924). See
//! `docs/m5-comparison-v1.md`.
//!
//! Read-only over three pinned inputs, kept apart in the report:
//! [`baseline`] (the #919 frozen GitHub merge-queue cohort, observed),
//! [`experiment`] (the #922 holdout simulation, deterministic and estimated)
//! and [`matrix`] (the #923 runs on one host, observed and not reproducible
//! byte for byte, so pinned by file digest). [`verdict`] evaluates fixed
//! criteria over them. Nothing here changes a policy, a ref or a card.
#![forbid(unsafe_code)]

pub mod baseline;
pub mod experiment;
pub mod matrix;
pub mod render;
pub mod stats;
pub mod verdict;

use continuum_bench::frozen::{self, Frozen, Paths};
use continuum_experiment::run;
use matrix::{Pinned, Source};
use std::fmt;
use std::path::Path;

/// Report schema, printed first.
pub const SCHEMA: &str = "continuum-report/v1";

/// Every pinned run predates #59's `1c38ce2`: the 0.5 and 2 ms runs came from
/// #923's thread, the 10 ms run from this branch at #59's `777a033`.
const PRE_CORRECTION: &str = "#923 matrix before 1c38ce2 (fault-observation corrections)";

/// The #923 matrix reports under `crates/continuum-report/fixtures`, pinned.
/// The first three are historical: timings, not correctness evidence. The
/// last is the corrected matrix at main `7837370` (#59 merged, predicates as
/// of `1c38ce2`): correctness evidence.
pub const MATRIX_RUNS: [Pinned; 4] = [
    Pinned {
        file: "m5-matrix-923-12-2-500.md",
        sha256: "ea6586f179f2e4f3c6db74390b395fc57c0e7df03bb3668e38a0d77a35b74257",
        source: Source::Historical {
            produced_by: PRE_CORRECTION,
        },
    },
    Pinned {
        file: "m5-matrix-923-12-2-2000.md",
        sha256: "11d5405300b5993079745a6cf55837909e75ad2da5feacec7ad1b18589923646",
        source: Source::Historical {
            produced_by: PRE_CORRECTION,
        },
    },
    Pinned {
        file: "m5-matrix-923-12-2-10000.md",
        sha256: "78a92abad72c5cf8ec52820aeb1b1654795afa278cc5ce976a4384849ad65add",
        source: Source::Historical {
            produced_by: PRE_CORRECTION,
        },
    },
    Pinned {
        file: "m5-matrix-923-12-2-500-exact-7837370.md",
        sha256: "92b41fd167a5b3977e9c053c689f9bbc22b787828b4c47f6e3c0ac2641c50d08",
        source: Source::Exact {
            commit: "7837370 (main after #59)",
        },
    },
];

/// Everything the report shows.
#[derive(Clone, Debug)]
pub struct Report {
    pub baseline: baseline::Baseline,
    pub arms: Vec<experiment::ArmResult>,
    pub matrices: Vec<matrix::Matrix>,
    pub criteria: Vec<verdict::Criterion>,
    pub stages: Vec<verdict::Stage>,
}

#[derive(Debug)]
pub enum Error {
    Frozen(frozen::Error),
    Experiment(run::Error),
    Matrix(matrix::Error),
    Read(String, std::io::Error),
    /// An input held no values to summarize.
    Empty(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Frozen(e) => write!(f, "frozen baseline: {e}"),
            Error::Experiment(e) => write!(f, "experiment: {e}"),
            Error::Matrix(e) => write!(f, "matrix: {e}"),
            Error::Read(p, e) => write!(f, "{p}: {e}"),
            Error::Empty(what) => write!(f, "{what}: no values"),
        }
    }
}

impl std::error::Error for Error {}

impl Report {
    /// Loads every pinned input under the workspace `root` and evaluates.
    pub fn build(root: &Path) -> Result<Report, Error> {
        let frozen = Frozen::load(&Paths::in_repo(root)).map_err(Error::Frozen)?;
        let experiment = run::run(&frozen).map_err(Error::Experiment)?;
        let dir = root.join("crates/continuum-report/fixtures");
        let matrices = MATRIX_RUNS
            .iter()
            .map(|pinned| {
                let path = dir.join(pinned.file);
                let bytes =
                    std::fs::read(&path).map_err(|e| Error::Read(path.display().to_string(), e))?;
                matrix::parse(pinned, &bytes).map_err(Error::Matrix)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let baseline = baseline::build(&frozen).ok_or(Error::Empty("baseline latency"))?;
        let arms = experiment::summarize(&experiment);
        let criteria =
            verdict::criteria(&baseline, &arms, &matrices).ok_or(Error::Empty("matrix runs"))?;
        let stages = verdict::stages(&criteria);
        Ok(Report {
            baseline,
            arms,
            matrices,
            criteria,
            stages,
        })
    }
}
