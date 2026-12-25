//! Import, plan, validate and decide, using the production crates up to the
//! gate and stopping there.

use crate::intake::Subject;
use crate::mirror::Mirror;
use crate::record::{Check as Checked, Decision, Fit, Record, Selection};
use crate::sandbox::{self, Isolation, View};
use crate::warm::{TARGET, Warm};
use crate::{Error, Step, utf8};
use continuum_affected::{Fallback, Inert, Plan, Selection as Members};
use continuum_api::{ChangeApi, LocalCommandLog};
use continuum_application::{Applications, Attempt, Report, Strategy};
use continuum_coordinator::{Coordinator, JobId, Name, Phase, SystemClock};
use continuum_deps::{CargoMetadata, Snapshot, Status};
use continuum_git::GitCli;
use continuum_group::{Group, Groups};
use continuum_journal::Journal;
use continuum_kernel::{GitObjectId, GitPath, Modification};
use continuum_planner::{Block, Proposal};
use continuum_ports::{
    AuthContext, ExpectedVersion, IdempotencyKey, Permission, Principal, RepositoryId,
    TransactionId, Version,
};
use continuum_store::{ChangeStore, LocalChangeStore};
use continuum_transaction::{
    Branch, CheckName, Manifest, Membership, PolicyRef, Target, Transactions,
};
use continuum_validation::{
    Artifacts, Check, Evidence, EvidenceStore, Inputs, JournalLogs, Lock, Policy as CheckPolicy,
    Requirements, Status as Ended, Toolchain, gate,
};
use continuum_worker::{
    Admission, Capabilities, Config, LocalWorker, Policy, Pool, Resources, Scheduled, Task, Worker,
    Workstream, records,
};
use continuum_worktree::{BaseCheck, Candidate, check_expected_base};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The checks a change must pass, by policy name and version.
const POLICY: (&str, &str) = ("shadow", "3");
const MAX_LOG: u64 = 8 << 20;
const POLL: Duration = Duration::from_millis(100);
/// Times one live pull request is validated before a moving branch wins.
const MAX_ROUNDS: u32 = 3;

/// What decides a record besides the pull request and its base: the policy and
/// the declared folders. Records made under other rules are not comparable.
pub fn rules(inert: &Inert) -> String {
    let folders: Vec<&str> = inert.folders().collect();
    // As JSON, so that no two declarations read the same.
    format!("{}@{} notes:{}", POLICY.0, POLICY.1, json!(folders))
}

/// Whether `record` ends its pull request's run. A stale one does not while
/// another round is due, so a run stopped in between must take it up again.
pub fn settled(record: &Record) -> bool {
    !matches!(record.decision, Decision::Stale { .. }) || record.round >= MAX_ROUNDS
}

/// Where and how a shadow run validates.
#[derive(Clone, Debug)]
pub struct Settings {
    /// The observed repository's stable key, `owner/name`.
    pub repository: String,
    /// Scratch space of this run alone.
    pub work: PathBuf,
    /// The home directory Cargo is given instead of the caller's. It holds
    /// downloaded dependencies between runs and no credential.
    pub home: PathBuf,
    /// The directory holding the observed repository's `cargo` and `rustc`.
    pub toolchain: PathBuf,
    /// Cached builds of third-party dependencies (see [`crate::warm`]).
    pub seed: Option<PathBuf>,
    /// How the pull requests' code is run.
    pub isolation: Isolation,
    /// Folders of notes to leave out when choosing members. A validation that
    /// relies on one hides it in the sandbox, so [`Isolation::Trusted`] leaves
    /// nothing out.
    pub inert: Inert,
    pub slots: u32,
    /// Bound on each check.
    pub timeout: Duration,
    /// The branch each change is planned for. `None` gives every pull request
    /// a ref of its own; a landing names the branch it will land on.
    pub branch: Option<String>,
}

/// A change that would promote, with what a promotion must be shown.
pub struct Passed<'a> {
    pub job: JobId,
    pub group: &'a Group,
    pub inputs: &'a Inputs,
    pub evidence: Evidence,
    pub logs: JournalLogs<'a>,
}

