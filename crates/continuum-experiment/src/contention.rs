//! How much slower a validation runs beside others: the measured samples of
//! `continuum-worker`'s `contention` example, and the model the simulator can
//! be set to use (Mill Board #1933, `docs/contention-model-v1.md`). Pure.
//!
//! The model is a table: with `n` validations running, each progresses at
//! `1 / slowdown(n)` of the speed it has alone. A level that was not measured
//! is refused, never extrapolated.

use std::collections::BTreeMap;
use std::fmt;

/// Slowdown of a run that has the host to itself, in thousandths.
pub const ALONE: u64 = 1000;

const HEADER: &str = "round\tprofile\tlevel\tslot\tms";

/// The simulator's contention setting.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Contention {
    /// Runs never slow each other: the #922 assumption.
    #[default]
    None,
    /// Runs slow each other as this table says.
    Measured(Slowdowns),
}

impl Contention {
    /// The slowdown, in thousandths, with `running` validations at once;
    /// `None` if that level was not measured.
    pub fn at(&self, running: usize) -> Option<u64> {
        match self {
            Contention::None => Some(ALONE),
            Contention::Measured(table) => table.at(running),
        }
    }
}

impl fmt::Display for Contention {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Contention::None => f.write_str("no contention model"),
            Contention::Measured(t) => {
                write!(f, "contention model {} (slowdown/1000", t.name)?;
                for (n, s) in (1u32..).zip(&t.permille) {
                    write!(f, " {n}:{s}")?;
                }
                f.write_str(")")
            }
        }
    }
}

/// Slowdown per concurrency level, from one run up with no gap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Slowdowns {
    name: String,
    permille: Vec<u64>,
}

impl Slowdowns {
    /// A table whose first entry is one run alone. Refuses an empty table, a
    /// first entry other than [`ALONE`] and a speed-up as concurrency grows.
    pub fn new(name: &str, permille: Vec<u64>) -> Result<Self, Error> {
        if permille.first() != Some(&ALONE) || !permille.is_sorted() {
            return Err(Error::Table);
        }
        Ok(Self {
            name: name.to_owned(),
            permille,
        })
    }

    fn at(&self, running: usize) -> Option<u64> {
        self.permille.get(running.checked_sub(1)?).copied()
    }
}

/// Why samples or a table were refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// A line of the samples does not parse (1-based).
    Line(usize),
    /// The samples hold no row header.
    NoHeader,
    /// A batch does not hold exactly one sample per slot.
    Incomplete {
        profile: String,
        round: u32,
        level: u32,
    },
    /// The profile was not measured with one run alone.
    NoReference(String),
    /// Not a slowdown table: see [`Slowdowns::new`].
    Table,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Line(n) => write!(f, "contention samples: line {n} does not parse"),
            Error::NoHeader => f.write_str("contention samples: no row header"),
            Error::Incomplete {
                profile,
                round,
                level,
            } => write!(
                f,
                "contention samples: {profile} round {round} level {level} is incomplete"
            ),
            Error::NoReference(p) => write!(f, "contention samples: {p} has no run alone"),
            Error::Table => f.write_str(
                "slowdown table: must start at 1000 and never fall as concurrency grows",
            ),
        }
    }
}

impl std::error::Error for Error {}

/// Validation times by batch: (level, round) to one time per slot, ms.
type Batches = BTreeMap<(u32, u32), Vec<u64>>;

/// The same while parsing, keyed by slot so gaps and repeats show.
type Slots = BTreeMap<(u32, u32), BTreeMap<u32, u64>>;

/// The pinned samples.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Samples {
    /// The host and commands the samples state, one `key: value` each.
    pub notes: Vec<String>,
    profiles: BTreeMap<String, Batches>,
}

