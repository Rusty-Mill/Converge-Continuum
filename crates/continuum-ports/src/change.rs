//! Change API: publish and inspect immutable changes; versioned transaction definitions.

use continuum_kernel::{ChangeId, GitObjectId, PublishedChange, WorkingChange};
use std::collections::BTreeSet;

use crate::{
    AuthContext, ContractVersion, EvidenceRef, ExpectedVersion, IdempotencyKey, PortError,
    RepositoryId, Version, Versioned,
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
/// Most entries in each of a definition's requires, checks, policies and evidence.
pub const MAX_TRANSACTION_ENTRIES: usize = 1024;

name!(
    /// A validation requirement: a check the combined candidate must pass.
    CheckName,
    crate::common::MAX_NAME_BYTES
);
name!(
    /// The integration policy, by name and version, that governs a transaction.
    PolicyRef,
    crate::common::MAX_NAME_BYTES
);

/// A target branch, as a full Git ref name under `refs/`, such as `refs/heads/main`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Branch(String);

impl Branch {
    pub fn new(text: impl Into<String>) -> Result<Self, PortError> {
        let text = text.into();
        crate::common::check_name("Branch", &text, crate::common::MAX_NAME_BYTES)?;
        if !text.starts_with("refs/") || text.len() == "refs/".len() {
            return Err(PortError::Invalid(format!(
                "Branch: {text:?} is not a ref under refs/"
            )));
        }
        Ok(Self(text))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for Branch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// One transaction version: where it integrates, what it integrates, what must
/// hold before it may, and the evidence already gathered.
///
/// The membership is the repository (named by the call), `branch`, `base`, the
/// ordered `changes` and the `requires` set. `evidence` validated exactly this
/// membership: replacing `requires` with a different set drops it, as does
/// building a new definition. Checks and policies are decisions and keep it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransactionDefinition {
    branch: Branch,
    base: GitObjectId,
    changes: Vec<ChangeId>,
    requires: BTreeSet<ChangeId>,
    checks: BTreeSet<CheckName>,
    policies: BTreeSet<PolicyRef>,
    evidence: BTreeSet<EvidenceRef>,
}

fn bounded<T>(what: &str, items: BTreeSet<T>) -> Result<BTreeSet<T>, PortError> {
    if items.len() > MAX_TRANSACTION_ENTRIES {
        return Err(PortError::Invalid(format!(
            "TransactionDefinition: at most {MAX_TRANSACTION_ENTRIES} {what}"
        )));
    }
    Ok(items)
}

impl TransactionDefinition {
    /// `changes` in integration order, each once, onto `base` of `branch`; no
    /// requirements, checks, policies or evidence yet.
    pub fn new(
        branch: Branch,
        base: GitObjectId,
        changes: Vec<ChangeId>,
    ) -> Result<Self, PortError> {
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
        Ok(Self {
            branch,
            base,
            changes,
            requires: BTreeSet::new(),
            checks: BTreeSet::new(),
            policies: BTreeSet::new(),
            evidence: BTreeSet::new(),
        })
    }

    /// Published changes this transaction depends on but does not carry; none
    /// may be a member. A different set is a different membership: evidence is dropped.
    pub fn with_requires(
        mut self,
        requires: impl IntoIterator<Item = ChangeId>,
    ) -> Result<Self, PortError> {
        let requires = bounded("requires", requires.into_iter().collect())?;
        if let Some(id) = self.changes.iter().find(|id| requires.contains(*id)) {
            return Err(PortError::Invalid(format!(
                "TransactionDefinition: {id} is both member and required"
            )));
        }
        if requires != self.requires {
            self.evidence.clear();
        }
        Ok(Self { requires, ..self })
    }

    pub fn with_checks(
        self,
        checks: impl IntoIterator<Item = CheckName>,
    ) -> Result<Self, PortError> {
        let checks = bounded("checks", checks.into_iter().collect())?;
        Ok(Self { checks, ..self })
    }

    pub fn with_policies(
        self,
        policies: impl IntoIterator<Item = PolicyRef>,
    ) -> Result<Self, PortError> {
        let policies = bounded("policies", policies.into_iter().collect())?;
        Ok(Self { policies, ..self })
    }

    /// Evidence that validated exactly this definition's membership. The binding
    /// is the caller's statement; an implementation refuses evidence it knows
    /// validated another membership.
    pub fn with_evidence(
        self,
        evidence: impl IntoIterator<Item = EvidenceRef>,
    ) -> Result<Self, PortError> {
        let evidence = bounded("evidence", evidence.into_iter().collect())?;
        Ok(Self { evidence, ..self })
    }

    pub fn branch(&self) -> &Branch {
        &self.branch
    }
    /// The authoritative revision this version was defined against.
    pub fn base(&self) -> &GitObjectId {
        &self.base
    }
    /// Member changes in integration order.
    pub fn changes(&self) -> &[ChangeId] {
        &self.changes
    }
    pub fn requires(&self) -> &BTreeSet<ChangeId> {
        &self.requires
    }
    pub fn checks(&self) -> &BTreeSet<CheckName> {
        &self.checks
    }
    pub fn policies(&self) -> &BTreeSet<PolicyRef> {
        &self.policies
    }
    pub fn evidence(&self) -> &BTreeSet<EvidenceRef> {
        &self.evidence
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
    /// if newer versions exist), then `expected`. An implementation may then refuse
    /// a definition whose changes the caller cannot read (`NotFound`) or that are
    /// not in `repository` (`Invalid`); a refusal records nothing and binds no key.
    /// Beyond that, change membership is assessed by integration readiness.
    fn define(
        &self,
        auth: &AuthContext,
        key: &IdempotencyKey,
        repository: &RepositoryId,
        id: &TransactionId,
        definition: &TransactionDefinition,
        expected: ExpectedVersion,
    ) -> Result<Defined, PortError>;

    /// The latest version, exactly as defined: no field is dropped. Needs
    /// `ReadChanges`; unknown is `NotFound`.
    fn transaction(
        &self,
        auth: &AuthContext,
        repository: &RepositoryId,
        id: &TransactionId,
    ) -> Result<Versioned<TransactionDefinition>, PortError>;
}