/// One change submitted for validation.
struct Pending {
    subject: Subject,
    round: u32,
    base: String,
    fit: Fit,
    paths: Vec<String>,
    selection: Selection,
    candidate: Candidate,
    group: Group,
    inputs: Inputs,
    started_ms: u64,
    submitted_ms: u64,
    prepare_ms: u64,
}

/// A proposal on the pinned base, or where the change does not apply.
enum Planned {
    Fits(Box<Proposal>),
    Refused { path: String },
}

pub struct Engine<'a> {
    mirror: &'a Mirror,
    settings: Settings,
    repository: RepositoryId,
    auth: AuthContext,
    store: LocalChangeStore,
    transactions: Transactions<ChangeApi<LocalChangeStore, LocalCommandLog>>,
    journal: Journal,
    evidence: EvidenceStore,
    pool: Pool,
    toolchain: Toolchain,
    /// Runs over a pull request's code: the real `cargo`, or its sandbox.
    cargo: PathBuf,
    snapshots: BTreeMap<String, Snapshot>,
    /// The last change of each pull request decided `promote`.
    promoted: BTreeMap<u64, (JobId, Pending)>,
}

impl<'a> Engine<'a> {
    pub fn new(mirror: &'a Mirror, settings: Settings) -> Result<Self, Error> {
        let work = &settings.work;
        std::fs::create_dir_all(work.join("scratch")).step("create the work directory")?;
        std::fs::create_dir_all(settings.home.join(".cargo")).step("create the home directory")?;
        let repository = RepositoryId::new(settings.repository.as_str()).step("repository key")?;
        let open = || LocalChangeStore::open(work.join("store")).step("open the change store");
        let log = LocalCommandLog::open(work.join("commands")).step("open the command log")?;
        let transactions =
            Transactions::open(work.join("transactions"), ChangeApi::new(open()?, log))
                .step("open transactions")?
                .0;
        let journal = Journal::open(work.join("journal"))
            .step("open the journal")?
            .0;
        let auth = AuthContext::new(
            Principal::new("converge:shadow").step("principal")?,
            [
                Permission::ReadChanges,
                Permission::DefineTransactions,
                Permission::AssessIntegration,
            ]
            .map(|p| (p, repository.clone())),
        );
        Ok(Self {
            mirror,
            repository,
            auth,
            store: open()?,
            transactions,
            evidence: EvidenceStore::load(&journal).step("load evidence")?,
            pool: pool(mirror, &settings, &journal)?,
            toolchain: toolchain(&settings)?,
            cargo: cargo(mirror, &settings, "sandboxed-cargo", &[])?,
            journal,
            snapshots: BTreeMap::new(),
            promoted: BTreeMap::new(),
            settings,
        })
    }

    /// Shadow every subject in order, passing each decision to `decided` as
    /// it is made. A live subject whose branch moved is validated again.
    pub fn run(
        &mut self,
        subjects: Vec<Subject>,
        mut decided: impl FnMut(&Record) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut waiting: VecDeque<(Subject, u32)> = subjects.into_iter().map(|s| (s, 1)).collect();
        let mut running: BTreeMap<JobId, Pending> = BTreeMap::new();
        while !waiting.is_empty() || !running.is_empty() {
            if let Some((subject, round)) = waiting.pop_front() {
                match self.submit(subject, round)? {
                    Ok((job, pending)) => drop(running.insert(job, pending)),
                    Err(record) => decided(&record)?,
                }
            }
            self.pool.step(&mut self.journal).step("step the pool")?;
            let ended: Vec<JobId> = running
                .keys()
                .copied()
                .filter(|job| self.ended(job))
                .collect();
            for job in ended {
                let Some(pending) = running.remove(&job) else {
                    continue;
                };
                let record = self.decide(&job, &pending)?;
                decided(&record)?;
                if !settled(&record) {
                    waiting.push_back((pending.subject, pending.round + 1));
                } else if record.decision == Decision::Promote {
                    self.promoted.insert(record.pr, (job, pending));
                }
            }
            if waiting.is_empty() {
                std::thread::sleep(POLL);
            }
        }
        Ok(())
    }