/// One concurrency level of a profile, summarized.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Level {
    pub level: u32,
    pub rounds: usize,
    pub runs: usize,
    /// Median, shortest and longest validation time, ms.
    pub median_ms: u64,
    pub min_ms: u64,
    pub max_ms: u64,
    /// Median time over the median time alone, in thousandths.
    pub slowdown: u64,
    /// The same ratio for the fastest and slowest round's median.
    pub round_slowdown: (u64, u64),
}

impl Samples {
    /// Parses the example's output: `#` notes, a header, then tab-separated
    /// rows. Strict: every batch must be complete.
    pub fn parse(text: &str) -> Result<Self, Error> {
        let mut notes = Vec::new();
        let mut slots: BTreeMap<String, Slots> = BTreeMap::new();
        let mut header = false;
        for (line, n) in text.lines().zip(1..) {
            if let Some(note) = line.strip_prefix("# ") {
                notes.push(note.to_owned());
                continue;
            }
            if !header && line == HEADER {
                header = true;
                continue;
            }
            let (profile, round, level, slot, ms) =
                row(line).filter(|_| header).ok_or(Error::Line(n))?;
            let batch = slots
                .entry(profile.to_owned())
                .or_default()
                .entry((level, round))
                .or_default();
            if batch.insert(slot, ms).is_some() {
                return Err(Error::Line(n));
            }
        }
        if !header {
            return Err(Error::NoHeader);
        }
        let mut profiles = BTreeMap::new();
        for (profile, batches) in slots {
            let mut complete = Batches::new();
            for ((level, round), times) in batches {
                if !times.keys().copied().eq(0..level) {
                    return Err(Error::Incomplete {
                        profile,
                        round,
                        level,
                    });
                }
                complete.insert((level, round), times.into_values().collect());
            }
            profiles.insert(profile, complete);
        }
        Ok(Self { notes, profiles })
    }

    pub fn profiles(&self) -> impl Iterator<Item = &str> {
        self.profiles.keys().map(String::as_str)
    }

    /// Every measured level of `profile`, lowest first.
    pub fn levels(&self, profile: &str) -> Result<Vec<Level>, Error> {
        let missing = || Error::NoReference(profile.to_owned());
        let batches = self.profiles.get(profile).ok_or_else(missing)?;
        let mut by_level: BTreeMap<u32, Vec<&[u64]>> = BTreeMap::new();
        for ((level, _), times) in batches {
            by_level.entry(*level).or_default().push(times);
        }
        let alone = by_level
            .get(&1)
            .map(|rounds| median(&rounds.concat()))
            .filter(|ms| *ms > 0)
            .ok_or_else(missing)?;
        let ratio = |ms: u64| (ms * ALONE + alone / 2) / alone;
        Ok(by_level
            .into_iter()
            .map(|(level, rounds)| {
                let all = rounds.concat();
                let medians = rounds.iter().map(|r| ratio(median(r)));
                Level {
                    level,
                    rounds: rounds.len(),
                    runs: all.len(),
                    median_ms: median(&all),
                    min_ms: all.iter().copied().min().unwrap_or(0),
                    max_ms: all.iter().copied().max().unwrap_or(0),
                    slowdown: ratio(median(&all)),
                    round_slowdown: (
                        medians.clone().min().unwrap_or(0),
                        medians.max().unwrap_or(0),
                    ),
                }
            })
            .collect())
    }

    /// The simulator setting for `profile`: the slowdown of each level from
    /// one up to the first gap. Noise that would make a busier host faster is
    /// flattened to the level below.
    pub fn model(&self, profile: &str) -> Result<Contention, Error> {
        let mut permille: Vec<u64> = Vec::new();
        for (level, n) in self.levels(profile)?.iter().zip(1..) {
            if level.level != n {
                break;
            }
            let floor = permille.last().copied().unwrap_or(ALONE);
            permille.push(level.slowdown.max(floor));
        }
        Slowdowns::new(profile, permille).map(Contention::Measured)
    }
}

