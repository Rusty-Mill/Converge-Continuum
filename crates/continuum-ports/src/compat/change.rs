use continuum_kernel::{
    Annotations, ChangeId, FileMode, FileState, GitBase, GitObjectId, GitPath, Modification,
    Provenance, PublishedChange, WorkingChange,
};

use super::{
    Checked, caller, conflict, contract, ensure, fails, forbidden, key, not_found, ok, outsider,
    violation,
};
use crate::{
    Branch, ChangePort, CheckName, Defined, EvidenceRef, ExpectedVersion, Permission, PolicyRef,
    PortError, RepositoryId, TransactionDefinition, TransactionId, TransactionPort, Version,
};

/// A valid draft in `repository`; distinct seeds give distinct content.
fn draft(repository: &RepositoryId, seed: u8) -> Checked<WorkingChange> {
    let path = GitPath::new(*b"src/lib.rs").map_err(|e| violation("suite.draft", e.to_string()))?;
    Ok(WorkingChange {
        base: GitBase {
            repository: repository.as_str().into(),
            revision: GitObjectId::Sha1([0x11; 20]),
            tree: GitObjectId::Sha1([0x22; 20]),
        },
        modifications: vec![Modification {
            path,
            before: None,
            after: Some(FileState {
                mode: FileMode::Regular,
                object: GitObjectId::Sha1([seed; 20]),
            }),
        }],
        parents: vec![],
        dependencies: vec![],
        provenance: Provenance {
            actor: "agent:compat".into(),
            work_items: vec!["mill:913".into()],
        },
        annotations: Annotations::default(),
    })
}

fn published(draft: &WorkingChange) -> Checked<PublishedChange> {
    draft
        .publish()
        .map_err(|e| violation("suite.draft", e.to_string()))
}

/// The Change port contract, exercised in `repository`.
pub fn change_port(port: &dyn ChangePort, repository: &RepositoryId) -> Checked {
    contract("change.contract", port.contract())?;
    let writer = caller(
        "compat:writer",
        repository,
        &[Permission::PublishChanges, Permission::ReadChanges],
    )?;
    let rival = caller(
        "compat:rival",
        repository,
        &[Permission::PublishChanges, Permission::ReadChanges],
    )?;
    let reader = caller("compat:reader", repository, &[Permission::ReadChanges])?;
    let outsider = outsider(repository)?;
    let first = draft(repository, 1)?;
    let second = draft(repository, 2)?;
    let third = draft(repository, 3)?;
    let (first_id, second_id) = (
        published(&first)?.id().clone(),
        published(&second)?.id().clone(),
    );

    fails(
        "change.publish.forbidden",
        port.publish(&reader, &key("p-forbidden")?, &first),
        forbidden,
    )?;
    fails(
        "change.publish.forbidden.no-effect",
        port.change(&reader, &first_id),
        not_found,
    )?;

    let mut invalid = draft(repository, 4)?;
    invalid.base.revision = GitObjectId::Sha256([0x11; 32]);
    let k1 = key("p-1")?;
    fails(
        "change.publish.invalid",
        port.publish(&writer, &k1, &invalid),
        |e| matches!(e, PortError::Invalid(_)),
    )?;

    let accepted = ok("change.publish", port.publish(&writer, &k1, &first))?;
    ensure(
        "change.publish.invalid.binds-no-key",
        !accepted.replayed,
        || "a key used only by an invalid draft must stay unbound".into(),
    )?;
    ensure(
        "change.publish.identity",
        accepted.change == first_id,
        || {
            format!(
                "published as {}, content identity is {first_id}",
                accepted.change
            )
        },
    )?;
    let replay = ok("change.publish.replay", port.publish(&writer, &k1, &first))?;
    ensure(
        "change.publish.replay",
        replay.replayed && replay.change == first_id,
        || format!("replay returned {replay:?}"),
    )?;
    fails(
        "change.publish.key-conflict",
        port.publish(&writer, &k1, &second),
        conflict,
    )?;
    fails(
        "change.publish.key-conflict.no-effect",
        port.change(&reader, &second_id),
        not_found,
    )?;

    let theirs = ok(
        "change.publish.key-per-principal",
        port.publish(&rival, &k1, &second),
    )?;
    ensure(
        "change.publish.key-per-principal",
        !theirs.replayed && theirs.change == second_id,
        || format!("another principal's key must be independent, got {theirs:?}"),
    )?;
    let same_content = ok(
        "change.publish.content",
        port.publish(&writer, &key("p-2")?, &first),
    )?;
    ensure(
        "change.publish.content",
        !same_content.replayed && same_content.change == first_id,
        || format!("same content under a new key must keep its identity, got {same_content:?}"),
    )?;

    let read = ok("change.read", port.change(&reader, &first_id))?;
    ensure("change.read", read == published(&first)?, || {
        "read differs from what was published".into()
    })?;
    fails(
        "change.read.hidden",
        port.change(&outsider, &first_id),
        not_found,
    )?;
    fails(
        "change.read.unknown",
        port.change(&reader, published(&third)?.id()),
        not_found,
    )
}

/// What the Transaction suite needs from the port's world before it starts.
#[derive(Clone, Debug)]
pub struct TransactionFixture {
    pub repository: RepositoryId,
    /// Four distinct changes published in `repository`, readable by any holder
    /// of `ReadChanges` there. Ports that do not check membership may use any.
    pub changes: [ChangeId; 4],
}

