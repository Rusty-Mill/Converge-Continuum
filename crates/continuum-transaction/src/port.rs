//! [`TransactionPort`] for [`Transactions`]: the port's definition is the
//! manifest with its repository named by the call, so nothing is lost either way.

use continuum_ports::{
    Applied, AuthContext, CONTRACT, ChangePort, ContractVersion, Defined, ExpectedVersion,
    IdempotencyKey, PortError, RepositoryId, TransactionDefinition, TransactionId, TransactionPort,
    Versioned,
};

use crate::{Evidence, Manifest, ManifestError, Membership, Target, Transactions};

impl Manifest {
    /// The manifest `definition` describes in `repository`. Its evidence is bound
    /// to the definition's own membership, as the port states.
    pub fn from_definition(
        repository: &RepositoryId,
        definition: &TransactionDefinition,
    ) -> Result<Self, ManifestError> {
        let target = Target {
            repository: repository.clone(),
            branch: definition.branch().clone(),
            base: definition.base().clone(),
        };
        let membership = Membership::new(
            target,
            definition.changes().to_vec(),
            definition.requires().iter().cloned(),
        )?;
        let bound = membership.digest();
        let manifest = Manifest::new(
            membership,
            definition.checks().iter().cloned(),
            definition.policies().iter().cloned(),
        )?;
        definition
            .evidence()
            .iter()
            .try_fold(manifest, |m, &evidence| {
                m.with_evidence(Evidence {
                    evidence,
                    membership: bound,
                })
            })
    }

    /// This manifest as a port definition; its repository is `self.target().repository`.
    pub fn definition(&self) -> Result<TransactionDefinition, PortError> {
        let target = self.target();
        TransactionDefinition::new(
            target.branch.clone(),
            target.base.clone(),
            self.membership().changes().to_vec(),
        )?
        .with_requires(self.membership().requires().iter().cloned())?
        .with_checks(self.checks().iter().cloned())?
        .with_policies(self.policies().iter().cloned())?
        .with_evidence(self.evidence().map(|e| e.evidence))
    }
}

impl<C: ChangePort> TransactionPort for Transactions<C> {
    fn contract(&self) -> ContractVersion {
        CONTRACT
    }

    /// Authorization comes first, as the port requires; a definition the
    /// manifest rules refuse is then `Invalid` and binds no key.
    fn define(
        &self,
        auth: &AuthContext,
        key: &IdempotencyKey,
        repository: &RepositoryId,
        id: &TransactionId,
        definition: &TransactionDefinition,
        expected: ExpectedVersion,
    ) -> Result<Defined, PortError> {
        auth.require(continuum_ports::Permission::DefineTransactions, repository)?;
        let manifest = Manifest::from_definition(repository, definition)
            .map_err(|e| PortError::Invalid(e.to_string()))?;
        let defined = Transactions::define(self, auth, key, id, &manifest, expected)?;
        Ok(Defined {
            version: defined.version,
            replayed: defined.replayed,
        })
    }

    fn transaction(
        &self,
        auth: &AuthContext,
        repository: &RepositoryId,
        id: &TransactionId,
    ) -> Result<Versioned<TransactionDefinition>, PortError> {
        let latest = self.latest(auth, repository, id)?;
        // Port and manifest share every bound, so a stored manifest always converts.
        let value = latest
            .manifest
            .definition()
            .map_err(|e| PortError::Unavailable {
                applied: Applied::No,
                detail: format!("stored manifest does not fit the port: {e}"),
            })?;
        Ok(Versioned {
            version: latest.version,
            value,
        })
    }
}
