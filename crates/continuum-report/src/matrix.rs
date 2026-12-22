//! Observed #923 matrix runs, read from their pinned report files. One host,
//! one run per scale: these are experimental results, not reproducible bytes,
//! so each file is pinned by SHA-256 and parsed, never regenerated. Pure.
//!
//! A run's [`Source`] says what it can show. Timings come from any run.
//! Correctness evidence comes only from a run of the corrected matrix (#59
//! `1c38ce2`, plus #1907's check against the frozen workload) that names its
//! source commit and reports that matrix's full predicate set per fault.

use continuum_history::dataset::sha256;
use std::fmt;

/// Which matrix code produced a pinned run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// Timings only. Produced before #59's fault-observation corrections
    /// (`1c38ce2`): its correctness rows do not observe each injected fault.
    Historical { produced_by: &'static str },
    /// Produced at this commit of the corrected matrix; correctness counts.
    /// The file must name the same commit on its `- source:` line.
    Exact { commit: &'static str },
}

/// A matrix report file, its SHA-256 pin and its source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pinned {
    pub file: &'static str,
    pub sha256: &'static str,
    pub source: Source,
}

/// Checks the corrected matrix reports per trial: eleven for every trial (ten
/// from #59 `1c38ce2`, and #1907's `main replays the frozen workload`), plus the
/// fault's own predicate, plus `restart rebuilt the same jobs`. `None` for a
/// fault it does not know.
pub fn corrected_checks(fault: &str) -> Option<u32> {
    match fault {
        "none" | "repeated-delivery" => Some(11),
        "stale-ref" | "partition" | "lost-lease" => Some(12),
        "restart" => Some(13),
        _ => None,
    }
}

/// One trial row of a matrix report. Times are workload seconds unless named.
#[derive(Clone, Debug, PartialEq)]
pub struct Trial {
    pub shape: String,
    pub fault: String,
    pub integrated: (u32, u32),
    pub latency: (i64, i64),
    pub latency_est: (i64, i64),
    pub validations: u32,
    pub redundant: u32,
    pub rebases: u32,
    pub util_pct: u32,
    pub max_wait: i64,
    pub correct: (u32, u32),
    /// Host wall time of the whole trial.
    pub makespan_host_s: f64,
    pub prepare_ms: u32,
    pub promote_ms: u32,
}

impl Trial {
    /// Integrations per workload hour over the trial's makespan.
    pub fn per_hour(&self, us_per_s: u64) -> f64 {
        let workload_s = self.makespan_host_s * 1e6 / us_per_s as f64;
        f64::from(self.integrated.0) * 3600.0 / workload_s
    }

    /// Redundant validations per integrated change.
    pub fn redundant_per_change(&self) -> f64 {
        f64::from(self.redundant) / f64::from(self.integrated.0.max(1))
    }

    /// Every reported check passed and every change integrated.
    pub fn is_correct(&self) -> bool {
        self.correct.0 == self.correct.1 && self.integrated.0 == self.integrated.1
    }

    /// The row reports exactly the corrected matrix's predicate set.
    pub fn has_corrected_checks(&self) -> bool {
        corrected_checks(&self.fault) == Some(self.correct.1)
    }
}

/// One matrix report: its pin, command, time scale and trials.
#[derive(Clone, Debug, PartialEq)]
pub struct Matrix {
    pub source: Source,
    pub file: String,
    pub sha256: String,
    pub command: String,
    /// Microseconds of host time per workload second.
    pub us_per_s: u64,
    pub trials: Vec<Trial>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Pin {
        file: String,
        actual: String,
    },
    Command(String),
    /// The file does not name the commit its `Source::Exact` pin claims.
    Source {
        file: String,
        commit: &'static str,
    },
    Row {
        file: String,
        line: String,
    },
    Empty(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Pin { file, actual } => {
                write!(f, "{file}: sha256 {actual} differs from its pin")
            }
            Error::Command(file) => write!(f, "{file}: no `- command:` line with a time scale"),
            Error::Source { file, commit } => {
                write!(f, "{file}: does not say it was produced at {commit}")
            }
            Error::Row { file, line } => write!(f, "{file}: unreadable trial row: {line}"),
            Error::Empty(file) => write!(f, "{file}: no trial rows"),
        }
    }
}

impl std::error::Error for Error {}

impl Matrix {
    /// Trials that count as correctness evidence: from an exact-source run,
    /// reporting the corrected predicate set. Correct or not.
    pub fn evidence(&self) -> impl Iterator<Item = &Trial> {
        let exact = matches!(self.source, Source::Exact { .. });
        self.trials
            .iter()
            .filter(move |t| exact && t.has_corrected_checks())
    }
}

