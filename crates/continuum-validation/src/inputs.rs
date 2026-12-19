//! The exact, immutable inputs a validation run is bound to, and their key.

use continuum_application::{Application, ApplicationId, Outcome};
use continuum_closure::ClosureId;
use continuum_group::{GroupId, Provenance};
use continuum_kernel::{ChangeId, GitObjectId};
use continuum_worktree::Candidate;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fmt;
use std::time::Duration;

use crate::Error;

/// Validation record schema; bound into every key.
pub const VALIDATION_SCHEMA: u16 = 2;
/// Longest accepted name, argument, version or environment entry, in bytes.
pub const MAX_TEXT_BYTES: usize = 4096;

const DOMAIN: &[u8] = b"converge.continuum/validation\0";

/// One input of a validation run. A gate refusal names the first that differs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Application,
    Repository,
    Base,
    Closure,
    Members,
    Tree,
    Group,
    Lock,
    Toolchain,
    Tools,
    Environment,
    Policy,
    Scope,
    Checks,
    LogLimit,
}

/// Which part of the candidate is validated. Bound into the key, so affected
/// evidence never shares a key with, or satisfies, a full requirement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Full,
    /// The members an affected-scope plan selected (`continuum-affected`,
    /// #990), by the plan's digest.
    Affected {
        plan: [u8; 32],
    },
}

/// One required check: a stable name, the exact argv run in the candidate
/// worktree, and a wall-clock bound. Build flags and configuration are part of
/// the argv and the environment, so they are bound too.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    name: String,
    argv: Vec<String>,
    timeout: Duration,
}

impl Check {
    /// A non-empty name and argv, and a timeout of at least one millisecond.
    pub fn new(name: &str, argv: &[&str], timeout: Duration) -> Result<Self, Error> {
        if argv.is_empty() {
            return Err(Error::Invalid("check argv"));
        }
        if timeout.as_millis() == 0 {
            return Err(Error::Invalid("check timeout"));
        }
        Ok(Self {
            name: text("check name", name)?,
            argv: argv
                .iter()
                .map(|arg| text("check argument", arg))
                .collect::<Result<_, _>>()?,
            timeout,
        })
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn argv(&self) -> &[String] {
        &self.argv
    }
    pub fn timeout(&self) -> Duration {
        self.timeout
    }
}

/// The toolchain, pinned by what a probe prints: the runner runs `probe` in the
/// candidate first and refuses to validate unless its trimmed stdout equals
/// `expected` exactly (for example `rustc -V` and `rustc 1.99.1 (...)`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Toolchain {
    probe: Check,
    expected: String,
}

impl Toolchain {
    pub fn new(probe: Check, expected: &str) -> Result<Self, Error> {
        Ok(Self {
            probe,
            expected: text("toolchain version", expected)?,
        })
    }
    pub fn probe(&self) -> &Check {
        &self.probe
    }
    pub fn expected(&self) -> &str {
        &self.expected
    }
}

/// The validation policy the requirements come from, by name and version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Policy {
    name: String,
    version: String,
}

impl Policy {
    pub fn new(name: &str, version: &str) -> Result<Self, Error> {
        Ok(Self {
            name: text("policy name", name)?,
            version: text("policy version", version)?,
        })
    }
}

/// The dependency lock file in the candidate: its path and SHA-256.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lock {
    path: String,
    sha256: [u8; 32],
}

impl Lock {
    /// The lock at `path` (relative to the worktree root) holding `bytes`.
    pub fn of(path: &str, bytes: &[u8]) -> Result<Self, Error> {
        let path = text("lock path", path)?;
        let relative = !path.starts_with('/') && !path.split('/').any(|part| part == "..");
        if !relative {
            return Err(Error::Invalid("lock path"));
        }
        Ok(Self {
            path,
            sha256: Sha256::digest(bytes).into(),
        })
    }
    pub fn path(&self) -> &str {
        &self.path
    }
    pub fn sha256(&self) -> &[u8; 32] {
        &self.sha256
    }
}

