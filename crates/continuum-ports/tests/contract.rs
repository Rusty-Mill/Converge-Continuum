//! Unit rules of the shared vocabulary.

use continuum_kernel::{ChangeId, GitObjectId, HASH_SHA256, SCHEMA_VERSION};
use continuum_ports::*;

fn repo(name: &str) -> RepositoryId {
    RepositoryId::new(name).expect("repository")
}

#[test]
fn contract_versions_are_compatible_within_a_major() {
    let v = |major, minor| ContractVersion { major, minor };
    assert!(v(1, 2).satisfies(v(1, 0)));
    assert!(v(1, 0).satisfies(v(1, 0)));
    assert!(!v(1, 0).satisfies(v(1, 1)));
    assert!(!v(2, 0).satisfies(v(1, 0)));
    assert_eq!(CONTRACT, v(2, 0), "2.0 widened TransactionDefinition");
    assert_eq!(
        v(1, 0).require(CONTRACT),
        Err(PortError::Unsupported(v(1, 0)))
    );
}

#[test]
fn grants_are_exact_per_permission_and_repository() {
    let auth = AuthContext::new(
        Principal::new("agent:a").expect("principal"),
        [
            (Permission::ReadChanges, repo("r1")),
            (Permission::ReadChanges, repo("r2")),
            (Permission::Promote, repo("r1")),
        ],
    );
    assert!(auth.allows(Permission::Promote, &repo("r1")));
    assert!(!auth.allows(Permission::Promote, &repo("r2")));
    assert!(!auth.allows(Permission::AssessIntegration, &repo("r1")));
    assert_eq!(
        auth.require(Permission::PublishChanges, &repo("r1")),
        Err(PortError::Forbidden {
            permission: Permission::PublishChanges,
            repository: repo("r1")
        })
    );
    let scope: Vec<&str> = auth
        .repositories(Permission::ReadChanges)
        .map(RepositoryId::as_str)
        .collect();
    assert_eq!(scope, ["r1", "r2"]);
    let empty = AuthContext::new(Principal::new("nobody").expect("principal"), []);
    assert!(empty.require(Permission::ReadEvents, &repo("r1")).is_err());
}

#[test]
fn names_reject_empty_oversized_and_control_text() {
    assert!(RepositoryId::new("").is_err());
    assert!(RepositoryId::new("a".repeat(257)).is_err());
    assert!(RepositoryId::new("a".repeat(256)).is_ok());
    assert!(Principal::new("bad\nname").is_err());
    assert!(StreamName::new("ünïcode ok").is_ok());
}

#[test]
fn idempotency_keys_match_the_change_api_rules() {
    assert!(IdempotencyKey::new("").is_err());
    assert!(IdempotencyKey::new("has space").is_err());
    assert!(IdempotencyKey::new("é").is_err());
    assert!(IdempotencyKey::new("k".repeat(MAX_KEY_BYTES)).is_ok());
    assert!(IdempotencyKey::new("k".repeat(MAX_KEY_BYTES + 1)).is_err());
}

#[test]
fn expected_versions_never_accept_a_mismatch() {
    let v1 = Version::FIRST;
    let v2 = v1.next().expect("v2");
    assert_eq!(ExpectedVersion::Absent.check(None), Ok(()));
    assert_eq!(ExpectedVersion::Exactly(v1).check(Some(v1)), Ok(()));
    assert_eq!(
        ExpectedVersion::Absent.check(Some(v1)),
        Err(PortError::VersionConflict {
            expected: ExpectedVersion::Absent,
            actual: Some(v1)
        })
    );
    assert!(ExpectedVersion::Exactly(v1).check(Some(v2)).is_err());
    assert!(ExpectedVersion::Exactly(v1).check(None).is_err());
    assert_eq!(ExpectedVersion::Absent.successor(), Ok(v1));
    assert_eq!(ExpectedVersion::Exactly(v1).successor(), Ok(v2));
    let last = Version::new(u64::MAX).expect("max");
    assert!(ExpectedVersion::Exactly(last).successor().is_err());
    assert_eq!(Version::new(0), None);
}

#[test]
fn definitions_are_non_empty_sets() {
    let id = |s| ChangeId::from_parts(SCHEMA_VERSION, HASH_SHA256, [s; 32]).expect("id");
    let main = || Branch::new("refs/heads/main").expect("branch");
    let base = GitObjectId::Sha1([0x11; 20]);
    let def = |changes| TransactionDefinition::new(main(), base.clone(), changes);
    assert!(def(vec![]).is_err());
    assert!(def(vec![id(1), id(1)]).is_err());
    assert_eq!(
        def(vec![id(2), id(1)]).expect("ok").changes(),
        [id(2), id(1)]
    );
    assert!(
        def(vec![id(1)])
            .expect("ok")
            .with_requires([id(1)])
            .is_err(),
        "a member cannot also be required"
    );
    let proven = def(vec![id(1)])
        .and_then(|d| d.with_requires([id(2)]))
        .and_then(|d| d.with_evidence([EvidenceRef([9; 32])]))
        .expect("ok");
    let decided = proven
        .clone()
        .with_checks([CheckName::new("test").expect("check")])
        .expect("ok");
    assert_eq!(decided.evidence().len(), 1, "a decision keeps evidence");
    let same = proven.clone().with_requires([id(2)]).expect("ok");
    assert_eq!(
        same.evidence().len(),
        1,
        "the same membership keeps evidence"
    );
    let moved = proven.with_requires([id(3)]).expect("ok");
    assert!(
        moved.evidence().is_empty(),
        "a new membership drops evidence"
    );
    assert!(Branch::new("main").is_err());
    assert!(Branch::new("refs/").is_err());
    assert!(CheckName::new("").is_err());
    assert!(PolicyRef::new("a\nb").is_err());
    let t = |s: &str| TransactionId::new(s).expect("id");
    assert!(GroupDefinition::new(vec![]).is_err());
    assert!(
        GroupDefinition::new(vec![
            (t("a"), Version::FIRST),
            (t("a"), Version::FIRST.next().expect("v2"))
        ])
        .is_err()
    );
    assert!(Limits::new(0, 1).is_err());
    assert!(
        Event::new(
            EventKind::new("k").expect("kind"),
            1,
            vec![0; MAX_PAYLOAD + 1]
        )
        .is_err()
    );
}
