//! A small, fully specified pseudo-random generator, so a seed pins a workload
//! on every platform and toolchain.

/// SplitMix64 (Steele, Lea and Flood, 2014). Its output for a seed is fixed by
/// its definition; no library version can change it.
#[derive(Clone, Debug)]
pub struct SplitMix64(u64);

impl SplitMix64 {
    pub fn new(seed: u64) -> Self {
        SplitMix64(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A uniform index in `0..len`, without modulo bias (rejection sampling).
    /// Returns `None` when `len` is zero.
    pub fn below(&mut self, len: usize) -> Option<usize> {
        let n = u64::try_from(len).ok().filter(|n| *n > 0)?;
        let zone = u64::MAX - u64::MAX % n;
        loop {
            let x = self.next_u64();
            if x < zone {
                return usize::try_from(x % n).ok();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SplitMix64;

    #[test]
    fn matches_the_reference_sequence() {
        // Reference outputs of SplitMix64 for seed 0 (Vigna's splitmix64.c).
        let mut r = SplitMix64::new(0);
        assert_eq!(r.next_u64(), 0xe220_a839_7b1d_cdaf);
        assert_eq!(r.next_u64(), 0x6e78_9e6a_a1b9_65f4);
        assert_eq!(r.next_u64(), 0x06c4_5d18_8009_454f);
    }

    #[test]
    fn below_stays_in_range_and_refuses_empty() {
        let mut r = SplitMix64::new(919);
        assert_eq!(r.below(0), None);
        assert!((0..1000).all(|_| r.below(7).is_some_and(|i| i < 7)));
        assert_eq!(r.below(1), Some(0));
    }
}
