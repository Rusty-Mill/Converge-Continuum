//! Integration API: readiness of integration groups and authorized promotion.

use continuum_kernel::GitObjectId;
use std::collections::BTreeSet;

use crate::{
    Answer, AuthContext, ContractVersion, IdempotencyKey, PortError, RepositoryId, TransactionId,
    Version,
};

/// Longest accepted group.
pub const MAX_GROUP_MEMBERS: usize = 256;

/// The exact transaction versions one integration group promotes together.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupDefinition {
    members: Vec<(TransactionId, Version)>,
}

impl GroupDefinition {
    pub fn new(members: Vec<(TransactionId, Version)>) -> Result<Self, PortError> {
        if members.is_empty() || members.len() > MAX_GROUP_MEMBERS {
            return Err(PortError::Invalid(format!(
                "GroupDefinition: 1 to {MAX_GROUP_MEMBERS} members"
            )));
        }
        let unique: BTreeSet<&TransactionId> = members.iter().map(|(id, _)| id).collect();
        if unique.len() != members.len() {
            return Err(PortError::Invalid(
                "GroupDefinition: transaction listed twice".into(),
            ));
        }
        Ok(Self { members })
    }
    pub fn members(&self) -> &[(TransactionId, Version)] {
        &self.members
    }
}

/// Technical readiness only; it grants no authority to promote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Readiness {
    Ready,
    /// Non-empty reasons.
    Blocked(Vec<String>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Promotion {
    /// The authoritative revision the promotion produced.
    pub revision: GitObjectId,
    pub replayed: bool,
}

pub trait IntegrationPort {
    fn contract(&self) -> ContractVersion;

    /// Readiness of `group` against the repository's current authoritative revision,
    /// which the answer names. Needs `AssessIntegration`.
    fn assess(
        &self,
        auth: &AuthContext,
        repository: &RepositoryId,
        group: &GroupDefinition,
    ) -> Result<Answer<Readiness>, PortError>;

    /// Promote `group` over `expected_target`. Needs `Promote`.
    ///
    /// Checked in order: authorization, key (a replay returns the first result even
    /// though the target has since moved), staleness (`StaleRevision`), then
    /// readiness (`NotReady`). A failure leaves the repository unchanged.
    fn promote(
        &self,
        auth: &AuthContext,
        key: &IdempotencyKey,
        repository: &RepositoryId,
        group: &GroupDefinition,
        expected_target: &GitObjectId,
    ) -> Result<Promotion, PortError>;
}