/// What the policy requires of every candidate: everything but the candidate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Requirements {
    pub toolchain: Toolchain,
    /// Further pinned tools, such as analyzers and test runners, each probed
    /// and compared exactly like the toolchain, in this order.
    pub tools: Vec<Toolchain>,
    /// The complete environment of every process. Nothing is inherited, so
    /// `PATH` and `HOME` must be given if the checks need them.
    pub environment: Vec<(String, String)>,
    pub policy: Policy,
    pub scope: Scope,
    /// Run in this order; all are required.
    pub checks: Vec<Check>,
    /// Largest log one check may write; more fails the check.
    pub max_log_bytes: u64,
}

/// Every input of one validation run, all bound into its [`ValidationKey`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inputs {
    application: ApplicationId,
    repository: String,
    base: GitObjectId,
    closure: ClosureId,
    members: Vec<ChangeId>,
    tree: GitObjectId,
    /// The integration group the candidate was built for; its identity binds
    /// every member's exact transaction version and manifest digest.
    group: Option<GroupId>,
    lock: Lock,
    toolchain: Toolchain,
    tools: Vec<Toolchain>,
    environment: Vec<(String, String)>,
    policy: Policy,
    scope: Scope,
    checks: Vec<Check>,
    max_log_bytes: u64,
}

impl Inputs {
    /// Bind `requirements` to one applied attempt and the exact candidate it
    /// produced. Refused unless the attempt applied and agrees with the
    /// candidate on repository, base, closure, members and tree.
    pub fn bind(
        application: &Application,
        candidate: &Candidate,
        lock: Lock,
        requirements: Requirements,
    ) -> Result<Self, Error> {
        let Outcome::Applied { tree, .. } = application.outcome() else {
            return Err(Error::NotApplied);
        };
        let agreement = [
            (
                application.repository() == candidate.repository,
                Field::Repository,
            ),
            (
                *application.expected_base() == candidate.base_revision,
                Field::Base,
            ),
            (*application.closure() == candidate.closure, Field::Closure),
            (application.members() == candidate.applied, Field::Members),
            (*tree == candidate.tree, Field::Tree),
        ];
        if let Some((_, field)) = agreement.iter().find(|(same, _)| !same) {
            return Err(Error::Mismatch(*field));
        }
        let Requirements {
            toolchain,
            tools,
            environment,
            policy,
            scope,
            checks,
            max_log_bytes,
        } = requirements;
        Ok(Self {
            application: application.id().clone(),
            repository: candidate.repository.clone(),
            base: candidate.base_revision.clone(),
            closure: candidate.closure.clone(),
            members: candidate.applied.clone(),
            tree: candidate.tree.clone(),
            group: None,
            lock,
            toolchain,
            tools,
            environment: environment_checked(environment)?,
            policy,
            scope,
            checks: checks_checked(checks)?,
            max_log_bytes: match max_log_bytes {
                0 => return Err(Error::Invalid("log limit")),
                n => n,
            },
        })
    }

    /// Bind the integration group the candidate was materialized for. Refused
    /// with `Mismatch` unless the group's provenance names this closure and
    /// exactly these members in this order, and with `Invalid` if a group is
    /// already bound.
    pub fn in_group(mut self, provenance: &Provenance) -> Result<Self, Error> {
        if self.group.is_some() {
            return Err(Error::Invalid("group already bound"));
        }
        if provenance.closure != self.closure {
            return Err(Error::Mismatch(Field::Closure));
        }
        let applied = provenance.applied.iter().map(|(change, _)| change);
        if !applied.eq(self.members.iter()) {
            return Err(Error::Mismatch(Field::Members));
        }
        self.group = Some(provenance.group);
        Ok(self)
    }

