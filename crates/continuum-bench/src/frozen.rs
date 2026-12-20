//! The frozen baseline: pinned references, verified byte for byte on load.
//!
//! - **M0 cohort** (#889/#891): 20 merged Rusty Mill PRs up to the M0 cutoff.
//!   Its manifest and archive stay where #889 accepted them; here they are
//!   pinned by digest only. The two samples #891 reproduced on two OS
//!   environments are kept as raw numstat captures whose digests equal the
//!   audited ones (`crates/continuum-baseline/fixtures/m0-2026-11-08`).
//! - **Enrichment** (#991): the `continuum-history` dataset
//!   `rusty-mill-2026w50`, a separate cohort with its own id.
//! - **Replay** (#992): the `continuum-replay` run over that dataset, the
//!   source of the estimated (counterfactual) rework metric.

use crate::compare::{Conditions, Distribution, MetricId, Pin, Provenance, Series, Unit};
use crate::workload::{Matched, Shape};
use continuum_history::dataset::{self as history, Dataset};
use continuum_history::metrics::Unit as HistoryUnit;
use continuum_history::report;
use continuum_replay::plan::Case;
use continuum_replay::record::Replay;
use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use std::fs;
use std::path::{Path, PathBuf};

/// Version of the reference text's layout and derivations.
pub const SCHEMA: &str = "continuum-bench/v1";

/// M0 cohort cutoff (UTC), as #891's accepted contract states it.
pub const M0_CUTOFF: &str = "2026-11-08T19:21:24Z";
/// M0 cohort size; every archived metric had n=20, missing=0.
pub const M0_COHORT_SIZE: usize = 20;
/// SHA-256 of the M0 cohort manifest (22 archive members), per #891.
pub const M0_MANIFEST_SHA256: &str =
    "584168c07bf359fea1824b970c6cff503d951b96f0fac0d23f8948783951de04";
/// SHA-256 of the accepted original M0 archive, per #889/#891.
pub const M0_ARCHIVE_SHA256: &str =
    "06461904e574b10632fc0327a220fd25f57acf3413600dcc4db5d5bb91906606";
/// SHA-256 of `samples.tsv`, which pins each sample's raw and stdout digests.
pub const M0_SAMPLES_SHA256: &str =
    "df167ee344189a7945b1e088d5231b4e5e6e4982af1a3ee3615a3c6a750b020d";
/// The #991 enrichment dataset and the SHA-256 of its `manifest.json`.
pub const HISTORY_DATASET: &str = "rusty-mill-2026w50";
pub const HISTORY_MANIFEST_SHA256: &str =
    "f9257e7f528a6023279dc4b0d8b5211bae75f6322387ea66245639e62ad6f166";
/// SHA-256 of the #992 replay's `manifest.json` over that dataset.
pub const REPLAY_MANIFEST_SHA256: &str =
    "0f39f952332af53602e35860a2d3874241ef19f2a4366d28d1787c28b4e0fd6c";

/// Name of the estimated rework metric derived from the replay.
pub const ESTIMATED_RESOLUTION: &str = "resolution_paths_last_premerge";
/// How [`ESTIMATED_RESOLUTION`] is estimated.
pub const RESOLUTION_METHOD: &str = "continuum-replay exact-path, last pre-merge revision";

/// Why the frozen baseline could not be loaded.
#[derive(Debug)]
pub enum Error {
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    /// Bytes differ from their pin.
    Digest {
        what: String,
        expected: String,
        actual: String,
    },
    /// A pinned file is readable but malformed.
    Parse {
        what: String,
        why: String,
    },
    History(history::Error),
    Replay(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Error::Digest {
                what,
                expected,
                actual,
            } => write!(f, "{what}: sha256 {actual}, pinned {expected}"),
            Error::Parse { what, why } => write!(f, "{what}: {why}"),
            Error::History(e) => write!(f, "history dataset: {e}"),
            Error::Replay(e) => write!(f, "replay: {e}"),
        }
    }
}

impl std::error::Error for Error {}

fn read(path: &Path) -> Result<Vec<u8>, Error> {
    fs::read(path).map_err(|source| Error::Io {
        path: path.to_owned(),
        source,
    })
}

fn pinned(what: &str, bytes: &[u8], expected: &str) -> Result<(), Error> {
    let actual = history::sha256(bytes);
    if actual == expected {
        return Ok(());
    }
    Err(Error::Digest {
        what: what.to_owned(),
        expected: expected.to_owned(),
        actual,
    })
}

/// Git numstat footprint, as the M0 CLI defines it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Footprint {
    pub paths: u64,
    pub binary_paths: u64,
    pub lines_added: u64,
    pub lines_deleted: u64,
}

/// One reproduced M0 sample.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sample {
    pub pr: u64,
    pub first_parent: String,
    pub merge: String,
    pub raw_sha256: String,
    pub stdout_sha256: String,
    pub footprint: Footprint,
}