fn row(line: &str) -> Option<(&str, u32, u32, u32, u64)> {
    let mut fields = line.split('\t');
    let round = fields.next()?.parse().ok()?;
    let profile = fields.next()?;
    let level = fields.next()?.parse().ok()?;
    let slot = fields.next()?.parse().ok()?;
    let ms = fields.next()?.parse().ok()?;
    fields
        .next()
        .is_none()
        .then_some((profile, round, level, slot, ms))
}

/// Nearest-rank median; 0 for no values.
fn median(values: &[u64]) -> u64 {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    sorted
        .get(values.len().div_ceil(2).saturating_sub(1))
        .copied()
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "# host: test\nround\tprofile\tlevel\tslot\tms\n\
        1\tp\t1\t0\t100\n2\tp\t1\t0\t100\n\
        1\tp\t2\t0\t150\n1\tp\t2\t1\t170\n2\tp\t2\t0\t160\n2\tp\t2\t1\t180\n\
        1\tp\t4\t0\t400\n1\tp\t4\t1\t400\n1\tp\t4\t2\t400\n1\tp\t4\t3\t400\n";

    #[test]
    fn levels_summarize_slowdown_and_spread() {
        let samples = Samples::parse(TEXT).unwrap();
        assert_eq!(samples.notes, ["host: test"]);
        let levels = samples.levels("p").unwrap();
        assert_eq!(levels.len(), 3);
        let two = &levels[1];
        assert_eq!((two.level, two.rounds, two.runs), (2, 2, 4));
        assert_eq!((two.min_ms, two.median_ms, two.max_ms), (150, 160, 180));
        assert_eq!(two.slowdown, 1600);
        assert_eq!(two.round_slowdown, (1500, 1600));
    }

    #[test]
    fn a_model_stops_at_the_first_unmeasured_level() {
        let model = Samples::parse(TEXT).unwrap().model("p").unwrap();
        assert_eq!(model.at(1), Some(1000));
        assert_eq!(model.at(2), Some(1600));
        assert_eq!(model.at(3), None, "level 3 was not measured");
        assert_eq!(model.at(4), None, "nor is anything above the gap used");
        assert_eq!(model.at(0), None);
    }

    #[test]
    fn a_model_never_speeds_up_with_concurrency() {
        let text = TEXT.replace("150", "90").replace("160", "90");
        let text = text.replace("170", "90").replace("180", "90");
        let samples = Samples::parse(&text).unwrap();
        assert_eq!(samples.levels("p").unwrap()[1].slowdown, 900);
        assert_eq!(samples.model("p").unwrap().at(2), Some(1000));
    }

    #[test]
    fn malformed_samples_are_refused() {
        assert_eq!(Samples::parse("# only notes\n"), Err(Error::NoHeader));
        assert_eq!(Samples::parse("1\tp\t1\t0\t5\n"), Err(Error::Line(1)));
        let twice = TEXT.replace("2\tp\t1\t0\t100", "1\tp\t1\t0\t100");
        assert_eq!(Samples::parse(&twice), Err(Error::Line(4)));
        let short = TEXT.replace("1\tp\t2\t1\t170\n", "");
        assert!(matches!(
            Samples::parse(&short),
            Err(Error::Incomplete { level: 2, .. })
        ));
        let samples = Samples::parse(&TEXT.replace("\tp\t1\t", "\tq\t1\t")).unwrap();
        assert_eq!(samples.levels("p"), Err(Error::NoReference("p".into())));
        assert_eq!(
            samples.model("none"),
            Err(Error::NoReference("none".into()))
        );
    }

    #[test]
    fn a_table_starts_alone_and_never_falls() {
        assert_eq!(Slowdowns::new("t", vec![]), Err(Error::Table));
        assert_eq!(Slowdowns::new("t", vec![1100]), Err(Error::Table));
        assert_eq!(
            Slowdowns::new("t", vec![1000, 1500, 1400]),
            Err(Error::Table)
        );
        assert!(Slowdowns::new("t", vec![1000, 1000, 1400]).is_ok());
    }
}
