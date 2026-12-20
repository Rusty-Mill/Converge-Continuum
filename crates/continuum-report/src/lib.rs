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
use std::fmt;
use std::path::Path;

/// Report schema, printed first.
pub const SCHEMA: &str = "continuum-report/v1";

/// The #923 matrix reports, by file under `crates/continuum-report/fixtures`,
/// with their SHA-256 pins.
pub const MATRIX_RUNS: [(&str, &str); 3] = [
    (
        "m5-matrix-923-12-2-500.md",
        "ea6586f179f2e4f3c6db74390b395fc57c0e7df03bb3668e38a0d77a35b74257",
    ),
    (
        "m5-matrix-923-12-2-2000.md",
        "11d5405300b5993079745a6cf55837909e75ad2da5feacec7ad1b18589923646",
    ),
    (
        "m5-matrix-923-12-2-10000.md",
        "78a92abad72c5cf8ec52820aeb1b1654795afa278cc5ce976a4384849ad65add",
    ),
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
            .map(|(file, pin)| {
                let path = dir.join(file);
                let bytes =
                    std::fs::read(&path).map_err(|e| Error::Read(path.display().to_string(), e))?;
                matrix::parse(file, pin, &bytes).map_err(Error::Matrix)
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