    /// What pull request `pr` was validated as, if this run decided to promote it.
    pub fn passed(&mut self, pr: u64) -> Result<Option<Passed<'_>>, Error> {
        let Some((job, pending)) = self.promoted.get(&pr) else {
            return Ok(None);
        };
        let evidence = self
            .evidence
            .latest(&self.journal, &pending.inputs)
            .step("read evidence")?;
        Ok(evidence.map(|evidence| Passed {
            job: *job,
            group: &pending.group,
            inputs: &pending.inputs,
            evidence,
            logs: self.evidence.logs(&self.journal),
        }))
    }

    /// The mirror's own ref that stands for the branch in one plan.
    fn pinned(&self, pr: u64) -> String {
        match &self.settings.branch {
            Some(branch) => format!("refs/heads/{branch}"),
            None => format!("refs/heads/shadow/pr-{pr}"),
        }
    }

    fn ended(&self, job: &JobId) -> bool {
        self.pool
            .coordinator()
            .job(job)
            .is_none_or(|j| j.phase.is_terminal() || matches!(j.phase, Phase::Verified { .. }))
    }

    /// Prepare one subject and queue its validation. A failure that belongs to
    /// this subject is its record, so one odd pull request does not end the run.
    fn submit(
        &mut self,
        subject: Subject,
        round: u32,
    ) -> Result<Result<(JobId, Pending), Box<Record>>, Error> {
        let (started_ms, started) = (now_ms()?, Instant::now());
        let base = match &subject.base {
            Some(base) => base.clone(),
            None => self.mirror.tip()?,
        };
        let rules = rules(&self.settings.inert);
        let record = |fit, decision| {
            let decided_ms = started_ms + millis(started.elapsed());
            Box::new(Record {
                pr: subject.pr,
                head: subject.head.clone(),
                base: base.clone(),
                live: subject.base.is_none(),
                round,
                fit,
                selection: Selection::default(),
                paths: Vec::new(),
                checks: Vec::new(),
                started_ms,
                decided_ms,
                prepare_ms: decided_ms - started_ms,
                queue_ms: 0,
                run_ms: 0,
                decision,
                queued_at: subject.queued_at,
                merged_at: subject.merged_at,
                gate: subject.gate.clone(),
                rules: Some(rules.clone()),
            })
        };
        let (fit, proposal) = match self.fit(&subject, &base) {
            Ok((fit, Some(proposal))) => (fit, proposal),
            Ok((fit, None)) => return Ok(Err(record(fit, Decision::Conflict))),
            Err(e) => return Ok(Err(record(Fit::Exact, Decision::Error(e.to_string())))),
        };
        match self.bind(&subject, &base, &proposal) {
            Err(e) => Ok(Err(record(fit, Decision::Error(e.to_string())))),
            Ok((job, bound)) => {
                let submitted_ms = now_ms()?;
                let pending = Pending {
                    round,
                    base,
                    fit,
                    paths: bound.paths,
                    selection: bound.selection,
                    candidate: bound.candidate,
                    group: proposal.group,
                    inputs: bound.inputs,
                    started_ms,
                    submitted_ms,
                    prepare_ms: millis(started.elapsed()),
                    subject,
                };
                Ok(Ok((job, pending)))
            }
        }
    }

    /// Plan the pull request on `base`; where exact application refuses it,
    /// plan Git's merge of it, as if its author had rebased.
    fn fit(&self, subject: &Subject, base: &str) -> Result<(Fit, Option<Box<Proposal>>), Error> {
        self.mirror.fetch_pull(subject.pr, &subject.head)?;
        self.mirror.pin(&self.pinned(subject.pr), base)?;
        let squashed = self.mirror.squash(base, &subject.head)?;
        let path = match self.plan(subject.pr, base, &squashed)? {
            Planned::Fits(p) => return Ok((Fit::Exact, Some(p))),
            Planned::Refused { path } => path,
        };
        let Some(rebased) = self.mirror.rebased(base, &subject.head)? else {
            return Ok((Fit::Conflict { path }, None));
        };
        match self.plan(subject.pr, base, &rebased)? {
            Planned::Fits(p) => Ok((Fit::Rebased { path }, Some(p))),
            Planned::Refused { path } => {
                Err(format!("a rebased change is refused at {path}")).step("plan a rebased change")
            }
        }
    }

    /// Publish `commit` as a change, define its transaction and plan it.
    fn plan(&self, pr: u64, base: &str, commit: &str) -> Result<Planned, Error> {
        let mut objects = GitCli::open(self.mirror.dir()).step("open the mirror")?;
        let imported = continuum_git::import_commit(
            &mut objects,
            self.repository.as_str(),
            &oid(commit)?,
            &[format!("{}#{pr}", self.repository)],
        )
        .step("import")?;
        let change = imported.change.publish().step("publish")?;
        self.store.publish(&change).step("publish")?;

        let branch = Branch::new(self.pinned(pr)).step("branch")?;
        let target = Target {
            repository: self.repository.clone(),
            branch: branch.clone(),
            base: oid(base)?,
        };
        let membership =
            Membership::new(target, vec![change.id().clone()], Vec::new()).step("membership")?;
        let manifest = Manifest::new(
            membership,
            [CheckName::new("shadow").step("check name")?],
            [PolicyRef::new(format!("policy:{}@{}", POLICY.0, POLICY.1)).step("policy")?],
        )
        .step("manifest")?;
        let id = TransactionId::new(format!("pr-{pr}")).step("transaction id")?;
        let version = self.define(&id, &manifest)?;
        let mut plan = continuum_planner::plan(
            &self.auth,
            &self.transactions,
            &self.store,
            self.mirror.dir(),
            &self.repository,
            &branch,
            &[(id, version)],
            None,
        )
        .step("plan")?;
        if let Some(proposal) = plan.proposals.pop() {
            return Ok(Planned::Fits(Box::new(proposal)));
        }
        match plan.blocked.pop().map(|b| b.block) {
            Some(Block::Conflict { path, .. }) => Ok(Planned::Refused {
                path: String::from_utf8_lossy(path.as_bytes()).into_owned(),
            }),
            other => Err(format!("blocked: {other:?}")).step("plan"),
        }
    }

    fn define(&self, id: &TransactionId, manifest: &Manifest) -> Result<Version, Error> {
        let latest = self
            .transactions
            .latest(&self.auth, &self.repository, id)
            .ok();
        let expected = match &latest {
            Some(r) if r.digest == manifest.digest() => return Ok(r.version),
            Some(r) => ExpectedVersion::Exactly(r.version),
            None => ExpectedVersion::Absent,
        };
        let key =
            IdempotencyKey::new(format!("{id}-{}", manifest.digest())).step("idempotency key")?;
        self.transactions
            .define(&self.auth, &key, id, manifest, expected)
            .map(|r| r.version)
            .step("define the transaction")
    }

    /// Materialize the proposal, choose its checks and queue the validation.
    fn bind(
        &mut self,
        subject: &Subject,
        base: &str,
        proposal: &Proposal,
    ) -> Result<(JobId, Bound), Error> {
        let group = &proposal.group;
        let repo = self.mirror.dir();
        let materialized = continuum_group::materialize(
            &self.auth,
            &self.transactions,
            &self.store,
            repo,
            &self.settings.work.join("scratch"),
            group,
        )
        .step("materialize")?;
        let provenance = materialized.provenance().clone();
        let candidate = materialized.candidate().clone();
        let lock = std::fs::read(materialized.path().join("Cargo.lock"));
        materialized.remove().step("remove the candidate")?;
        let lock = Lock::of("Cargo.lock", &lock.step("read Cargo.lock")?).step("lock")?;
        let closure =
            continuum_group::resolve(&self.auth, &self.transactions, &self.store, repo, group)
                .step("resolve the closure")?;
        let modifications: Vec<Modification> = closure
            .members()
            .iter()
            .flat_map(|c| c.manifest().modifications().to_vec())
            .collect();
        let tree = continuum_git::hex(&candidate.tree);
        let commit = self.mirror.commit(&tree, base)?;
        let scope = self.scope(base, &commit, &modifications)?;

        let strategy = Strategy::new("exact-path", &candidate.git_version).step("strategy")?;
        let application = Attempt::begin(&closure, strategy, self.auth.principal().clone())
            .finish(
                &candidate.base_revision,
                Report::Applied {
                    tree: candidate.tree.clone(),
                    evidence: Vec::new(),
                },
            )
            .step("record the application")?;
        let requirements = Requirements {
            toolchain: self.toolchain.clone(),
            tools: Vec::new(),
            environment: environment(&self.settings, &tree)?,
            policy: CheckPolicy::new(POLICY.0, POLICY.1).step("policy")?,
            scope: scope.plan.scope(),
            checks: checks(&self.cargo_for(&scope.plan)?, self.settings.timeout, &scope)?,
            max_log_bytes: MAX_LOG,
        };
        let inputs = Inputs::bind(&application, &candidate, lock, requirements)
            .and_then(|i| i.in_group(&provenance))
            .step("bind inputs")?;

        Groups::load(&self.journal)
            .and_then(|mut all| all.record(&mut self.journal, group))
            .step("journal the group")?;
        Applications::load(&self.journal)
            .and_then(|mut all| all.record(&mut self.journal, &application))
            .step("journal the application")?;
        let workstream = Workstream::new(&format!("pr-{}", subject.pr)).step("workstream")?;
        let task = Task {
            closure,
            inputs: inputs.clone(),
        };
        let job = self
            .pool
            .submit(&mut self.journal, task, Admission::slot(workstream))
            .step("submit")?;
        let bound = Bound {
            paths: modifications
                .iter()
                .map(|m| String::from_utf8_lossy(m.path.as_bytes()).into_owned())
                .collect(),
            selection: scope.selection,
            candidate,
            inputs,
        };
        Ok((job, bound))
    }

    /// The `cargo` for a plan's checks. A full plan and one that left nothing
    /// out get the exact checkout. Any other gets a wrapper of its own that
    /// hides the folders it relies on; its name and the scope hold the plan's
    /// digest, so its evidence stands for nothing else.
    fn cargo_for(&self, plan: &Plan) -> Result<PathBuf, Error> {
        if plan.ignored().is_empty() {
            return Ok(self.cargo.clone());
        }
        let digest: String = plan.digest().iter().map(|b| format!("{b:02x}")).collect();
        let name = format!("sandboxed-cargo-{digest}");
        cargo(self.mirror, &self.settings, &name, plan.ignored())
    }

    /// The declared folders that hold only notes at every one of `commits`.
    /// Any other counts as undeclared, so a change to it validates everything.
    fn notes(&self, commits: [&str; 2]) -> Result<Inert, Error> {
        if self.settings.isolation == Isolation::Trusted {
            return Ok(Inert::default());
        }
        let mut held = BTreeSet::new();
        for folder in self.settings.inert.folders() {
            if self.mirror.only_notes(commits[0], folder)?
                && self.mirror.only_notes(commits[1], folder)?
            {
                held.insert(folder);
            }
        }
        Ok(self.settings.inert.filtered(|f| held.contains(f)))
    }

    /// The members to validate, from Cargo metadata at the base and candidate.
    fn scope(
        &mut self,
        base: &str,
        candidate: &str,
        modifications: &[Modification],
    ) -> Result<Scope, Error> {
        let before = match self.snapshots.get(base) {
            Some(s) => s.clone(),
            None => self.observe(base)?,
        };
        self.snapshots.insert(base.to_owned(), before.clone());
        let after = self.observe(candidate)?;
        let evidence = continuum_deps::attribute(before.clone(), after.clone(), modifications);
        let plan = continuum_affected::plan_ignoring(&evidence, &self.notes([base, candidate])?);

        let unowned: BTreeSet<_> = evidence
            .paths
            .iter()
            .filter(|p| p.status == Status::Unknown)
            .map(|p| p.path.clone())
            .collect();
        let owned: Vec<Modification> = modifications
            .iter()
            .filter(|m| !unowned.contains(&m.path))
            .cloned()
            .collect();
        let narrow = continuum_affected::plan(&continuum_deps::attribute(before, after, &owned));
        let members: BTreeSet<&str> = plan.members().iter().map(String::as_str).collect();
        let owners = evidence
            .paths
            .iter()
            .filter_map(|p| p.package.as_deref())
            .filter(|p| members.contains(p))
            .map(str::to_owned)
            .collect();
        Ok(Scope {
            selection: Selection {
                full: match plan.selection() {
                    Members::Full(why) => Some(reason(why)),
                    Members::Affected(_) => None,
                },
                members: plan.members().len(),
                selected: plan.selected().len(),
                owned_only: match narrow.selection() {
                    Members::Full(_) => None,
                    Members::Affected(chosen) => Some(chosen.len()),
                },
            },
            plan,
            owners,
        })
    }

    /// Cargo metadata at `commit`. The checkout's locked dependencies are
    /// downloaded too, because the checks run offline.
    fn observe(&self, commit: &str) -> Result<Snapshot, Error> {
        self.mirror.checkout(commit, |dir| {
            // This one has the network, so it runs where Cargo does not find
            // the checkout's own configuration, and without the caller's
            // credentials.
            let network = NETWORK
                .iter()
                .filter_map(|n| Some((n, std::env::var_os(n)?)));
            let fetched = Command::new(self.settings.toolchain.join("cargo"))
                .env_clear()
                .envs(common(&self.settings)?)
                .envs(network)
                .args(["fetch", "--locked", "--quiet", "--manifest-path"])
                .arg(dir.join("Cargo.toml"))
                .current_dir(&self.settings.work)
                .output()
                .step("run cargo fetch")?;
            // A lock file the manifests disagree with is the change's fault,
            // and its checks will say so.
            if !fetched.status.success() {
                let why = String::from_utf8_lossy(&fetched.stderr);
                eprintln!("cargo fetch at {commit}: {}", why.trim());
            }
            CargoMetadata::new(&self.cargo)
                .observe(dir, &oid(commit)?)
                .step("read Cargo metadata")
        })
    }

    /// Gate the evidence and check the base, as a promotion would, and stop.
    fn decide(&mut self, job: &JobId, p: &Pending) -> Result<Record, Error> {
        let evidence = self
            .evidence
            .latest(&self.journal, &p.inputs)
            .step("read evidence")?;
        let live = p.subject.base.is_none();
        let logs = self.evidence.logs(&self.journal);
        let decision = match gate(&p.inputs, evidence.as_ref(), &logs) {
            Err(_) if evidence.is_none() => {
                let phase = self.pool.coordinator().job(job).map(|j| &j.phase);
                Decision::Error(format!("no evidence: {phase:?}"))
            }
            Err(refusal) => Decision::Refuse(format!("{refusal:?}")),
            Ok(_) if live => {
                self.mirror.tip()?;
                let reference = self.mirror.observed();
                match check_expected_base(self.mirror.dir(), &reference, &p.candidate)
                    .step("check the base")?
                {
                    BaseCheck::Current => Decision::Promote,
                    BaseCheck::Moved { actual } => Decision::Stale {
                        tip: continuum_git::hex(&actual),
                    },
                }
            }
            Ok(_) => Decision::Promote,
        };
        let results = evidence.as_ref().map_or(&[][..], |e| e.results());
        for failed in results.iter().filter(|r| r.status != Ended::Passed) {
            if let Some(bytes) = logs.read(&failed.log).step("read a log")? {
                let dir = self.settings.work.join("failed");
                std::fs::create_dir_all(&dir).step("keep a failed log")?;
                let name = format!("pr-{}-{}-{}.log", p.subject.pr, p.round, failed.name);
                std::fs::write(dir.join(name), bytes).step("keep a failed log")?;
            }
        }
        let (queue_ms, run_ms) = self.times(job, p.submitted_ms)?;
        Ok(Record {
            pr: p.subject.pr,
            head: p.subject.head.clone(),
            base: p.base.clone(),
            live,
            round: p.round,
            fit: p.fit.clone(),
            selection: p.selection.clone(),
            paths: p.paths.clone(),
            checks: results
                .iter()
                .map(|r| Checked {
                    name: r.name.clone(),
                    passed: r.status == Ended::Passed,
                    ms: r.elapsed_ms,
                    peak_bytes: r.usage.peak_bytes.ok().map(|b| b.get()),
                })
                .collect(),
            started_ms: p.started_ms,
            decided_ms: now_ms()?,
            prepare_ms: p.prepare_ms,
            queue_ms,
            run_ms,
            decision,
            queued_at: p.subject.queued_at,
            merged_at: p.subject.merged_at,
            gate: p.subject.gate.clone(),
            rules: Some(rules(&self.settings.inert)),
        })
    }

    /// Slot wait and attempt time of `job`, from the journaled admissions.
    fn times(&self, job: &JobId, submitted_ms: u64) -> Result<(u64, u64), Error> {
        let (mut admitted, mut released) = (submitted_ms, submitted_ms);
        let all = records(&self.journal).step("read admissions")?;
        for r in all.iter().filter(|r| r.job == *job) {
            match r.scheduled {
                Scheduled::Admitted { .. } => admitted = r.at.0,
                Scheduled::Released(_) => released = r.at.0,
                Scheduled::Deferred { .. } | Scheduled::Blocked { .. } => {}
            }
        }
        Ok((
            admitted.saturating_sub(submitted_ms),
            released.saturating_sub(admitted),
        ))
    }
}

