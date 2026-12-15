//! Change API: publish and inspect immutable changes; versioned transaction definitions.

use continuum_kernel::{ChangeId, PublishedChange, WorkingChange};
use std::collections::BTreeSet;

use crate::{
    AuthContext, ContractVersion, ExpectedVersion, IdempotencyKey, PortError, RepositoryId,
    Version, Versioned,
};

name!(
    /// Caller-chosen name of a transaction definition within one repository.
    TransactionId,
    crate::common::MAX_NAME_BYTES
);

/// A successful publish. The change is durable under `change` in every case.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Publication {
    /// The content-derived identity: the same content always has the same ID.
    pub change: ChangeId,
    /// `true` when this call retried an earlier command with the same key.
    pub replayed: bool,
}

/// Publish and read immutable changes. There is no update or delete.
pub trait ChangePort {
    fn contract(&self) -> ContractVersion;

    /// Publish `draft` under `key`. Needs `PublishChanges` on `draft.base.repository`.
    ///
    /// The same key and content replays the first result. The same key with other
    /// content is `IdempotencyConflict` and publishes nothing. An `Invalid` draft binds no key.
    fn publish(
        &self,
        auth: &AuthContext,
        key: &IdempotencyKey,
        draft: &WorkingChange,
    ) -> Result<Publication, PortError>;

    /// The verified change. Needs `ReadChanges` on its repository; without it, or
    /// when absent, `NotFound`.
    fn change(&self, auth: &AuthContext, id: &ChangeId) -> Result<PublishedChange, PortError>;
}

/// Longest accepted transaction definition.
pub const MAX_TRANSACTION_CHANGES: usize = 4096;

/// The changes one transaction version integrates, in order, each once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransactionDefinition {
    changes: Vec<ChangeId>,
}

impl TransactionDefinition {
    pub fn new(changes: Vec<ChangeId>) -> Result<Self, PortError> {
        if changes.is_empty() || changes.len() > MAX_TRANSACTION_CHANGES {
            return Err(PortError::Invalid(format!(
                "TransactionDefinition: 1 to {MAX_TRANSACTION_CHANGES} changes"
            )));
        }
        let unique: BTreeSet<&ChangeId> = changes.iter().collect();
        if unique.len() != changes.len() {
            return Err(PortError::Invalid(
                "TransactionDefinition: duplicate change".into(),
            ));
        }
        Ok(Self { changes })
    }
    pub fn changes(&self) -> &[ChangeId] {
        &self.changes
    }
}

/// A successful define: the version it produced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Defined {
    pub version: Version,
    pub replayed: bool,
}

/// Versioned transaction definitions. Each version is immutable; a new definition
/// is a new version, written only over the version the caller expected.
pub trait TransactionPort {
    fn contract(&self) -> ContractVersion;

    /// Write `definition` as the next version of `id`. Needs `DefineTransactions`.
    ///
    /// Checked in order: authorization, key (a replay returns the first result even
    /// if newer versions exist), then `expected`. Change membership is not checked
    /// here; integration readiness assesses it.
    fn define(
        &self,
        auth: &AuthContext,
        key: &IdempotencyKey,
        repository: &RepositoryId,
        id: &TransactionId,
        definition: &TransactionDefinition,
        expected: ExpectedVersion,
    ) -> Result<Defined, PortError>;

    /// The latest version. Needs `ReadChanges`; unknown is `NotFound`.
    fn transaction(
        &self,
        auth: &AuthContext,
        repository: &RepositoryId,
        id: &TransactionId,
    ) -> Result<Versioned<TransactionDefinition>, PortError>;
}
