//! Expand a plan into per-member validation checks.

use crate::plan::Plan;
use continuum_validation::{Check, Error};
use std::fmt;
use std::time::Duration;

/// Why a plan cannot be expanded into checks.
#[derive(Debug)]
pub enum ChecksError {
    /// The result revision has no member roster: its Cargo metadata is
    /// absent (or lists no member), so no full run can be named. The plan
    /// still says `Full`, but the result must not be validated from another
    /// roster (such as the base's); fix the result's metadata instead.
    ResultMetadataUnavailable,
    /// A generated check is invalid (name, argv or timeout bounds).
    Invalid(Error),
}

impl fmt::Display for ChecksError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ResultMetadataUnavailable => {
                f.write_str("affected checks: result metadata unavailable, no member roster")
            }
            Self::Invalid(e) => write!(f, "affected checks: {e}"),
        }
    }
}

impl std::error::Error for ChecksError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Invalid(e) => Some(e),
            Self::ResultMetadataUnavailable => None,
        }
    }
}

/// One kind of check run once per selected member, such as
/// `cargo check --locked --all-targets` or the same with `--all-features`.
/// Feature and target variants are separate templates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Template {
    name: String,
    argv: Vec<String>,
    timeout: Duration,
}

impl Template {
    /// `argv` is completed with `-p <member>` for each member.
    pub fn new(name: &str, argv: &[&str], timeout: Duration) -> Result<Self, Error> {
        // Validates the same bounds a check has, once, before expansion.
        Check::new(name, argv, timeout)?;
        Ok(Self {
            name: name.to_owned(),
            argv: argv.iter().map(|a| (*a).to_owned()).collect(),
            timeout,
        })
    }
}

/// The checks for `plan`: for each selected member (by name) and each
/// template (in order), a check named `<template>:<member>` running the
/// template's argv plus `-p <member>`.
///
/// Every check selects one package, so Cargo resolves features for that
/// package alone in both an affected and a full run: an affected check is
/// byte-for-byte the full run's check of the same name. A full plan yields
/// exactly the full run's checks.
///
/// Refused with [`ChecksError::ResultMetadataUnavailable`] when the plan has
/// no result-side member roster: a full fallback for absent result metadata
/// names no checks, and an empty check list must never stand for a run.
pub fn checks(plan: &Plan, templates: &[Template]) -> Result<Vec<Check>, ChecksError> {
    if plan.members().is_empty() {
        return Err(ChecksError::ResultMetadataUnavailable);
    }
    let mut out = Vec::with_capacity(plan.selected().len() * templates.len());
    for member in plan.selected() {
        for template in templates {
            let mut argv: Vec<&str> = template.argv.iter().map(String::as_str).collect();
            argv.extend(["-p", member]);
            let name = format!("{}:{member}", template.name);
            let check = Check::new(&name, &argv, template.timeout).map_err(ChecksError::Invalid)?;
            out.push(check);
        }
    }
    Ok(out)
}