/// What a submitted validation is bound to.
struct Bound {
    paths: Vec<String>,
    selection: Selection,
    candidate: Candidate,
    inputs: Inputs,
}

/// The affected plan and the members that own a changed path.
struct Scope {
    selection: Selection,
    plan: Plan,
    owners: BTreeSet<String>,
}

/// Policy `shadow@3`: formatting of the workspace, a type check of every
/// target of the selected members, and the tests of the members the change
/// touches. One Cargo call per check, so a full scope stays affordable.
fn checks(cargo: &Path, timeout: Duration, scope: &Scope) -> Result<Vec<Check>, Error> {
    let cargo = utf8(cargo)?;
    let check = |name: &str, args: &[&str]| {
        let argv: Vec<&str> = [cargo].into_iter().chain(args.iter().copied()).collect();
        Check::new(name, &argv, timeout).step("check")
    };
    let mut selected = vec!["check", "--locked", "--offline", "--all-targets"];
    match scope.plan.selection() {
        Members::Full(_) => selected.push("--workspace"),
        Members::Affected(chosen) => {
            selected.extend(chosen.keys().flat_map(|m| ["-p", m.as_str()]))
        }
    }
    let mut out = vec![
        check("fmt", &["fmt", "--all", "--", "--check"])?,
        check("check", &selected)?,
    ];
    if !scope.owners.is_empty() {
        let mut test = vec!["test", "--locked", "--offline", "--no-fail-fast"];
        test.extend(scope.owners.iter().flat_map(|m| ["-p", m.as_str()]));
        out.push(check("test", &test)?);
    }
    Ok(out)
}