    pub fn application(&self) -> &ApplicationId {
        &self.application
    }
    /// The candidate's repository key, as the closure target names it.
    pub fn repository(&self) -> &str {
        &self.repository
    }
    /// The pinned base revision the candidate was built on.
    pub fn base(&self) -> &GitObjectId {
        &self.base
    }
    pub fn closure(&self) -> &ClosureId {
        &self.closure
    }
    /// The applied changes, in application order.
    pub fn members(&self) -> &[ChangeId] {
        &self.members
    }
    pub fn tree(&self) -> &GitObjectId {
        &self.tree
    }
    /// The bound integration group, if the candidate was built for one.
    pub fn group(&self) -> Option<&GroupId> {
        self.group.as_ref()
    }
    pub fn lock(&self) -> &Lock {
        &self.lock
    }
    pub fn toolchain(&self) -> &Toolchain {
        &self.toolchain
    }
    pub fn tools(&self) -> &[Toolchain] {
        &self.tools
    }
    pub fn environment(&self) -> &[(String, String)] {
        &self.environment
    }
    pub fn policy(&self) -> &Policy {
        &self.policy
    }
    pub fn scope(&self) -> Scope {
        self.scope
    }
    pub fn checks(&self) -> &[Check] {
        &self.checks
    }
    pub fn max_log_bytes(&self) -> u64 {
        self.max_log_bytes
    }

    /// The candidate fields, in [`Field`] order, as the runner and gate compare them.
    pub(crate) fn candidate_differs(&self, candidate: &Candidate) -> Option<Field> {
        [
            (self.repository == candidate.repository, Field::Repository),
            (self.base == candidate.base_revision, Field::Base),
            (self.closure == candidate.closure, Field::Closure),
            (self.members == candidate.applied, Field::Members),
            (self.tree == candidate.tree, Field::Tree),
        ]
        .into_iter()
        .find_map(|(same, field)| (!same).then_some(field))
    }

    /// The first field in which `other` differs, if any.
    pub fn differs(&self, other: &Inputs) -> Option<Field> {
        [
            (self.application == other.application, Field::Application),
            (self.repository == other.repository, Field::Repository),
            (self.base == other.base, Field::Base),
            (self.closure == other.closure, Field::Closure),
            (self.members == other.members, Field::Members),
            (self.tree == other.tree, Field::Tree),
            (self.group == other.group, Field::Group),
            (self.lock == other.lock, Field::Lock),
            (self.toolchain == other.toolchain, Field::Toolchain),
            (self.tools == other.tools, Field::Tools),
            (self.environment == other.environment, Field::Environment),
            (self.policy == other.policy, Field::Policy),
            (self.scope == other.scope, Field::Scope),
            (self.checks == other.checks, Field::Checks),
            (self.max_log_bytes == other.max_log_bytes, Field::LogLimit),
        ]
        .into_iter()
        .find_map(|(same, field)| (!same).then_some(field))
    }

    /// SHA-256 over the canonical encoding of every input.
    pub fn key(&self) -> ValidationKey {
        ValidationKey::of_encoding(&self.encode())
    }