/// The Transaction port contract, exercised in `fixture.repository`.
pub fn transaction_port(port: &dyn TransactionPort, fixture: &TransactionFixture) -> Checked {
    let repository = &fixture.repository;
    let [a, b, c, d] = &fixture.changes;
    contract("transaction.contract", port.contract())?;
    let definer = caller(
        "compat:definer",
        repository,
        &[Permission::DefineTransactions, Permission::ReadChanges],
    )?;
    let reader = caller("compat:reader", repository, &[Permission::ReadChanges])?;
    let outsider = outsider(repository)?;
    let id = TransactionId::new("compat-transaction")
        .map_err(|e| violation("suite.id", e.to_string()))?;
    let one = definition(&[a], &[], &[], &[], &[])?;
    // Every field set, so a read that drops one is caught.
    let two = definition(
        &[b, a],
        &[d],
        &["test", "clippy"],
        &["policy:compat@1"],
        &[7, 3],
    )?;
    let three = definition(&[c], &[], &[], &[], &[])?;
    let v1 = Version::FIRST;
    let v2 = v1
        .next()
        .ok_or_else(|| violation("suite.version", "no v2".into()))?;
    let absent = ExpectedVersion::Absent;

    fails(
        "transaction.define.forbidden",
        port.define(&reader, &key("t-0")?, repository, &id, &one, absent),
        forbidden,
    )?;
    fails(
        "transaction.read.unknown",
        port.transaction(&reader, repository, &id),
        not_found,
    )?;

    let k1 = key("t-1")?;
    let first = ok(
        "transaction.define",
        port.define(&definer, &k1, repository, &id, &one, absent),
    )?;
    ensure(
        "transaction.define.first",
        first
            == Defined {
                version: v1,
                replayed: false,
            },
        || format!("first define returned {first:?}"),
    )?;
    let replay = ok(
        "transaction.define.replay",
        port.define(&definer, &k1, repository, &id, &one, absent),
    )?;
    ensure(
        "transaction.define.replay",
        replay
            == Defined {
                version: v1,
                replayed: true,
            },
        || format!("replay returned {replay:?}"),
    )?;
    fails(
        "transaction.define.key-conflict",
        port.define(&definer, &k1, repository, &id, &two, absent),
        conflict,
    )?;
    fails(
        "transaction.define.expected-absent",
        port.define(&definer, &key("t-2")?, repository, &id, &two, absent),
        |e| {
            *e == PortError::VersionConflict {
                expected: absent,
                actual: Some(v1),
            }
        },
    )?;

    let k3 = key("t-3")?;
    let second = ok(
        "transaction.define.next",
        port.define(
            &definer,
            &k3,
            repository,
            &id,
            &two,
            ExpectedVersion::Exactly(v1),
        ),
    )?;
    ensure(
        "transaction.define.next",
        second
            == Defined {
                version: v2,
                replayed: false,
            },
        || format!("second define returned {second:?}"),
    )?;
    fails(
        "transaction.define.stale",
        port.define(
            &definer,
            &key("t-4")?,
            repository,
            &id,
            &three,
            ExpectedVersion::Exactly(v1),
        ),
        |e| {
            *e == PortError::VersionConflict {
                expected: ExpectedVersion::Exactly(v1),
                actual: Some(v2),
            }
        },
    )?;
    let late = ok(
        "transaction.define.replay-after-move",
        port.define(&definer, &k1, repository, &id, &one, absent),
    )?;
    ensure(
        "transaction.define.replay-after-move",
        late == Defined {
            version: v1,
            replayed: true,
        },
        || format!("a replay must return its first result, got {late:?}"),
    )?;

    let latest = ok(
        "transaction.read",
        port.transaction(&reader, repository, &id),
    )?;
    ensure(
        "transaction.read",
        latest.version == v2 && latest.value == two,
        || format!("latest is {latest:?}"),
    )?;
    fails(
        "transaction.read.forbidden",
        port.transaction(&outsider, repository, &id),
        forbidden,
    )
}

fn definition(
    changes: &[&ChangeId],
    requires: &[&ChangeId],
    checks: &[&str],
    policies: &[&str],
    evidence: &[u8],
) -> Checked<TransactionDefinition> {
    let invalid = |e: PortError| violation("suite.definition", e.to_string());
    let branch = Branch::new("refs/heads/main").map_err(invalid)?;
    let checks = checks
        .iter()
        .map(|c| CheckName::new(*c))
        .collect::<Result<Vec<_>, _>>()
        .map_err(invalid)?;
    let policies = policies
        .iter()
        .map(|p| PolicyRef::new(*p))
        .collect::<Result<Vec<_>, _>>()
        .map_err(invalid)?;
    TransactionDefinition::new(
        branch,
        GitObjectId::Sha1([0x11; 20]),
        changes.iter().map(|id| (*id).clone()).collect(),
    )
    .and_then(|d| d.with_requires(requires.iter().map(|id| (*id).clone())))
    .and_then(|d| d.with_checks(checks))
    .and_then(|d| d.with_policies(policies))
    .and_then(|d| d.with_evidence(evidence.iter().map(|s| EvidenceRef([*s; 32]))))
    .map_err(invalid)
}
