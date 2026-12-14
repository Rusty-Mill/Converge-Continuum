//! Cross-crate adversarial conformance suite for the M1 change kernel.
//!
//! This crate ships no code. Its integration tests drive the kernel, the change
//! store, the Change API and the Git adapter together, and run one invariant set
//! through every publication path. See `docs/conformance-v1.md`.
#![forbid(unsafe_code)]
