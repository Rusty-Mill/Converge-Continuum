//! The pilot's bounds, as the person who approved it wrote them down.

use continuum_authority::Branch;
use continuum_kernel::GitObjectId;
use continuum_merge::{Login, PullNumber, RequiredCheck, Rules};
use continuum_ports::RepositoryId;
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::fmt;
use std::num::NonZeroU8;

const FIELDS: [&str; 11] = [
    "schema",
    "repository",
    "branch",
    "from",
    "pulls",
    "starts",
    "ends",
    "required_checks",
    "min_approvals",
    "approvers",
    "signers",
];
const SCHEMA: &str = "continuum-pilot/v2";
/// The most Nano approved for the pilot: five pull requests over seven days.
const MAX_PULLS: usize = 5;
const MAX_SECONDS: u64 = 7 * 24 * 60 * 60;

/// Which pull requests may land where, until when, and on what evidence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    /// `owner/name` on GitHub.
    pub repository: RepositoryId,
    pub branch: Branch,
    /// The commit the branch started from. Landings are counted from here, on
    /// GitHub, so no lost journal or second machine can exceed the plan.
    pub from: GitObjectId,
    pub pulls: BTreeSet<PullNumber>,
    /// Unix seconds; the pilot runs in `[starts, ends)`.
    pub starts: u64,
    pub ends: u64,
    /// The checks and approvals a landing needs. They name the GitHub accounts
    /// whose review may authorize one.
    pub rules: Rules,
    /// The two people who agreed to these bounds; neither is an approver.
    pub signers: [Login; 2],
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
            from: commit(string(&fields, "from")?).ok_or_else(|| wrong("from"))?,
            pulls: pulls(&fields)?,
            starts: number(&fields, "starts")?,
            ends: number(&fields, "ends")?,
            rules: rules(&fields)?.approved_by(approvers(&fields)?),
            signers: signers(&fields)?,
        };
        if plan.starts >= plan.ends {
            return Err(PlanError("`ends` is not after `starts`".into()));
        }
        if plan.pulls.len() > MAX_PULLS || plan.ends - plan.starts > MAX_SECONDS {
            return Err(PlanError(format!(
                "more than {MAX_PULLS} pull requests or {MAX_SECONDS} seconds"
            )));
        }
        if plan
            .signers
            .iter()
            .any(|s| plan.approvers().any(|a| a == s))
        {
            return Err(PlanError("a signer may not be an approver".into()));
        }
        Ok(plan)
    }

    pub fn approvers(&self) -> impl Iterator<Item = &Login> {
        self.rules.approvers().into_iter().flatten()
    }

    /// The plan as [`Plan::from_json`] reads it.
    pub fn to_json(&self) -> String {
        let logins = |l: &Login| l.as_str().to_owned();
        let checks = self.rules.required_checks().iter();
        json!({
            "schema": SCHEMA,
            "repository": self.repository.as_str(),
            "branch": self.branch.as_str(),
            "from": continuum_git::hex(&self.from),
            "pulls": self.pulls.iter().map(|p| p.0).collect::<Vec<_>>(),
            "starts": self.starts,
            "ends": self.ends,
            "required_checks": checks
                .map(|c| json!({"name": c.name, "app": c.app}))
                .collect::<Vec<_>>(),
            "min_approvals": self.rules.min_approvals().get(),
            "approvers": self.approvers().map(logins).collect::<Vec<_>>(),
            "signers": self.signers.iter().map(logins).collect::<Vec<_>>(),
        })
        .to_string()
    }
}

fn commit(hex: &str) -> Option<GitObjectId> {
    let format = if hex.len() == 64 { 2 } else { 1 };
    GitObjectId::from_hex(format, hex).ok()
}

fn pulls(fields: &Map<String, Value>) -> Result<BTreeSet<PullNumber>, PlanError> {
    let listed = array(fields, "pulls")?;
    let pulls: Option<BTreeSet<PullNumber>> =
        listed.iter().map(|v| v.as_u64().map(PullNumber)).collect();
    pulls
        .filter(|p| !p.is_empty() && p.len() == listed.len())
        .ok_or_else(|| wrong("pulls"))
}

fn approvers(fields: &Map<String, Value>) -> Result<BTreeSet<Login>, PlanError> {
    let approvers: BTreeSet<Login> = logins(fields, "approvers")?.into_iter().collect();
    (!approvers.is_empty())
        .then_some(approvers)
        .ok_or_else(|| wrong("approvers"))
}

fn signers(fields: &Map<String, Value>) -> Result<[Login; 2], PlanError> {
    <[Login; 2]>::try_from(logins(fields, "signers")?)
        .ok()
        .filter(|[a, b]| a != b)
        .ok_or_else(|| wrong("signers"))
}

fn logins(fields: &Map<String, Value>, name: &str) -> Result<Vec<Login>, PlanError> {
    let logins = array(fields, name)?.iter().map(|v| Login::new(v.as_str()?));
    logins.collect::<Option<_>>().ok_or_else(|| wrong(name))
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