/// The M0 samples, each raw capture checked against its pinned digest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct M0 {
    pub samples: Vec<Sample>,
}

impl M0 {
    /// Loads `samples.tsv` and the captures beside it from `dir`.
    pub fn load(dir: &Path) -> Result<M0, Error> {
        let table = read(&dir.join("samples.tsv"))?;
        pinned("samples.tsv", &table, M0_SAMPLES_SHA256)?;
        let text = String::from_utf8(table).map_err(|e| Error::Parse {
            what: "samples.tsv".into(),
            why: e.to_string(),
        })?;
        let samples = text
            .lines()
            .skip(1)
            .map(parse_sample)
            .collect::<Result<Vec<_>, _>>()?;
        for s in &samples {
            let name = format!("pr{}.numstat", s.pr);
            pinned(&name, &read(&dir.join(&name))?, &s.raw_sha256)?;
        }
        Ok(M0 { samples })
    }
}

fn parse_sample(line: &str) -> Result<Sample, Error> {
    let bad = |why: &str| Error::Parse {
        what: "samples.tsv".into(),
        why: format!("{why}: {line}"),
    };
    let f: Vec<&str> = line.split('\t').collect();
    let [
        pr,
        parent,
        merge,
        raw,
        stdout,
        paths,
        binary,
        added,
        deleted,
    ] = f[..]
    else {
        return Err(bad("expected 9 fields"));
    };
    let num = |s: &str| s.parse::<u64>().map_err(|_| bad("not a count"));
    Ok(Sample {
        pr: num(pr)?,
        first_parent: parent.to_owned(),
        merge: merge.to_owned(),
        raw_sha256: raw.to_owned(),
        stdout_sha256: stdout.to_owned(),
        footprint: Footprint {
            paths: num(paths)?,
            binary_paths: num(binary)?,
            lines_added: num(added)?,
            lines_deleted: num(deleted)?,
        },
    })
}

/// Where the pinned references live.
#[derive(Clone, Debug)]
pub struct Paths {
    pub m0: PathBuf,
    pub history: PathBuf,
    pub replay: PathBuf,
}

impl Paths {
    /// The in-repository fixture locations, from the workspace root.
    pub fn in_repo(root: &Path) -> Paths {
        Paths {
            m0: root.join("crates/continuum-baseline/fixtures/m0-2026-11-08"),
            history: root.join("crates/continuum-history/fixtures/rusty-mill-2026w50"),
            replay: root.join("crates/continuum-replay/fixtures/rusty-mill-2026w50"),
        }
    }
}

/// All pinned references, verified.
#[derive(Clone, Debug)]
pub struct Frozen {
    pub m0: M0,
    pub history: Dataset,
    pub replay: Replay,
}

impl Frozen {
    /// Loads every reference and refuses any byte that differs from its pin.
    pub fn load(paths: &Paths) -> Result<Frozen, Error> {
        let m0 = M0::load(&paths.m0)?;
        let manifest = read(&paths.history.join("manifest.json"))?;
        pinned("history manifest.json", &manifest, HISTORY_MANIFEST_SHA256)?;
        let history = Dataset::load(&paths.history).map_err(Error::History)?;
        let replay_manifest = read(&paths.replay.join("manifest.json"))?;
        pinned(
            "replay manifest.json",
            &replay_manifest,
            REPLAY_MANIFEST_SHA256,
        )?;
        let replay = Replay::load(&paths.replay).map_err(Error::Replay)?;
        replay
            .verify_history(HISTORY_MANIFEST_SHA256)
            .map_err(Error::Replay)?;
        Ok(Frozen {
            m0,
            history,
            replay,
        })
    }

    /// The cohort pin every comparison against this baseline must share.
    pub fn cohort(&self) -> Pin {
        Pin {
            id: format!("history:{HISTORY_DATASET}"),
            sha256: HISTORY_MANIFEST_SHA256.into(),
        }
    }

