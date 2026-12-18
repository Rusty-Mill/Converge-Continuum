//! Expand a plan into per-member validation checks.

use crate::plan::Plan;
use continuum_validation::{Check, Error};
use std::time::Duration;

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
pub fn checks(plan: &Plan, templates: &[Template]) -> Result<Vec<Check>, Error> {
    let mut out = Vec::with_capacity(plan.selected().len() * templates.len());
    for member in plan.selected() {
        for template in templates {
            let mut argv: Vec<&str> = template.argv.iter().map(String::as_str).collect();
            argv.extend(["-p", member]);
            let name = format!("{}:{member}", template.name);
            out.push(Check::new(&name, &argv, template.timeout)?);
        }
    }
    Ok(out)
}
