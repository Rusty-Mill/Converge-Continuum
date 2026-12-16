//! The evidence gate: technical readiness from complete, exact, durable evidence.

use crate::evidence::{Artifacts, Evidence, Status, verify};
use crate::inputs::{Field, Inputs, ValidationKey};

/// Why a candidate is not technically ready. The gate reports the first
/// reason in a fixed order: evidence, inputs, then each check in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// No evidence was offered.
    NoEvidence,
    /// The evidence is for other inputs; the first differing field.
    Mismatch(Field),
    /// A required check has no result (the run was cut short).
    Missing { check: String },
    /// A required check did not pass.
    NotPassed { check: String, status: Status },
    /// A check's log is gone.
    LogMissing { check: String },
    /// A check's log does not hold the bytes the evidence names.
    LogCorrupt { check: String },
    /// A check's log could not be read.
    LogUnreadable { check: String, error: String },
}

/// The candidate passed every required check for exactly these inputs.
///
/// This is technical readiness only. It carries no authority: promotion still
/// needs authorization (#988) and an atomic expected-base check (#910).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ready {
    pub key: ValidationKey,
}

/// Decide readiness for `required` from `evidence`, re-reading every log.
pub fn gate(
    required: &Inputs,
    evidence: Option<&Evidence>,
    artifacts: &impl Artifacts,
) -> Result<Ready, Refusal> {
    let evidence = evidence.ok_or(Refusal::NoEvidence)?;
    if let Some(field) = required.differs(evidence.inputs()) {
        return Err(Refusal::Mismatch(field));
    }
    for (index, check) in required.checks().iter().enumerate() {
        let name = || check.name().to_owned();
        let result = evidence
            .results()
            .get(index)
            .filter(|r| r.name == check.name())
            .ok_or_else(|| Refusal::Missing { check: name() })?;
        let stored = artifacts
            .read(&result.log)
            .map_err(|e| Refusal::LogUnreadable {
                check: name(),
                error: e.to_string(),
            })?;
        if stored.is_none() {
            return Err(Refusal::LogMissing { check: name() });
        }
        if !verify(&result.log, &stored) {
            return Err(Refusal::LogCorrupt { check: name() });
        }
        if result.status != Status::Passed {
            return Err(Refusal::NotPassed {
                check: name(),
                status: result.status.clone(),
            });
        }
    }
    Ok(Ready {
        key: required.key(),
    })
}
