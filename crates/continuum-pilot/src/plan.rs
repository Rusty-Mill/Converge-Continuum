//! The pilot's bounds, as the person who approved it wrote them down.

use continuum_authority::Branch;
use continuum_merge::{PullNumber, RequiredCheck, Rules};
use continuum_ports::RepositoryId;
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::fmt;
use std::num::NonZeroU8;

const FIELDS: [&str; 8] = [
    "schema",
    "repository",
    "branch",
    "pulls",
    "starts",
    "ends",
    "required_checks",
    "min_approvals",
];
const SCHEMA: &str = "continuum-pilot/v1";

/// Which pull requests may land where, until when, and on what evidence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    /// `owner/name` on GitHub.
    pub repository: RepositoryId,
    pub branch: Branch,
    pub pulls: BTreeSet<PullNumber>,
    /// Unix seconds; the pilot runs in `[starts, ends)`.
    pub starts: u64,
    pub ends: u64,
    pub rules: Rules,
}

/// The plan is not one a pilot may run under.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanError(pub String);

impl fmt::Display for PlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "pilot plan: {}", self.0)
    }
}

impl std::error::Error for PlanError {}

impl Plan {
    /// Every field is required and an unknown one is refused, so a misspelled
    /// bound is an error and never a missing bound.
    pub fn from_json(text: &str) -> Result<Self, PlanError> {
        let value: Value = serde_json::from_str(text).map_err(|e| PlanError(e.to_string()))?;
        let Value::Object(fields) = value else {
            return Err(PlanError("not an object".into()));
        };
        if let Some(unknown) = fields.keys().find(|k| !FIELDS.contains(&k.as_str())) {
            return Err(PlanError(format!("unknown field `{unknown}`")));
        }
        if string(&fields, "schema")? != SCHEMA {
            return Err(PlanError(format!("`schema` is not {SCHEMA}")));
        }
        let plan = Self {
            repository: RepositoryId::new(string(&fields, "repository")?)
                .map_err(|_| wrong("repository"))?,
            branch: Branch::new(string(&fields, "branch")?).map_err(|_| wrong("branch"))?,
            pulls: pulls(&fields)?,
            starts: number(&fields, "starts")?,
            ends: number(&fields, "ends")?,
            rules: rules(&fields)?,
        };
        if plan.starts >= plan.ends {
            return Err(PlanError("`ends` is not after `starts`".into()));
        }
        Ok(plan)
    }
}

fn pulls(fields: &Map<String, Value>) -> Result<BTreeSet<PullNumber>, PlanError> {
    let listed = array(fields, "pulls")?;
    let pulls: Option<BTreeSet<PullNumber>> =
        listed.iter().map(|v| v.as_u64().map(PullNumber)).collect();
    pulls
        .filter(|p| !p.is_empty() && p.len() == listed.len())
        .ok_or_else(|| wrong("pulls"))
}

fn rules(fields: &Map<String, Value>) -> Result<Rules, PlanError> {
    let checks: Option<BTreeSet<RequiredCheck>> = array(fields, "required_checks")?
        .iter()
        .map(|c| {
            Some(RequiredCheck {
                name: c.get("name")?.as_str()?.to_owned(),
                app: c.get("app")?.as_u64()?,
            })
        })
        .collect();
    let approvals = u8::try_from(number(fields, "min_approvals")?)
        .ok()
        .and_then(NonZeroU8::new)
        .ok_or_else(|| wrong("min_approvals"))?;
    checks
        .and_then(|c| Rules::new(c, approvals))
        .ok_or_else(|| wrong("required_checks"))
}

fn wrong(field: &str) -> PlanError {
    PlanError(format!("missing or invalid `{field}`"))
}

fn string<'a>(fields: &'a Map<String, Value>, name: &str) -> Result<&'a str, PlanError> {
    let value = fields.get(name).and_then(Value::as_str);
    value.ok_or_else(|| wrong(name))
}

fn number(fields: &Map<String, Value>, name: &str) -> Result<u64, PlanError> {
    let value = fields.get(name).and_then(Value::as_u64);
    value.ok_or_else(|| wrong(name))
}

fn array<'a>(fields: &'a Map<String, Value>, name: &str) -> Result<&'a [Value], PlanError> {
    let value = fields.get(name).and_then(Value::as_array);
    value.map(Vec::as_slice).ok_or_else(|| wrong(name))
}