    /// The canonical encoding: the domain tag, the schema, then every input,
    /// length-prefixed. Injective, so equal encodings mean equal inputs; the
    /// evidence store compares these bytes, not only the key, before reuse.
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(1024);
        out.extend_from_slice(DOMAIN);
        out.extend_from_slice(&VALIDATION_SCHEMA.to_be_bytes());
        out.extend_from_slice(self.application.digest());
        field(&mut out, self.repository.as_bytes());
        object(&mut out, &self.base);
        out.extend_from_slice(self.closure.digest());
        count(&mut out, self.members.len());
        for member in &self.members {
            out.extend_from_slice(&member.schema_version().to_be_bytes());
            out.push(member.hash_algorithm());
            out.extend_from_slice(member.digest());
        }
        object(&mut out, &self.tree);
        match &self.group {
            None => out.push(0),
            Some(group) => {
                out.push(1);
                out.extend_from_slice(&group.0);
            }
        }
        field(&mut out, self.lock.path.as_bytes());
        out.extend_from_slice(&self.lock.sha256);
        tool(&mut out, &self.toolchain);
        count(&mut out, self.tools.len());
        self.tools.iter().for_each(|t| tool(&mut out, t));
        count(&mut out, self.environment.len());
        for (name, value) in &self.environment {
            field(&mut out, name.as_bytes());
            field(&mut out, value.as_bytes());
        }
        field(&mut out, self.policy.name.as_bytes());
        field(&mut out, self.policy.version.as_bytes());
        match &self.scope {
            Scope::Full => out.push(0),
            Scope::Affected { plan } => {
                out.push(1);
                out.extend_from_slice(plan);
            }
        }
        count(&mut out, self.checks.len());
        self.checks.iter().for_each(|c| check(&mut out, c));
        out.extend_from_slice(&self.max_log_bytes.to_be_bytes());
        out
    }
}

/// Identity of one exact set of validation inputs. Equal keys mean equal
/// inputs. Reuse also compares the full encoding (see [`crate::EvidenceStore`]).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ValidationKey([u8; 32]);

impl ValidationKey {
    /// The key of a canonical input encoding (see [`Inputs::key`]).
    pub(crate) fn of_encoding(encoding: &[u8]) -> Self {
        Self(Sha256::digest(encoding).into())
    }
    pub fn digest(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for ValidationKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cc-validation:v{VALIDATION_SCHEMA}:sha256:")?;
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

fn text(what: &'static str, value: &str) -> Result<String, Error> {
    let valid = !value.is_empty() && value.len() <= MAX_TEXT_BYTES && !value.contains('\0');
    match valid {
        true => Ok(value.to_owned()),
        false => Err(Error::Invalid(what)),
    }
}

/// Sorted by name; names unique, non-empty and free of `=`.
fn environment_checked(mut env: Vec<(String, String)>) -> Result<Vec<(String, String)>, Error> {
    for (name, value) in &env {
        text("environment name", name)?;
        if name.contains('=') || value.len() > MAX_TEXT_BYTES || value.contains('\0') {
            return Err(Error::Invalid("environment entry"));
        }
    }
    env.sort();
    let unique = env.windows(2).all(|pair| pair[0].0 != pair[1].0);
    match unique {
        true => Ok(env),
        false => Err(Error::Invalid("duplicate environment name")),
    }
}

fn checks_checked(checks: Vec<Check>) -> Result<Vec<Check>, Error> {
    let names: BTreeSet<&str> = checks.iter().map(Check::name).collect();
    match (checks.is_empty(), names.len() == checks.len()) {
        (true, _) => Err(Error::Invalid("no checks")),
        (_, false) => Err(Error::Invalid("duplicate check name")),
        _ => Ok(checks),
    }
}

/// Length-prefixed, so adjacent fields cannot run into each other.
fn field(out: &mut Vec<u8>, bytes: &[u8]) {
    count(out, bytes.len());
    out.extend_from_slice(bytes);
}

fn count(out: &mut Vec<u8>, n: usize) {
    out.extend_from_slice(&(n as u64).to_be_bytes());
}

fn object(out: &mut Vec<u8>, id: &GitObjectId) {
    out.push(id.format());
    field(out, id.as_bytes());
}

fn tool(out: &mut Vec<u8>, tool: &Toolchain) {
    check(out, &tool.probe);
    field(out, tool.expected.as_bytes());
}

fn check(out: &mut Vec<u8>, check: &Check) {
    field(out, check.name.as_bytes());
    count(out, check.argv.len());
    check.argv.iter().for_each(|arg| field(out, arg.as_bytes()));
    out.extend_from_slice(&(check.timeout.as_millis() as u64).to_be_bytes());
}
