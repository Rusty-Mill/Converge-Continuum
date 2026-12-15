//! Native Change API: draft -> publish -> get -> verify, with idempotent retries.
//!
//! In-process only; there is no network transport or publication service.
//! See `docs/change-api-v1.md` for the command and retry contract.
#![forbid(unsafe_code)]

mod log;
mod port;

pub use log::{Bound, CommandLog, IdempotencyKey, InvalidKey, LocalCommandLog, LogError};
pub use port::port_key;

use continuum_kernel::{ChangeId, GitBase, Provenance, PublishedChange, WorkingChange};
use continuum_store::{ChangeStore, Publication, StoreError};
use std::fmt;

/// Whether this call was the first use of its idempotency key or a retry of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    /// The key was unbound and is now bound to this change.
    Accepted,
    /// The key was already bound to this exact change: a retried command.
    Replayed,
}

/// Successful publish. The change is durable under `id` in every case.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Receipt {
    pub id: ChangeId,
    pub command: Command,
    /// `AlreadyPresent` on a replay, or when another command published the same content.
    pub publication: Publication,
}

/// A stored change whose bytes and direct references were verified on this read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verified {
    change: PublishedChange,
}

impl Verified {
    pub fn id(&self) -> &ChangeId {
        self.change.id()
    }
    pub fn schema_version(&self) -> u16 {
        self.change.id().schema_version()
    }
    pub fn hash_algorithm(&self) -> u8 {
        self.change.id().hash_algorithm()
    }
    pub fn base(&self) -> &GitBase {
        self.change.manifest().base()
    }
    pub fn provenance(&self) -> &Provenance {
        self.change.manifest().provenance()
    }
    pub fn change(&self) -> &PublishedChange {
        &self.change
    }
}

#[derive(Debug)]
pub enum ApiError {
    /// The draft does not form a valid publication; nothing was recorded.
    InvalidDraft(continuum_kernel::Error),
    /// The key already names a different command. Nothing was published.
    KeyConflict {
        key: IdempotencyKey,
        bound: ChangeId,
        requested: ChangeId,
    },
    /// No change with this ID is stored.
    UnknownChange(ChangeId),
    /// A stored change references a parent or dependency that is no longer stored.
    BrokenReference {
        change: ChangeId,
        missing: ChangeId,
    },
    Store(StoreError),
    Log(LogError),
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDraft(e) => write!(f, "change api: invalid draft: {e}"),
            Self::KeyConflict {
                key,
                bound,
                requested,
            } => write!(
                f,
                "change api: key {key} is bound to {bound}, not {requested}"
            ),
            Self::UnknownChange(id) => write!(f, "change api: unknown change {id}"),
            Self::BrokenReference { change, missing } => {
                write!(f, "change api: {change} references missing {missing}")
            }
            Self::Store(e) => write!(f, "change api: {e}"),
            Self::Log(e) => write!(f, "change api: {e}"),
        }
    }
}

impl std::error::Error for ApiError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidDraft(e) => Some(e),
            Self::Store(e) => Some(e),
            Self::Log(e) => Some(e),
            _ => None,
        }
    }
}

impl From<StoreError> for ApiError {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}
impl From<LogError> for ApiError {
    fn from(e: LogError) -> Self {
        Self::Log(e)
    }
}

/// The Change API over a change store and a command log. Reads never write.
#[derive(Debug)]
pub struct ChangeApi<S, L> {
    store: S,
    log: L,
}

impl<S: ChangeStore, L: CommandLog> ChangeApi<S, L> {
    pub fn new(store: S, log: L) -> Self {
        Self { store, log }
    }

    /// Publish `draft` under `key`. Retrying with the same key and an identical draft
    /// returns the same change; reusing the key for any other draft is `KeyConflict`.
    ///
    /// The key is bound before the store write, so a key never names two changes.
    /// A replay re-runs the idempotent store write, which completes a publication
    /// interrupted after binding or one that failed on a missing reference.
    pub fn publish(
        &self,
        key: &IdempotencyKey,
        draft: &WorkingChange,
    ) -> Result<Receipt, ApiError> {
        let change = draft.publish().map_err(ApiError::InvalidDraft)?;
        let command = match self.log.bind(key, change.id())? {
            Bound::New => Command::Accepted,
            Bound::Existing(bound) if &bound == change.id() => Command::Replayed,
            Bound::Existing(bound) => {
                return Err(ApiError::KeyConflict {
                    key: key.clone(),
                    bound,
                    requested: change.id().clone(),
                });
            }
        };
        let publication = self.store.publish(&change)?;
        Ok(Receipt {
            id: change.id().clone(),
            command,
            publication,
        })
    }

    /// The change `key` was bound to, for reconciling an ambiguous outcome before retry.
    pub fn lookup(&self, key: &IdempotencyKey) -> Result<Option<ChangeId>, ApiError> {
        Ok(self.log.lookup(key)?)
    }

    /// Read the stored change with `id`, its bytes re-verified against the ID.
    pub fn get(&self, id: &ChangeId) -> Result<PublishedChange, ApiError> {
        self.store
            .get(id)?
            .ok_or_else(|| ApiError::UnknownChange(id.clone()))
    }

    /// `get`, then verify that every parent and dependency is stored and verifies.
    pub fn verify(&self, id: &ChangeId) -> Result<Verified, ApiError> {
        let change = self.get(id)?;
        let manifest = change.manifest();
        let references = manifest
            .parents()
            .iter()
            .chain(manifest.dependencies().iter().map(|d| &d.change));
        for reference in references {
            if self.store.get(reference)?.is_none() {
                return Err(ApiError::BrokenReference {
                    change: id.clone(),
                    missing: reference.clone(),
                });
            }
        }
        Ok(Verified { change })
    }
}