/// Rustup's home and, on Windows, what the MSVC linker needs.
const PASSED_ON: [&str; 13] = [
    "COMSPEC",
    "LOCALAPPDATA",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
    "ProgramData",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramW6432",
    "RUSTUP_HOME",
    "SYSTEMROOT",
    "TEMP",
    "TMP",
    "WINDIR",
];

/// How to reach the network here, for downloading dependencies only.
const NETWORK: [&str; 9] = [
    "CARGO_HTTP_CAINFO",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "NO_PROXY",
    "SSL_CERT_DIR",
    "SSL_CERT_FILE",
    "http_proxy",
    "https_proxy",
    "no_proxy",
];

/// The checks' whole environment: [`common`] and a target directory per
/// candidate tree.
fn environment(settings: &Settings, tree: &str) -> Result<Vec<(String, String)>, Error> {
    let target = settings.work.join(format!("target-{tree}"));
    let mut out = common(settings)?;
    out.push((TARGET.to_owned(), utf8(&target)?.to_owned()));
    Ok(out)
}

/// The observed repository's CI settings, with its toolchain first on `PATH`.
fn common(settings: &Settings) -> Result<Vec<(String, String)>, Error> {
    let inherited = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(
        std::iter::once(settings.toolchain.clone()).chain(std::env::split_paths(&inherited)),
    )
    .step("build PATH")?;
    let path = path.into_string().map_err(|_| "PATH is not UTF-8");
    let tool = |name: &str| Ok::<_, Error>(utf8(&settings.toolchain.join(name))?.to_owned());
    let mut out = vec![
        ("PATH".to_owned(), path.step("build PATH")?),
        ("RUSTC".to_owned(), tool("rustc")?),
        ("RUSTDOC".to_owned(), tool("rustdoc")?),
        ("HOME".to_owned(), utf8(&settings.home)?.to_owned()),
        ("USERPROFILE".to_owned(), utf8(&settings.home)?.to_owned()),
        (
            "CARGO_HOME".to_owned(),
            utf8(&settings.home.join(".cargo"))?.to_owned(),
        ),
        ("CARGO_INCREMENTAL".to_owned(), "0".to_owned()),
        ("CARGO_PROFILE_DEV_DEBUG".to_owned(), "0".to_owned()),
        ("NEXUS_NO_KEYRING".to_owned(), "1".to_owned()),
    ];
    for name in PASSED_ON {
        if let Ok(value) = std::env::var(name) {
            out.push((name.to_owned(), value));
        }
    }
    Ok(out)
}

