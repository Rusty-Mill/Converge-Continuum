//! Compatibility suite: behaviour every implementation of a port must show.
//!
//! Each function drives a port only through its trait and returns the first
//! [`Violation`]. Run each against a fresh instance: the suite publishes, defines,
//! submits, promotes and appends under its own principals and keys.

mod change;
mod event;
mod execution;
mod integration;
mod intel;

pub use change::{TransactionFixture, change_port, transaction_port};
pub use event::event_port;
pub use execution::execution_port;
pub use integration::{IntegrationFixture, integration_port};
pub use intel::intelligence_port;

use crate::{
    AuthContext, CONTRACT, ContractVersion, IdempotencyKey, Permission, PortError, Principal,
    RepositoryId,
};
use std::fmt::{self, Debug};

/// The first contract rule an implementation broke.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Violation {
    /// Stable name of the check, for example `change.publish.replay`.
    pub check: &'static str,
    pub detail: String,
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "contract violation [{}]: {}", self.check, self.detail)
    }
}

impl std::error::Error for Violation {}

type Checked<T = ()> = Result<T, Violation>;

fn violation(check: &'static str, detail: String) -> Violation {
    Violation { check, detail }
}

fn ensure(check: &'static str, holds: bool, detail: impl FnOnce() -> String) -> Checked {
    if holds {
        return Ok(());
    }
    Err(violation(check, detail()))
}

/// The call must succeed.
fn ok<T>(check: &'static str, got: Result<T, PortError>) -> Checked<T> {
    got.map_err(|e| violation(check, format!("expected success, got {e:?}")))
}

/// The call must fail with an error `want` accepts.
fn fails<T: Debug>(
    check: &'static str,
    got: Result<T, PortError>,
    want: impl FnOnce(&PortError) -> bool,
) -> Checked {
    match got {
        Err(e) if want(&e) => Ok(()),
        other => Err(violation(check, format!("unexpected result {other:?}"))),
    }
}

fn forbidden(e: &PortError) -> bool {
    matches!(e, PortError::Forbidden { .. })
}

fn not_found(e: &PortError) -> bool {
    matches!(e, PortError::NotFound(_))
}

fn conflict(e: &PortError) -> bool {
    matches!(e, PortError::IdempotencyConflict(_))
}

fn contract(check: &'static str, version: ContractVersion) -> Checked {
    ensure(check, version.satisfies(CONTRACT), || {
        format!("port speaks {version}, suite needs {CONTRACT}")
    })
}

fn key(text: &str) -> Checked<IdempotencyKey> {
    IdempotencyKey::new(text).map_err(|e| violation("suite.key", e.to_string()))
}

/// A principal holding `permissions` on `repository` only.
fn caller(
    name: &str,
    repository: &RepositoryId,
    permissions: &[Permission],
) -> Checked<AuthContext> {
    let principal =
        Principal::new(name).map_err(|e| violation("suite.principal", e.to_string()))?;
    let grants = permissions.iter().map(|p| (*p, repository.clone()));
    Ok(AuthContext::new(principal, grants))
}

/// A repository distinct from `repository`, for callers whose grants lie elsewhere.
fn elsewhere(repository: &RepositoryId) -> Checked<RepositoryId> {
    RepositoryId::new(format!("{repository}~elsewhere"))
        .or_else(|_| RepositoryId::new("compat~elsewhere"))
        .map_err(|e| violation("suite.repository", e.to_string()))
}

/// A caller with every permission, but on another repository.
fn outsider(repository: &RepositoryId) -> Checked<AuthContext> {
    caller("compat:outsider", &elsewhere(repository)?, &ALL)
}

const ALL: [Permission; 10] = [
    Permission::ReadChanges,
    Permission::PublishChanges,
    Permission::DefineTransactions,
    Permission::ReadIntelligence,
    Permission::SubmitJobs,
    Permission::ReadJobs,
    Permission::AssessIntegration,
    Permission::Promote,
    Permission::ReadEvents,
    Permission::AppendEvents,
];
