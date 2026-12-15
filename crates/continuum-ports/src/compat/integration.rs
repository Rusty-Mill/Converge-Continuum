use continuum_kernel::GitObjectId;

use super::{Checked, caller, conflict, contract, ensure, fails, forbidden, key, ok, outsider};
use crate::{GroupDefinition, IntegrationPort, Permission, PortError, Readiness, RepositoryId};

/// What the suite needs to know about the port's state before it starts.
#[derive(Clone, Debug)]
pub struct IntegrationFixture {
    pub repository: RepositoryId,
    /// A group the port assesses as ready.
    pub ready: GroupDefinition,
    /// A group the port assesses as blocked.
    pub blocked: GroupDefinition,
    /// The repository's current authoritative revision.
    pub target: GitObjectId,
    /// Any other revision.
    pub stale: GitObjectId,
}

/// The Integration port contract. Promotes `fixture.ready` once.
pub fn integration_port(port: &dyn IntegrationPort, fixture: &IntegrationFixture) -> Checked {
    contract("integration.contract", port.contract())?;
    let IntegrationFixture {
        repository,
        ready,
        blocked,
        target,
        stale,
    } = fixture;
    let assessor = caller(
        "compat:assessor",
        repository,
        &[Permission::AssessIntegration],
    )?;
    let promoter = caller("compat:promoter", repository, &[Permission::Promote])?;

    fails(
        "integration.assess.forbidden",
        port.assess(&promoter, repository, ready),
        forbidden,
    )?;
    fails(
        "integration.assess.outsider",
        port.assess(&outsider(repository)?, repository, ready),
        forbidden,
    )?;
    let assessed = ok(
        "integration.assess",
        port.assess(&assessor, repository, ready),
    )?;
    ensure(
        "integration.assess.ready",
        assessed.value == Readiness::Ready,
        || format!("ready group assessed {:?}", assessed.value),
    )?;
    ensure(
        "integration.assess.revision",
        assessed.revision.repository == *repository && assessed.revision.revision == *target,
        || format!("assessment speaks for {:?}", assessed.revision),
    )?;
    contract("integration.assess.contract", assessed.contract)?;
    let held = ok(
        "integration.assess.blocked",
        port.assess(&assessor, repository, blocked),
    )?;
    ensure(
        "integration.assess.blocked",
        matches!(&held.value, Readiness::Blocked(r) if !r.is_empty()),
        || format!("blocked group assessed {:?}", held.value),
    )?;

    fails(
        "integration.promote.readiness-is-not-authority",
        port.promote(&assessor, &key("i-0")?, repository, ready, target),
        forbidden,
    )?;
    fails(
        "integration.promote.not-ready",
        port.promote(&promoter, &key("i-1")?, repository, blocked, target),
        |e| matches!(e, PortError::NotReady(r) if !r.is_empty()),
    )?;
    fails(
        "integration.promote.stale",
        port.promote(&promoter, &key("i-2")?, repository, ready, stale),
        |e| {
            *e == PortError::StaleRevision {
                expected: stale.clone(),
                actual: target.clone(),
            }
        },
    )?;

    let k3 = key("i-3")?;
    let promoted = ok(
        "integration.promote",
        port.promote(&promoter, &k3, repository, ready, target),
    )?;
    ensure(
        "integration.promote.first",
        !promoted.replayed && promoted.revision != *target,
        || format!("promotion returned {promoted:?}"),
    )?;
    let replay = ok(
        "integration.promote.replay",
        port.promote(&promoter, &k3, repository, ready, target),
    )?;
    ensure(
        "integration.promote.replay",
        replay.replayed && replay.revision == promoted.revision,
        || format!("replay returned {replay:?}"),
    )?;
    fails(
        "integration.promote.key-conflict",
        port.promote(&promoter, &k3, repository, blocked, target),
        conflict,
    )?;
    fails(
        "integration.promote.moved",
        port.promote(&promoter, &key("i-4")?, repository, ready, target),
        |e| {
            *e == PortError::StaleRevision {
                expected: target.clone(),
                actual: promoted.revision.clone(),
            }
        },
    )
}