/// The `cargo` that runs over a pull request's code, with `hidden` folders of
/// the checkout shown empty.
fn cargo(
    mirror: &Mirror,
    settings: &Settings,
    name: &str,
    hidden: &[String],
) -> Result<PathBuf, Error> {
    if settings.isolation == Isolation::Trusted {
        return Ok(settings.toolchain.join("cargo"));
    }
    let path = settings.work.join(name);
    let view = View {
        toolchain: &settings.toolchain,
        mirror: &std::fs::canonicalize(mirror.dir()).step("find the mirror")?,
        home: &settings.home,
        environment: &common(settings)?,
        hidden,
    };
    sandbox::install(&path, &view)?;
    Ok(path)
}

fn toolchain(settings: &Settings) -> Result<Toolchain, Error> {
    let rustc = settings.toolchain.join("rustc");
    let out = Command::new(&rustc)
        .arg("-V")
        .output()
        .step("run rustc -V")?;
    let version = String::from_utf8(out.stdout).step("read rustc -V")?;
    let probe =
        Check::new("probe", &[utf8(&rustc)?, "-V"], Duration::from_secs(60)).step("probe")?;
    Toolchain::new(probe, version.trim()).step("toolchain")
}

fn pool(mirror: &Mirror, settings: &Settings, journal: &Journal) -> Result<Pool, Error> {
    let coordinator =
        Coordinator::load(journal, Box::new(SystemClock)).step("load the coordinator")?;
    let limits = Capabilities {
        max_checks: 8,
        max_process: settings.timeout,
        max_log_bytes: MAX_LOG,
    };
    let workers = (1..=settings.slots)
        .map(|n| {
            let name = Name::new(format!("shadow-{n}"))
                .ok_or("invalid name")
                .step("worker name")?;
            Ok(Arc::new(Warm {
                inner: LocalWorker::new(name, mirror.dir(), limits),
                seed: settings.seed.clone(),
            }) as Arc<dyn Worker>)
        })
        .collect::<Result<Vec<_>, Error>>()?;
    let config = Config {
        max_attempts: 1,
        allowance: Duration::from_secs(600),
        policy: Policy {
            validation: Resources {
                cpu_millis: u64::MAX,
                memory_mib: u64::MAX,
                disk_mib: u64::MAX,
                slots: settings.slots,
            },
            development: Resources::ZERO,
            // First come, first served: nothing here has a priority yet.
            aging_step_ms: 60_000,
            starvation_ms: u64::MAX,
            workstream_slots: 1,
            max_waiting: 256,
        },
    };
    Pool::new(
        journal,
        coordinator,
        workers,
        &settings.work.join("pool"),
        config,
    )
    .step("start the pool")
}

/// Why every member is validated, readable in a record.
fn reason(why: &Fallback) -> String {
    let text = |p: &GitPath| String::from_utf8_lossy(p.as_bytes()).into_owned();
    match why {
        Fallback::Unknown(_, path) => format!("no member owns {}", text(path)),
        Fallback::WorkspaceInput(_, path) => format!("workspace input {}", text(path)),
        other => format!("{other:?}"),
    }
}

fn oid(hex: &str) -> Result<GitObjectId, Error> {
    let format = if hex.len() == 64 { 2 } else { 1 };
    GitObjectId::from_hex(format, hex).step("object id")
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

fn now_ms() -> Result<u64, Error> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(millis)
        .step("read the clock")
}
