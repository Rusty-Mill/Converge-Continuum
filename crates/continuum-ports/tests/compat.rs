//! The compatibility suite against the in-memory reference implementations, and
//! proof that it catches implementations that break the contract.

mod support {
    pub mod mock;
}

use continuum_kernel::{ChangeId, GitObjectId, HASH_SHA256, SCHEMA_VERSION};
use continuum_ports::compat::{self, IntegrationFixture, TransactionFixture};
use continuum_ports::*;
use support::mock::*;

fn repo() -> RepositoryId {
    RepositoryId::new("repo:compat").expect("repository")
}

fn change(seed: u8) -> ChangeId {
    ChangeId::from_parts(SCHEMA_VERSION, HASH_SHA256, [seed; 32]).expect("change id")
}

fn group(name: &str) -> GroupDefinition {
    GroupDefinition::new(vec![(
        TransactionId::new(name).expect("id"),
        Version::FIRST,
    )])
    .expect("group")
}

fn integration_fixture() -> IntegrationFixture {
    IntegrationFixture {
        repository: repo(),
        ready: group("ready"),
        blocked: group("blocked"),
        target: GitObjectId::Sha1([0xaa; 20]),
        stale: GitObjectId::Sha1([0xbb; 20]),
    }
}

fn integration(fx: &IntegrationFixture) -> MockIntegration {
    MockIntegration::new(&[&fx.ready], fx.target.clone())
}

fn spec() -> JobSpec {
    JobSpec {
        at: SourceRevision {
            repository: repo(),
            revision: GitObjectId::Sha1([0x11; 20]),
        },
        task: TaskName::new("cargo-test").expect("task"),
        limits: Limits::new(600, 2048).expect("limits"),
    }
}

#[test]
fn change_mock_is_compatible() {
    compat::change_port(&MockChange::new(), &repo()).expect("compatible");
}

#[test]
fn transaction_mock_is_compatible() {
    compat::transaction_port(&MockTransactions::new(), &transaction_fixture()).expect("compatible");
}

fn transaction_fixture() -> TransactionFixture {
    TransactionFixture {
        repository: repo(),
        changes: [change(1), change(2), change(3), change(4)],
    }
}

#[test]
fn suite_catches_definitions_that_lose_fields() {
    let mut port = MockTransactions::new();
    port.drop_evidence = true;
    let violation = compat::transaction_port(&port, &transaction_fixture()).expect_err("must fail");
    assert_eq!(violation.check, "transaction.read");
}

#[test]
fn intelligence_mock_is_compatible() {
    let port = MockIntel {
        revision: SourceRevision {
            repository: repo(),
            revision: GitObjectId::Sha1([0x11; 20]),
        },
        findings: vec![Finding::Conflict {
            with: change(2),
            class: ConflictClass::Structural,
        }],
    };
    compat::intelligence_port(&port, &repo(), &IntelQuery::Conflicts(change(1)))
        .expect("compatible");
}

#[test]
fn execution_mock_is_compatible() {
    compat::execution_port(&MockExecution::new(), &spec()).expect("compatible");
}

#[test]
fn execution_suite_accepts_finished_jobs() {
    let mut port = MockExecution::new();
    port.instant = Some(ExecutionEvidence {
        verdict: Verdict::Passed,
        evidence: EvidenceRef([1; 32]),
    });
    compat::execution_port(&port, &spec()).expect("compatible");
}

#[test]
fn integration_mock_is_compatible() {
    let fx = integration_fixture();
    compat::integration_port(&integration(&fx), &fx).expect("compatible");
}

#[test]
fn event_mock_is_compatible() {
    compat::event_port(&MockEvents::new(), &repo()).expect("compatible");
}

#[test]
fn suite_catches_reads_that_leak_across_repositories() {
    let mut port = MockChange::new();
    port.leak_reads = true;
    let violation = compat::change_port(&port, &repo()).expect_err("must fail");
    assert_eq!(violation.check, "change.read.hidden");
}

#[test]
fn suite_catches_readiness_treated_as_authority() {
    let fx = integration_fixture();
    let mut port = integration(&fx);
    port.readiness_is_authority = true;
    let violation = compat::integration_port(&port, &fx).expect_err("must fail");
    assert_eq!(
        violation.check,
        "integration.promote.readiness-is-not-authority"
    );
}

#[test]
fn suite_catches_unconditional_appends() {
    let mut port = MockEvents::new();
    port.ignore_expected = true;
    let violation = compat::event_port(&port, &repo()).expect_err("must fail");
    assert_eq!(violation.check, "event.append.expected");
}

#[test]
fn execution_suite_accepts_limits_at_the_upper_bound() {
    let spec = JobSpec {
        limits: Limits::new(u32::MAX, 1).expect("limits"),
        ..spec()
    };
    compat::execution_port(&MockExecution::new(), &spec).expect("compatible");
}
