//! Frozen baseline, matched workload generator and comparator for M5 trials.
//!
//! [`frozen::Frozen`] loads the pinned references (the M0 cohort's reproduced
//! samples, the `continuum-history` enrichment dataset and its
//! `continuum-replay` run), refusing any byte that differs from its pin, and
//! derives the baseline [`compare::Series`]. [`workload::generate`] draws a
//! matched pair of synthetic workloads (overlapping and disjoint) from that
//! baseline's observed distributions with a pinned seed. [`compare::compare`]
//! sets a trial series beside the baseline, refusing incomparable pairs and
//! listing every condition that differs. Nothing here measures anything new.
//! See `docs/bench-baseline-v1.md`.
#![forbid(unsafe_code)]

pub mod compare;
pub mod frozen;
pub mod rng;
pub mod workload;
