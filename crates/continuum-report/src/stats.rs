//! Integer summaries: nearest-rank percentiles and a seeded bootstrap. Pure.

use continuum_bench::rng::SplitMix64;

/// Bootstrap resamples per interval.
pub const RESAMPLES: usize = 2000;
/// Seed of every bootstrap in the report, so intervals are reproducible.
pub const SEED: u64 = 924;

/// Nearest-rank percentile of sorted values; `None` when empty.
pub fn rank<T: Copy>(sorted: &[T], pct: usize) -> Option<T> {
    let i = (pct * sorted.len()).div_ceil(100).max(1);
    sorted.get(i - 1).copied()
}

/// Percentile with a 95% percentile-bootstrap interval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Estimate {
    pub value: i64,
    pub low: i64,
    pub high: i64,
}

/// `pct` of `values` with its bootstrap interval; `None` when empty.
pub fn bootstrap(values: &[i64], pct: usize, rng: &mut SplitMix64) -> Option<Estimate> {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let value = rank(&sorted, pct)?;
    let mut draws = Vec::with_capacity(RESAMPLES);
    let mut sample = vec![0; sorted.len()];
    for _ in 0..RESAMPLES {
        for slot in &mut sample {
            *slot = sorted[rng.below(sorted.len())?];
        }
        sample.sort_unstable();
        draws.push(rank(&sample, pct)?);
    }
    draws.sort_unstable();
    // 2.5% and 97.5% in per-mille, nearest rank.
    let at = |pm: usize| {
        draws
            .get((pm * draws.len()).div_ceil(1000).max(1) - 1)
            .copied()
    };
    Some(Estimate {
        value,
        low: at(25)?,
        high: at(975)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rank_is_nearest_rank() {
        let v: Vec<i64> = (1..=20).collect();
        assert_eq!(rank(&v, 50), Some(10));
        assert_eq!(rank(&v, 95), Some(19));
        assert_eq!(rank::<i64>(&[], 50), None);
    }

    #[test]
    fn bootstrap_is_seeded_and_brackets_its_value() {
        let v: Vec<i64> = (0..200).map(|i| (i * 37) % 101).collect();
        let a = bootstrap(&v, 95, &mut SplitMix64::new(SEED));
        let b = bootstrap(&v, 95, &mut SplitMix64::new(SEED));
        assert_eq!(a, b);
        let e = a.expect("values");
        assert!(e.low <= e.value && e.value <= e.high, "{e:?}");
        assert_eq!(bootstrap(&[], 50, &mut SplitMix64::new(SEED)), None);
    }

    #[test]
    fn constant_values_have_a_zero_width_interval() {
        let e = bootstrap(&[7; 30], 50, &mut SplitMix64::new(SEED)).expect("values");
        assert_eq!((e.low, e.value, e.high), (7, 7, 7));
    }
}
