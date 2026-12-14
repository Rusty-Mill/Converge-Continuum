//! Cross-crate adversarial conformance suite for the M1 change kernel.
//!
//! This crate ships no code. Its integration tests drive the kernel, the change
//! store, the Change API and the Git adapter together, and run one invariant set
//! through every publication path. See `docs/conformance-v1.md`.
//!
//! `examples/m1_slice.rs` is the runnable M1 vertical-slice demonstration (#899);
//! `tests/m1_slice.rs` runs the same code in CI. See `docs/m1-slice-demo.md`.
#![forbid(unsafe_code)]
