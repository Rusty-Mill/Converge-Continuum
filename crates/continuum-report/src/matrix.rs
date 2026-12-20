//! Observed #923 matrix runs, read from their pinned report files. One host,
//! one run per scale: these are experimental results, not reproducible bytes,
//! so each file is pinned by SHA-256 and parsed, never regenerated. Pure.

use continuum_history::dataset::sha256;
use std::fmt;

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

    pub fn is_correct(&self) -> bool {
        self.correct.0 == self.correct.1 && self.integrated.0 == self.integrated.1
    }
}

/// One matrix report: its pin, command, time scale and trials.
#[derive(Clone, Debug, PartialEq)]
pub struct Matrix {
    pub file: String,
    pub sha256: String,
    pub command: String,
    /// Microseconds of host time per workload second.
    pub us_per_s: u64,
    pub trials: Vec<Trial>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Pin { file: String, actual: String },
    Command(String),
    Row { file: String, line: String },
    Empty(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Pin { file, actual } => {
                write!(f, "{file}: sha256 {actual} differs from its pin")
            }
            Error::Command(file) => write!(f, "{file}: no `- command:` line with a time scale"),
            Error::Row { file, line } => write!(f, "{file}: unreadable trial row: {line}"),
            Error::Empty(file) => write!(f, "{file}: no trial rows"),
        }
    }
}

impl std::error::Error for Error {}

/// Parses a matrix report after checking it against its pin.
pub fn parse(file: &str, pin: &str, bytes: &[u8]) -> Result<Matrix, Error> {
    let actual = sha256(bytes);
    if actual != pin {
        return Err(Error::Pin {
            file: file.into(),
            actual,
        });
    }
    let text = String::from_utf8_lossy(bytes);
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
        format!("# M5 matrix\n\n- command: `cargo run ... -- 923 12 2 500`\n\n{rows}\n")
    }

    #[test]
    fn parses_a_row_and_its_scale() {
        let text = file(ROW);
        let m = parse("f", &sha256(text.as_bytes()), text.as_bytes()).expect("parses");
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
        let e = parse("f", &sha256(b"other"), text.as_bytes());
        assert!(matches!(e, Err(Error::Pin { .. })));
    }

    #[test]
    fn refuses_a_short_row_and_an_empty_file() {
        let bad = file("| disjoint | none | 12/12 |");
        let e = parse("f", &sha256(bad.as_bytes()), bad.as_bytes());
        assert!(matches!(e, Err(Error::Row { .. })));
        let empty = file("");
        let e = parse("f", &sha256(empty.as_bytes()), empty.as_bytes());
        assert_eq!(e, Err(Error::Empty("f".into())));
    }

    #[test]
    fn a_failed_check_is_not_correct() {
        let text = file(&ROW.replace("9/9", "8/9"));
        let m = parse("f", &sha256(text.as_bytes()), text.as_bytes()).expect("parses");
        assert!(!m.trials[0].is_correct());
    }
}
