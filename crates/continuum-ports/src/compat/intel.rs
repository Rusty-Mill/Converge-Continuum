use super::{Checked, caller, contract, ensure, fails, forbidden, ok, outsider};
use crate::{IntelQuery, IntelligencePort, Permission, RepositoryId};

/// The Intelligence port contract: `query` must be answerable in `repository`.
pub fn intelligence_port(
    port: &dyn IntelligencePort,
    repository: &RepositoryId,
    query: &IntelQuery,
) -> Checked {
    contract("intel.contract", port.contract())?;
    let reader = caller(
        "compat:analyst",
        repository,
        &[Permission::ReadIntelligence],
    )?;
    let lacking = caller("compat:reader", repository, &[Permission::ReadChanges])?;

    fails(
        "intel.query.forbidden",
        port.query(&lacking, repository, query),
        forbidden,
    )?;
    fails(
        "intel.query.outsider",
        port.query(&outsider(repository)?, repository, query),
        forbidden,
    )?;

    let answer = ok("intel.query", port.query(&reader, repository, query))?;
    ensure(
        "intel.answer.revision",
        answer.revision.repository == *repository,
        || {
            format!(
                "answer speaks for {}, asked about {repository}",
                answer.revision.repository
            )
        },
    )?;
    contract("intel.answer.contract", answer.contract)?;
    let again = ok("intel.query.repeat", port.query(&reader, repository, query))?;
    ensure("intel.query.repeat", again == answer, || {
        "a repeated read-only query changed its answer".into()
    })
}
