//! The Change API behind the `continuum_ports::ChangePort` contract.
//!
//! Adds what the in-process API leaves to its caller: authorization against an
//! `AuthContext`, keys scoped per principal, and the shared `PortError`.

use continuum_kernel::{ChangeId, PublishedChange, WorkingChange};
use continuum_ports::{
    Applied, AuthContext, CONTRACT, ChangePort, ContractVersion, Permission, PortError,
    Publication, RepositoryId, Subject,
};
use continuum_store::{ChangeStore, StoreError};
use sha2::{Digest, Sha256};
use std::fmt::Write;

use crate::{ApiError, ChangeApi, Command, CommandLog, IdempotencyKey};

const PORT_KEY_DOMAIN: &[u8] = b"converge.continuum/port-publish-key\0";

/// The command-log key for a port key: SHA-256 of the principal and key, so two
/// principals using the same key never share a binding. 67 visible ASCII bytes.
pub fn port_key(
    auth: &AuthContext,
    key: &continuum_ports::IdempotencyKey,
) -> Result<IdempotencyKey, PortError> {
    let mut hash = Sha256::new();
    hash.update(PORT_KEY_DOMAIN);
    hash.update(auth.principal().as_str().as_bytes());
    hash.update([0]);
    hash.update(key.as_str().as_bytes());
    let mut text = String::from("p1:");
    for byte in hash.finalize() {
        write!(text, "{byte:02x}").map_err(|e| unavailable(Applied::No, e.to_string()))?;
    }
    IdempotencyKey::new(text).map_err(|e| unavailable(Applied::No, e.to_string()))
}

fn unavailable(applied: Applied, detail: String) -> PortError {
    PortError::Unavailable { applied, detail }
}

/// Map a publish failure. Storage and log failures may have bound the key or
/// stored the change, so their outcome is unknown.
fn publish_error(error: ApiError, key: &continuum_ports::IdempotencyKey) -> PortError {
    match error {
        ApiError::InvalidDraft(e) => PortError::Invalid(e.to_string()),
        ApiError::KeyConflict { .. } => PortError::IdempotencyConflict(key.clone()),
        ApiError::Store(StoreError::MissingReference { missing, .. }) => {
            PortError::NotFound(Subject::Change(missing))
        }
        ApiError::UnknownChange(id) => PortError::NotFound(Subject::Change(id)),
        other => unavailable(Applied::Unknown, other.to_string()),
    }
}

impl<S: ChangeStore, L: CommandLog> ChangePort for ChangeApi<S, L> {
    fn contract(&self) -> ContractVersion {
        CONTRACT
    }

    fn publish(
        &self,
        auth: &AuthContext,
        key: &continuum_ports::IdempotencyKey,
        draft: &WorkingChange,
    ) -> Result<Publication, PortError> {
        let repository = RepositoryId::new(draft.base.repository.clone())?;
        auth.require(Permission::PublishChanges, &repository)?;
        let receipt = ChangeApi::publish(self, &port_key(auth, key)?, draft)
            .map_err(|e| publish_error(e, key))?;
        Ok(Publication {
            change: receipt.id,
            replayed: receipt.command == Command::Replayed,
        })
    }

    fn change(&self, auth: &AuthContext, id: &ChangeId) -> Result<PublishedChange, PortError> {
        // Fail closed: until the change's repository is known and granted, every
        // outcome (absent, unreadable, corrupt, unrepresentable repository) is the
        // same `NotFound`, so no diagnostic leaks across repositories. Operators
        // find damaged objects with `ChangeApi::verify` and `LocalChangeStore::scan`.
        let hidden = || PortError::NotFound(Subject::Change(id.clone()));
        let change = self.get(id).map_err(|_| hidden())?;
        let repository =
            RepositoryId::new(change.manifest().base().repository.clone()).map_err(|_| hidden())?;
        if !auth.allows(Permission::ReadChanges, &repository) {
            return Err(hidden());
        }
        Ok(change)
    }
}