/// Parses a matrix report after checking it against its pin.
pub fn parse(pinned: &Pinned, bytes: &[u8]) -> Result<Matrix, Error> {
    let file = pinned.file;
    let actual = sha256(bytes);
    if actual != pinned.sha256 {
        return Err(Error::Pin {
            file: file.into(),
            actual,
        });
    }
    let text = String::from_utf8_lossy(bytes);
    if let Source::Exact { commit } = pinned.source {
        let named = text.lines().find_map(|l| l.strip_prefix("- source: "));
        if named != Some(commit) {
            return Err(Error::Source {
                file: file.into(),
                commit,
            });
        }
    }
    let command = text
        .lines()
        .find_map(|l| l.strip_prefix("- command: "))
        .map(|c| c.trim_matches('`').to_owned())
        .ok_or_else(|| Error::Command(file.into()))?;
    let us_per_s = command
        .split_whitespace()
        .last()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| Error::Command(file.into()))?;
    let trials = text
        .lines()
        .filter(|l| l.starts_with("| disjoint |") || l.starts_with("| overlapping |"))
        .map(|l| {
            row(l).ok_or_else(|| Error::Row {
                file: file.into(),
                line: l.into(),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    if trials.is_empty() {
        return Err(Error::Empty(file.into()));
    }
    Ok(Matrix {
        source: pinned.source,
        file: file.into(),
        sha256: actual,
        command,
        us_per_s,
        trials,
    })
}

fn pair<T: std::str::FromStr>(cell: &str, sep: char) -> Option<(T, T)> {
    let (a, b) = cell.split_once(sep)?;
    Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
}

fn row(line: &str) -> Option<Trial> {
    let c: Vec<&str> = line
        .trim()
        .trim_matches('|')
        .split('|')
        .map(str::trim)
        .collect();
    let [
        shape,
        fault,
        integrated,
        latency,
        latency_est,
        _,
        _,
        _,
        _,
        validations,
        rebases,
        _,
        util,
        max_wait,
        correct,
        makespan,
        host,
    ] = c.as_slice()
    else {
        return None;
    };
    let (validations, redundant) = validations.split_once(' ')?;
    let (prepare_ms, promote_ms) = pair(host, '/')?;
    Some(Trial {
        shape: (*shape).into(),
        fault: (*fault).into(),
        integrated: pair(integrated, '/')?,
        latency: pair(latency, '/')?,
        latency_est: pair(latency_est, '/')?,
        validations: validations.parse().ok()?,
        redundant: redundant.trim_matches(['(', ')']).parse().ok()?,
        rebases: rebases.parse().ok()?,
        util_pct: util.parse().ok()?,
        max_wait: max_wait.parse().ok()?,
        correct: pair(correct, '/')?,
        makespan_host_s: makespan.strip_suffix(" s")?.parse().ok()?,
        prepare_ms,
        promote_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROW: &str = "| disjoint | none | 12/12 | 6490/16521 | 584/1284 | 6/1442 | 0/709 | 888/1654 | 482/711 | 33 (21) | 0 | passed 33 | 44 | 1442 | 9/9 | 21.1 s | 247 / 343 |";

    fn file(rows: &str) -> String {
        format!(
            "# M5 matrix\n\n- command: `cargo run ... -- 923 12 2 500`\n- source: test\n\n{rows}\n"
        )
    }

    fn parse_as(text: &str, source: Source) -> Result<Matrix, Error> {
        let pin = sha256(text.as_bytes());
        let pinned = Pinned {
            file: "f",
            sha256: Box::leak(pin.into_boxed_str()),
            source,
        };
        parse(&pinned, text.as_bytes())
    }

    const OLD: Source = Source::Historical {
        produced_by: "test",
    };
    const EXACT: Source = Source::Exact { commit: "test" };

    #[test]
    fn parses_a_row_and_its_scale() {
        let text = file(ROW);
        let m = parse_as(&text, OLD).expect("parses");
        assert_eq!(m.us_per_s, 500);
        let t = &m.trials[0];
        assert_eq!(
            (t.latency, t.validations, t.redundant),
            ((6490, 16521), 33, 21)
        );
        assert_eq!((t.prepare_ms, t.promote_ms, t.correct), (247, 343, (9, 9)));
        assert!(t.is_correct());
        // 21.1 host s at 500 us per s is 42 200 workload s for 12 changes.
        assert!((t.per_hour(500) - 12.0 * 3600.0 / 42_200.0).abs() < 1e-9);
    }

    #[test]
    fn refuses_a_changed_file() {
        let text = file(ROW);
        let pinned = Pinned {
            file: "f",
            sha256: "0",
            source: OLD,
        };
        let e = parse(&pinned, text.as_bytes());
        assert!(matches!(e, Err(Error::Pin { .. })));
    }

    #[test]
    fn refuses_a_short_row_and_an_empty_file() {
        let bad = file("| disjoint | none | 12/12 |");
        let e = parse_as(&bad, OLD);
        assert!(matches!(e, Err(Error::Row { .. })));
        let empty = file("");
        let e = parse_as(&empty, OLD);
        assert_eq!(e, Err(Error::Empty("f".into())));
    }

    #[test]
    fn a_failed_check_is_not_correct() {
        let text = file(&ROW.replace("9/9", "8/9"));
        let m = parse_as(&text, OLD).expect("parses");
        assert!(!m.trials[0].is_correct());
    }

    #[test]
    fn only_exact_runs_with_the_corrected_predicates_are_evidence() {
        let corrected = file(&ROW.replace("9/9", "11/11"));
        assert_eq!(
            parse_as(&corrected, OLD)
                .expect("parses")
                .evidence()
                .count(),
            0
        );
        assert_eq!(
            parse_as(&corrected, EXACT)
                .expect("parses")
                .evidence()
                .count(),
            1
        );
        // Neither the pre-correction predicate set (9 checks for `none`) nor
        // #59's without the frozen-workload check (10) counts.
        for old in ["9/9", "10/10"] {
            let old = file(&ROW.replace("9/9", old));
            assert_eq!(parse_as(&old, EXACT).expect("parses").evidence().count(), 0);
        }
    }

    #[test]
    fn an_exact_run_must_name_its_commit() {
        for text in [
            file(ROW).replace("- source: test\n", ""),
            file(ROW).replace("- source: test", "- source: test-dirty"),
        ] {
            assert!(matches!(parse_as(&text, EXACT), Err(Error::Source { .. })));
            assert!(parse_as(&text, OLD).is_ok());
        }
    }
}
