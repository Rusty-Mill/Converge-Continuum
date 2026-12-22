//! Transactions: an independent identity with immutable, versioned manifests that
//! reference exact published changes. See `docs/transaction-v1.md`.
//!
//! [`Manifest`] is the pure domain record and its canonical encoding;
//! [`Transactions`] persists each version as an event in the shared journal.
//! Nothing here promotes, applies or grants anything.
#![forbid(unsafe_code)]

mod manifest;
mod port;
mod store;
mod wire;

pub use manifest::{
    Evidence, MANIFEST_SCHEMA, MAX_CHANGES, MAX_ENTRIES, Manifest, ManifestDigest, ManifestError,
    Membership, MembershipDigest, Target,
};
pub use store::{
    Defined, EVENT_KIND, EVENT_SCHEMA, OpenError, TransactionVersion, Transactions, recorded,
    stream_of,
};

/// Names are the Transaction port's: a transaction is unique within one repository.
pub use continuum_ports::{Branch, CheckName, PolicyRef, TransactionId};