    /// The historical conditions, recorded as the sources record them.
    pub fn conditions(&self) -> Conditions {
        let m = &self.history.manifest;
        let entries = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect()
        };
        Conditions {
            cohort: self.cohort(),
            workload: None,
            policy: entries(&[
                (
                    "integration",
                    "github merge queue (merge_group runs observed)",
                ),
                ("required_checks", "not recorded by source"),
                ("batching", "not recorded by source"),
            ]),
            environment: entries(&[
                ("repository", &format!("{} base {}", m.repo, m.base)),
                ("ci_runners", "GitHub-hosted; type and load not recorded"),
                ("replay_git", "git version 2.43.0"),
            ]),
            commands: vec![
                format!(
                    "continuum-history capture {} {} <window> <cutoff> 3 {HISTORY_DATASET}",
                    m.repo, m.base
                ),
                "continuum-replay run <history> <clone> <out> 6 2".into(),
            ],
        }
    }

    /// The baseline series: every `continuum-history` metric (observed) and
    /// the replay's resolution-path estimate (estimated rework).
    pub fn series(&self) -> Series {
        let mut metrics: BTreeMap<MetricId, Distribution> = report::summaries(&self.history)
            .into_iter()
            .map(|s| {
                let id = MetricId {
                    name: s.metric.name().into(),
                    unit: match s.metric.unit() {
                        HistoryUnit::Seconds => Unit::Seconds,
                        HistoryUnit::Count => Unit::Count,
                    },
                    provenance: Provenance::Observed,
                };
                let missing = s
                    .missing
                    .iter()
                    .map(|(g, n)| (g.label().to_owned(), *n))
                    .collect();
                let d = Distribution {
                    n: s.n,
                    not_applicable: s.not_applicable,
                    missing,
                    p50: s.p50,
                    p90: s.p90,
                    min: s.min,
                    max: s.max,
                };
                (id, d)
            })
            .collect();
        metrics.insert(
            MetricId {
                name: ESTIMATED_RESOLUTION.into(),
                unit: Unit::Count,
                provenance: Provenance::Estimated {
                    method: RESOLUTION_METHOD.into(),
                },
            },
            self.estimated_resolution(),
        );
        Series {
            label: format!("frozen-baseline {HISTORY_DATASET}"),
            conditions: self.conditions(),
            metrics,
        }
    }

    /// The baseline set beside trials of one shape of `workload`:
    /// [`Frozen::series`], pinned to that workload, because the workload
    /// resamples exactly these observed distributions. `None` when the
    /// workload was drawn from another source, so a foreign workload never
    /// borrows this baseline. The pin is a pairing key, not a claim that the
    /// historical cohort ran the workload.
    pub fn series_for(&self, workload: &Matched, shape: Shape) -> Option<Series> {
        if workload.source != self.cohort().to_string() {
            return None;
        }
        let mut series = self.series();
        series.conditions.workload = Some(workload.pin(shape));
        series.label = format!("{} (source of {})", series.label, workload.pin(shape).id);
        Some(series)
    }

    /// Paths a single change shares with the mainline at its last pre-merge
    /// revision, per PR: zero when it applied, the replay's count when it
    /// conflicted. A counterfactual: Git's textual merge integrated them all.
    fn estimated_resolution(&self) -> Distribution {
        let mut values = Vec::new();
        let mut missing = BTreeMap::new();
        for t in &self.replay.trials {
            let last_single = t.case == Case::Single && t.index == t.merge_index;
            if !last_single {
                continue;
            }
            match (t.outcome.as_str(), t.resolution_paths) {
                ("applied", _) => values.push(0),
                ("conflicted", Some(n)) => values.push(i64::try_from(n).unwrap_or(i64::MAX)),
                _ => *missing.entry("not_resolved".to_owned()).or_insert(0) += 1,
            }
        }
        Distribution::of(values, 0, missing)
    }

    /// The reference text: every pin, the M0 samples and the baseline series.
    pub fn render(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "frozen baseline ({SCHEMA})");
        let _ = writeln!(
            out,
            "M0 cohort (#889/#891), reused unchanged: {M0_COHORT_SIZE} merged PRs up to {M0_CUTOFF}"
        );
        let _ = writeln!(out, "  manifest sha256 {M0_MANIFEST_SHA256}");
        let _ = writeln!(
            out,
            "  archive sha256 {M0_ARCHIVE_SHA256} (kept where #889 accepted it)"
        );
        let _ = writeln!(
            out,
            "  reproduced samples (samples.tsv sha256 {M0_SAMPLES_SHA256}):"
        );
        for s in &self.m0.samples {
            let f = s.footprint;
            let _ = writeln!(
                out,
                "    pr {} {}..{} paths={} binary_paths={} lines_added={} lines_deleted={}",
                s.pr,
                s.first_parent,
                s.merge,
                f.paths,
                f.binary_paths,
                f.lines_added,
                f.lines_deleted
            );
            let _ = writeln!(
                out,
                "      raw sha256 {} stdout sha256 {}",
                s.raw_sha256, s.stdout_sha256
            );
        }
        let _ = writeln!(
            out,
            "enrichment (#991) {HISTORY_DATASET}: {} PRs, {} runs; manifest sha256 {HISTORY_MANIFEST_SHA256}",
            self.history.prs.len(),
            self.history.runs.len()
        );
        let _ = writeln!(
            out,
            "replay (#992): {} changes, {} trials; manifest sha256 {REPLAY_MANIFEST_SHA256}",
            self.replay.changes.len(),
            self.replay.trials.len()
        );
        out.push_str(&crate::compare::render_series(&self.series()));
        out
    }
}
