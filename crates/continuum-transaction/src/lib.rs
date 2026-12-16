//! Transactions: an independent identity with immutable, versioned manifests that
//! reference exact published changes. See `docs/transaction-v1.md`.
//!
//! [`Manifest`] is the pure domain record and its canonical encoding;
//! [`Transactions`] persists each version as an event in the shared journal.
//! Nothing here promotes, applies or grants anything.
#![forbid(unsafe_code)]

mod manifest;
mod store;
mod wire;

pub use manifest::{
    Branch, CheckName, Evidence, MANIFEST_SCHEMA, MAX_CHANGES, MAX_ENTRIES, MAX_LABEL, Manifest,
    ManifestDigest, ManifestError, Membership, MembershipDigest, PolicyRef, Target,
};
pub use store::{
    Defined, EVENT_KIND, EVENT_SCHEMA, OpenError, TransactionVersion, Transactions, stream_of,
};

/// Transaction names are the Transaction port's: unique within one repository.
pub use continuum_ports::TransactionId;
