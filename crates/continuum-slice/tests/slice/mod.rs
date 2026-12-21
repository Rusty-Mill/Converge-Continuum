//! The M4 vertical slice harness (Mill Board #918).
//!
//! One isolated instance per run, in its own temporary directory: a real Git
//! repository holding a small Cargo workspace, a bare remote, a change store,
//! transactions, one journal shared by the coordinator, scheduler, evidence
//! store, authority and promotions, a local worker pool and a fixture Mill
//! Board served over MCP. Agents are outside Converge: they commit to Git and
//! work their cards; Converge imports, plans, validates, authorizes and
//! promotes. See `docs/m4-slice-v1.md`.
// The test binary and the example use different subsets.
#![allow(dead_code)]

#[path = "../../../continuum-board/tests/support/fixture.rs"]
pub mod mill;
#[path = "../../../continuum-worktree/tests/support/mod.rs"]
pub mod support;

use continuum_affected::{Fallback, Selection, Template};
use continuum_api::{ChangeApi, LocalCommandLog};
use continuum_application::{Attempt, Report as Applied, Strategy};
use continuum_authority::{
    Authority, Branch, Clock as AuthorityClock, Grant, GrantId, Level, Millis as AuthorityMillis,
    Permit, Policy, Target,
};
use continuum_board::{
    Actor, Board, Card, CardId, ColumnId, CommentKind, Credentials, McpBoard, report,
};
use continuum_closure::Closure;
use continuum_coordinator::{Coordinator, JobId, Name, Phase as JobPhase, SystemClock};
use continuum_deps::CargoMetadata;
use continuum_git::GitCli;
use continuum_group::{Group, Provenance};
use continuum_journal::Journal;
use continuum_kernel::{GitObjectId, PublishedChange};
use continuum_planner::{Plan, Proposal};
use continuum_ports::{
    AuthContext, EvidenceRef, ExpectedVersion, IdempotencyKey, Permission, Principal, RepositoryId,
    TransactionId, Version,
};
use continuum_promotion::{
    Cas, GitRemote, OperationId, Phase, Preparation, PromotionError, Promotions, Remote,
    RemoteError, RetryPolicy,
};
use continuum_store::{ChangeStore, LocalChangeStore};
use continuum_transaction::{CheckName, Manifest, Membership, PolicyRef, Transactions};
use continuum_validation::{
    Artifacts, Evidence, EvidenceStore, Inputs, Lock, LogRef, Policy as CheckPolicy, Requirements,
    Toolchain,
};
use continuum_worker::{
    Admission, Capabilities, Config, LocalWorker, Policy as Admit, Pool, Record, Resources,
    Scheduled, Task, Worker, Workstream, records,
};
use std::collections::{BTreeMap, BTreeSet};
use std::num::{NonZeroU8, NonZeroU32};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};
use support::{KEY, Repo, put};

type Api = ChangeApi<LocalChangeStore, LocalCommandLog>;

const MINUTES: Duration = Duration::from_secs(600);

pub const BUILDER: &str = "agent:builder";
pub const TESTER: &str = "agent:tester";
pub const RIVAL: &str = "agent:rival";
/// Issues grants; a person, not an agent.
pub const LEAD: &str = "human:lead";
/// The independent reviewer who approves grants.
pub const REVIEWER: &str = "human:reviewer";

pub const FEATURE_CARD: &str = "5a1ce000-0000-4000-8000-000000000918";
pub const RIVAL_CARD: &str = "5a1ce000-0000-4000-8000-000000000919";

pub const FEATURE: &str = "T-feature";
pub const RIVAL_TX: &str = "T-rival";

const ROOT: &str = "[workspace]\nmembers = [\"kernel\", \"app\", \"tool\"]\nresolver = \"2\"\n";
const KERNEL_LIB: &str = "pub fn value() -> u32 {\n    1\n}\n";
const APP_LIB: &str = "pub fn app() -> u32 {\n    kernel::value() + 1\n}\n";
const TOOL_LIB: &str = "pub fn tool() -> u32 {\n    7\n}\n";
/// The builder's change: the tool now returns 8.
pub const TOOL_EIGHT: &str = "pub fn tool() -> u32 {\n    8\n}\n";
/// The tester's change: a test that pins the builder's behaviour.
pub const TOOL_TEST: &str = "#[test]\nfn eight() {\n    assert_eq!(tool::tool(), 8);\n}\n";
/// The rival's change of the same function.
pub const TOOL_NINE: &str = "pub fn tool() -> u32 {\n    9\n}\n";

fn manifest_toml(name: &str, deps: &[&str]) -> String {
    let mut text = format!(
        "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\npublish = false\n\n[dependencies]\n"
    );
    for dep in deps {
        text.push_str(&format!("{dep} = {{ path = \"../{dep}\" }}\n"));
    }
    text
}

fn cargo() -> PathBuf {
    PathBuf::from(std::env::var_os("CARGO").expect("cargo sets CARGO"))
}

/// The toolchain's own `rustc` or `rustdoc` beside its `cargo`, so no rustup
/// proxy or toolchain file decides which one the checks use (doctests of a
/// member with dependencies need the same compiler that built them).
fn tool_path(name: &str) -> PathBuf {
    cargo().with_file_name(format!("{name}{}", std::env::consts::EXE_SUFFIX))
}

fn path_str(path: &Path) -> &str {
    path.to_str().expect("utf-8 path")
}

pub fn who(name: &str) -> Principal {
    Principal::new(name).expect("principal")
}

pub fn repository() -> RepositoryId {
    RepositoryId::new(KEY).expect("repository")
}

fn name(text: &str) -> Name {
    Name::new(text).expect("name")
}

fn card_id(text: &str) -> CardId {
    CardId::parse(text).expect("card id")
}

fn column(text: &str) -> ColumnId {
    ColumnId::parse(text).expect("column")
}

/// Every permission Converge itself needs on the repository.
fn converge() -> AuthContext {
    AuthContext::new(
        who("converge:planner"),
        [
            (Permission::ReadChanges, repository()),
            (Permission::DefineTransactions, repository()),
            (Permission::AssessIntegration, repository()),
        ],
    )
}

/// An agent asking to promote.
fn promoter(actor: &str) -> AuthContext {
    AuthContext::new(who(actor), [(Permission::Promote, repository())])
}

fn person(name: &str) -> AuthContext {
    AuthContext::new(who(name), None)
}

struct AuthorityTime;

impl AuthorityClock for AuthorityTime {
    fn now(&self) -> AuthorityMillis {
        AuthorityMillis(1_000)
    }
}

type Mcp = rusty_mcp_client_native::Client<rusty_mcp_client_native::StdioTransport>;

/// One agent's connection to the fixture Mill Board.
pub struct Desk {
    pub board: McpBoard<Mcp>,
    pub card: Card,
}

impl Desk {
    /// Connect as `agent`, claim `card`, start it, and claim it again (the
    /// move drops the claim, as on the live board).
    fn start(mill: &mill::Fixture, agent: &str, card: &str) -> Self {
        let actor = Actor::parse(agent).expect("actor");
        let creds = Credentials {
            agent_id: agent.into(),
            agent_key: format!("{agent}-key"),
        };
        let mut board =
            McpBoard::connect(mill::client(mill), actor, Some(creds)).expect("board adapter");
        let card = board.card(&card_id(card)).expect("read card");
        let card = board.claim(&card.seen()).expect("claim");
        let card = board
            .move_to(&card.seen(), &column("building"))
            .expect("start");
        let card = board.claim(&card.seen()).expect("re-claim");
        Self { board, card }
    }

    pub fn comment(&mut self, kind: CommentKind, text: &str) {
        self.card = self
            .board
            .comment(&self.card.seen(), kind, text)
            .expect("comment");
    }

    /// Report a settled job on the card, as `continuum-board` words it.
    pub fn report(&mut self, coordinator: &Coordinator, job: &JobId) {
        let job = coordinator.job(job).expect("job");
        let (kind, text) = report(job).expect("settled job");
        self.comment(kind, &text);
    }

    pub fn hand_off(&mut self) {
        self.card = self
            .board
            .move_to(&self.card.seen(), &column("v_and_ving"))
            .expect("hand off");
    }
}

/// The real Git remote, counting the updates sent. With `lose_reply`, an
/// update that reached the remote reports an unknown outcome instead, as when
/// the connection drops after sending.
pub struct Wire {
    pub inner: GitRemote,
    pub sent: usize,
    pub lose_reply: bool,
}

impl Remote for Wire {
    fn repository(&self) -> &RepositoryId {
        self.inner.repository()
    }
    fn read(&mut self, branch: &Branch) -> Result<Option<GitObjectId>, RemoteError> {
        self.inner.read(branch)
    }
    fn compare_and_swap(
        &mut self,
        branch: &Branch,
        expected: &GitObjectId,
        new: &GitObjectId,
    ) -> Cas {
        self.sent += 1;
        match self.inner.compare_and_swap(branch, expected, new) {
            Cas::Updated if self.lose_reply => Cas::Unknown("connection reset after send".into()),
            other => other,
        }
    }
    fn lands(
        &mut self,
        head: &GitObjectId,
        base: &GitObjectId,
        candidate: &GitObjectId,
    ) -> Result<bool, RemoteError> {
        self.inner.lands(head, base, candidate)
    }
}

/// Logs read out of the journal once, so the gate inside
/// `Promotions::prepare` can read them while the journal is borrowed mutably.
/// The gate still verifies every byte against the evidence.
struct Logs(BTreeMap<[u8; 32], Vec<u8>>);

impl Logs {
    fn of(store: &EvidenceStore, journal: &Journal, evidence: &Evidence) -> Self {
        let source = store.logs(journal);
        let mut logs = BTreeMap::new();
        for result in evidence.results() {
            if let Some(bytes) = source.read(&result.log).expect("read log") {
                logs.insert(result.log.sha256, bytes);
            }
        }
        Self(logs)
    }
}

impl Artifacts for Logs {
    fn read(&self, log: &LogRef) -> std::io::Result<Option<Vec<u8>>> {
        Ok(self.0.get(&log.sha256).cloned())
    }
}

/// One proposal made ready for validation: its group's exact candidate, the
/// affected-scope plan for it and the inputs bound to both.
#[derive(Clone)]
pub struct Validation {
    pub group: Group,
    pub provenance: Provenance,
    pub closure: Closure,
    /// The candidate commit: the group's tree on the base.
    pub candidate: GitObjectId,
    /// The affected-scope plan the checks came from; `None` when the caller
    /// stated the requirements itself.
    pub affected: Option<continuum_affected::Plan>,
    pub inputs: Inputs,
}

/// A proposal's group materialized on the base: everything validation inputs
/// bind to except the requirements.
pub struct Materialized {
    pub group: Group,
    pub provenance: Provenance,
    pub closure: Closure,
    pub candidate: GitObjectId,
    tree: continuum_worktree::Candidate,
    application: continuum_application::Application,
    modifications: Vec<continuum_kernel::Modification>,
}

/// How the pool is built: validation slots, attempts, the lease allowance and
/// how each local worker is wrapped (fault injection; [`Setup::local`] wraps
/// nothing).
#[derive(Clone, Copy)]
pub struct Setup {
    pub slots: u32,
    pub max_attempts: u8,
    pub allowance: Duration,
    pub wrap: fn(LocalWorker) -> Arc<dyn Worker>,
}

impl Setup {
    /// The M4 slice's pool: `slots` slots, one attempt, a five-minute allowance.
    pub fn local(slots: u32) -> Self {
        Self {
            slots,
            max_attempts: 1,
            allowance: Duration::from_secs(300),
            wrap: |w| Arc::new(w),
        }
    }
}

impl Validation {
    pub fn task(&self) -> Task {
        Task {
            closure: self.closure.clone(),
            inputs: self.inputs.clone(),
        }
    }

    pub fn check_names(&self) -> BTreeSet<String> {
        self.inputs
            .checks()
            .iter()
            .map(|c| c.name().to_owned())
            .collect()
    }
}

/// The whole instance. Dropping it removes every file.
pub struct Slice {
    pub repo: Repo,
    pub remote_dir: PathBuf,
    pub store: LocalChangeStore,
    pub txs: Transactions<Api>,
    pub journal: Journal,
    pub pool: Pool,
    pub authority: Authority,
    pub promotions: Promotions,
    pub mill: mill::Fixture,
    pub lock: Vec<u8>,
    pub main: String,
    templates: Vec<Template>,
    setup: Setup,
    workers: Vec<Arc<dyn Worker>>,
}

impl Slice {
    /// `slots` validation slots shared by two local workers.
    pub fn new(slots: u32) -> Self {
        Self::with(Setup::local(slots))
    }

    /// An instance whose pool is built as `setup` says.
    pub fn with(setup: Setup) -> Self {
        let repo = Repo::new();
        let files = base_files(&repo.root);
        let entries: Vec<_> = files.iter().map(|(p, b)| put("100644", p, b)).collect();
        let main = repo.commit(None, &entries);
        repo.set_main(&main);
        let lock = files
            .iter()
            .find(|(p, _)| p == "Cargo.lock")
            .map(|(_, b)| b.clone())
            .expect("lock");

        let remote_dir = repo.root.join("remote.git");
        support::run(
            &repo.root,
            &["init", "--quiet", "--bare", "remote.git"],
            b"",
            None,
        )
        .expect("init remote");
        repo.git(
            &[
                "push",
                "--quiet",
                path_str(&remote_dir),
                "main:refs/heads/main",
            ],
            b"",
        );

        let store = LocalChangeStore::open(repo.root.join("store")).expect("store");
        let api = ChangeApi::new(
            LocalChangeStore::open(repo.root.join("store")).expect("store"),
            LocalCommandLog::open(repo.root.join("log")).expect("log"),
        );
        let txs = Transactions::open(repo.root.join("transactions"), api)
            .expect("transactions")
            .0;
        let journal = Journal::open(repo.root.join("journal")).expect("journal").0;
        let workers: Vec<Arc<dyn Worker>> = ["worker-1", "worker-2"]
            .into_iter()
            .map(|n| (setup.wrap)(LocalWorker::new(name(n), &repo.dir(), capabilities())))
            .collect();
        let pool = new_pool(&repo, &journal, &setup, &workers);
        let authority = Authority::load(&journal, Box::new(AuthorityTime)).expect("authority");
        let promotions = Promotions::load(&journal, retries()).expect("promotions");

        let mill = mill::Fixture::default();
        mill.add(FEATURE_CARD, 1918, "ready", &[]);
        mill.add(RIVAL_CARD, 1919, "ready", &[]);

        let template = |name: &str, verb: &str| {
            Template::new(
                name,
                &[path_str(&cargo()), verb, "--offline", "--locked", "--quiet"],
                MINUTES,
            )
            .expect("template")
        };
        let templates = vec![template("check", "check"), template("test", "test")];
        let mut slice = Self {
            repo,
            remote_dir,
            store,
            txs,
            journal,
            pool,
            authority,
            promotions,
            mill,
            lock,
            main,
            templates,
            setup,
            workers,
        };
        slice.install_policy();
        slice
    }

    /// A scoped manual policy: Level `Preparation`, the reviewer and the lead as
    /// approvers, one approval. No Level 3 policy exists here.
    fn install_policy(&mut self) {
        let admins: BTreeSet<_> = ["human:admin", "human:admin2"]
            .iter()
            .map(|n| who(n))
            .collect();
        let v = self
            .authority
            .install(&mut self.journal, &repository(), admins.clone())
            .expect("install");
        let policy = Policy {
            level: Level::Preparation,
            branches: [Branch::new("main").expect("branch")].into(),
            approvers: [LEAD, REVIEWER].iter().map(|n| who(n)).collect(),
            min_approvals: NonZeroU8::MIN,
            admins,
        };
        self.authority
            .change_policy(
                &mut self.journal,
                &person("human:admin"),
                Some(&person("human:admin2")),
                &repository(),
                v,
                policy,
            )
            .expect("policy");
    }

    /// An agent starts work on its card.
    pub fn desk(&self, agent: &str, card: &str) -> Desk {
        Desk::start(&self.mill, agent, card)
    }

    pub fn base(&self) -> GitObjectId {
        self.repo.oid(&self.main)
    }

    /// An agent's own commit on `main`, imported and published. Converge only
    /// reads the agent's commit.
    pub fn publish(&self, files: &[(&str, &str)]) -> (String, PublishedChange) {
        let entries: Vec<_> = files
            .iter()
            .map(|(p, text)| put("100644", p, text.as_bytes()))
            .collect();
        let commit = self.repo.commit(Some(&self.main), &entries);
        let change = self.repo.change(&commit, &[]);
        self.store.publish(&change).expect("publish");
        (commit, change)
    }

    /// Define (or redefine) a transaction of `changes` against the current
    /// base, requiring `checks`.
    pub fn define(&self, id: &str, changes: &[&PublishedChange], checks: &[&str]) -> Version {
        self.define_delivered(id, changes, checks, 1)
    }

    /// [`Slice::define`], with the identical request delivered `times` times;
    /// every delivery must answer the same version.
    pub fn define_delivered(
        &self,
        id: &str,
        changes: &[&PublishedChange],
        checks: &[&str],
        times: usize,
    ) -> Version {
        let target = continuum_transaction::Target {
            repository: repository(),
            branch: planner_branch(),
            base: self.base(),
        };
        let ids: Vec<_> = changes.iter().map(|c| c.id().clone()).collect();
        let manifest = Manifest::new(
            Membership::new(target, ids, Vec::new()).expect("membership"),
            checks.iter().map(|c| CheckName::new(*c).expect("check")),
            [PolicyRef::new("policy:slice@1").expect("policy")],
        )
        .expect("manifest");
        let tx = TransactionId::new(id).expect("transaction");
        let latest = self.txs.latest(&converge(), &repository(), &tx).ok();
        // The same manifest again (a retry on an unchanged head) is the
        // version already defined, not a new request under a used key.
        if let Some(r) = latest.as_ref().filter(|r| r.digest == manifest.digest()) {
            return r.version;
        }
        let expected = match &latest {
            Some(r) => ExpectedVersion::Exactly(r.version),
            None => ExpectedVersion::Absent,
        };
        let key = IdempotencyKey::new(format!("{id}-{}", manifest.digest())).expect("key");
        let versions: BTreeSet<Version> = (0..times.max(1))
            .map(|_| {
                self.txs
                    .define(&converge(), &key, &tx, &manifest, expected)
                    .expect("define")
                    .version
            })
            .collect();
        assert_eq!(
            versions.len(),
            1,
            "a repeated definition answers one version"
        );
        versions.into_iter().next().expect("one version")
    }

    /// Plan the given transaction versions on the branch as it stands.
    pub fn plan(&self, eligible: &[(&str, Version)]) -> Plan {
        let eligible: Vec<_> = eligible
            .iter()
            .map(|(id, v)| (TransactionId::new(*id).expect("transaction"), *v))
            .collect();
        continuum_planner::plan(
            &converge(),
            &self.txs,
            &self.store,
            &self.repo.dir(),
            &repository(),
            &planner_branch(),
            &eligible,
            None,
        )
        .expect("plan")
    }

    /// Materialize `proposal`'s group, plan its affected checks from real
    /// Cargo metadata and bind the validation inputs to that exact candidate.
    pub fn validation(&self, proposal: &Proposal, actor: &str) -> Validation {
        let m = self.materialize(proposal, actor);
        let evidence = continuum_deps::attribute(
            self.observe(&self.base()),
            self.observe(&m.candidate),
            &m.modifications,
        );
        let affected = continuum_affected::plan(&evidence);
        let requirements = Requirements {
            toolchain: toolchain(),
            tools: Vec::new(),
            environment: self.environment(&m.tree.tree),
            policy: CheckPolicy::new("slice", "1").expect("policy"),
            scope: affected.scope(),
            checks: continuum_affected::checks(&affected, &self.templates).expect("checks"),
            max_log_bytes: 1 << 20,
        };
        self.bind(m, requirements, Some(affected))
    }

    /// Materialize `proposal`'s group and bind the inputs to `requirements`,
    /// stated by the caller instead of planned from Cargo metadata.
    pub fn validation_with(
        &self,
        proposal: &Proposal,
        actor: &str,
        requirements: Requirements,
    ) -> Validation {
        let m = self.materialize(proposal, actor);
        self.bind(m, requirements, None)
    }

    /// The group's exact candidate on the base, as a commit, and the
    /// application that produced it.
    pub fn materialize(&self, proposal: &Proposal, actor: &str) -> Materialized {
        let group = proposal.group.clone();
        let materialized = continuum_group::materialize(
            &converge(),
            &self.txs,
            &self.store,
            &self.repo.dir(),
            &self.repo.scratch(),
            &group,
        )
        .expect("materialize");
        let provenance = materialized.provenance().clone();
        let tree = materialized.candidate().clone();
        let path = materialized.path().to_owned();
        if let Err(e) = materialized.remove() {
            self.remove_worktree_again(&path, &format!("{e:?}"));
        }
        let closure = continuum_group::resolve(
            &converge(),
            &self.txs,
            &self.store,
            &self.repo.dir(),
            &group,
        )
        .expect("closure");
        let commit = self.repo.git(
            &[
                "commit-tree",
                &continuum_git::hex(&tree.tree),
                "-p",
                &self.main,
                "-m",
                "candidate",
            ],
            b"",
        );
        let candidate = self.repo.oid(&commit);
        let modifications: Vec<_> = closure
            .members()
            .iter()
            .flat_map(|c| c.manifest().modifications().to_vec())
            .collect();
        let strategy = Strategy::new("exact-path", &tree.git_version).expect("strategy");
        let application = Attempt::begin(&closure, strategy, who(actor))
            .finish(
                &tree.base_revision,
                Applied::Applied {
                    tree: tree.tree.clone(),
                    evidence: Vec::new(),
                },
            )
            .expect("applied");
        Materialized {
            group,
            provenance,
            closure,
            candidate,
            tree,
            application,
            modifications,
        }
    }

    fn bind(
        &self,
        m: Materialized,
        requirements: Requirements,
        affected: Option<continuum_affected::Plan>,
    ) -> Validation {
        let lock = Lock::of("Cargo.lock", &self.lock).expect("lock");
        let inputs = Inputs::bind(&m.application, &m.tree, lock, requirements)
            .expect("bind")
            .in_group(&m.provenance)
            .expect("group");
        Validation {
            group: m.group,
            provenance: m.provenance,
            closure: m.closure,
            candidate: m.candidate,
            affected,
            inputs,
        }
    }

    /// Retry removing a candidate worktree. `git worktree remove` reads every
    /// registered worktree's metadata, so it can fail while a worker thread is
    /// registering another one (seen on Windows CI); any other failure stays
    /// fatal after the retries.
    /// Retry only the sibling-removal race (#1903): git fails reading another
    /// worktree's admin files while that worktree is being removed. Any other
    /// failure, first or on retry, panics with its own message.
    fn remove_worktree_again(&self, path: &Path, first: &str) {
        let raced = |message: &str| message.contains("commondir");
        assert!(raced(first), "remove {}: {first}", path.display());
        for _ in 0..50 {
            std::thread::sleep(Duration::from_millis(50));
            match support::run(
                &self.repo.dir(),
                &["worktree", "remove", "--force", path_str(path)],
                b"",
                None,
            ) {
                Ok(_) => return,
                Err(e) if raced(&e) => continue,
                Err(e) => panic!("remove {} on retry: {e}", path.display()),
            }
        }
        panic!(
            "remove {}: still racing after retries: {first}",
            path.display()
        );
    }

    /// Cargo metadata at `revision`, from a clean detached worktree.
    fn observe(&self, revision: &GitObjectId) -> continuum_deps::Snapshot {
        let hex = continuum_git::hex(revision);
        let dir = self.repo.root.join(format!("observe-{hex}"));
        let git = |args: &[&str]| support::run(&self.repo.dir(), args, b"", None).expect("git");
        git(&[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            path_str(&dir),
            &hex,
        ]);
        let snapshot = CargoMetadata::new(cargo())
            .observe(&dir, revision)
            .expect("observe");
        git(&["worktree", "remove", "--force", path_str(&dir)]);
        snapshot
    }

    /// The checks' environment. Each candidate tree gets its own Cargo target
    /// directory: candidates of one base in separate worktrees can look fresh
    /// to Cargo's mtime fingerprints in a shared one, so one candidate's test
    /// binary would stand in for another's.
    pub fn environment(&self, tree: &GitObjectId) -> Vec<(String, String)> {
        let target = self
            .repo
            .root
            .join(format!("target-{}", continuum_git::hex(tree)));
        let mut environment = vec![
            ("CARGO_TARGET_DIR".to_owned(), path_str(&target).to_owned()),
            ("PATH".to_owned(), std::env::var("PATH").expect("PATH")),
            ("RUSTC".to_owned(), path_str(&tool_path("rustc")).to_owned()),
            (
                "RUSTDOC".to_owned(),
                path_str(&tool_path("rustdoc")).to_owned(),
            ),
        ];
        // Cargo's home and, on Windows, what the MSVC linker needs.
        const PASS: [&str; 16] = [
            "CARGO_HOME",
            "COMSPEC",
            "HOME",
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
            "USERPROFILE",
            "WINDIR",
        ];
        for name in PASS {
            if let Ok(value) = std::env::var(name) {
                environment.push((name.to_owned(), value));
            }
        }
        environment
    }

    /// Submit `validation` to the pool for `workstream`.
    pub fn submit(&mut self, validation: &Validation, workstream: &str) -> JobId {
        self.submit_after(validation, workstream, &[])
    }

    /// Submit `validation`, admitted only once every job in `needs` verified.
    pub fn submit_after(
        &mut self,
        validation: &Validation,
        workstream: &str,
        needs: &[JobId],
    ) -> JobId {
        let mut admission = Admission::slot(Workstream::new(workstream).expect("workstream"));
        admission.needs = needs.iter().copied().collect();
        self.pool
            .submit(&mut self.journal, validation.task(), admission)
            .expect("submit")
    }

    /// Step the pool until every job in `jobs` has run (verified or terminal)
    /// and no worker is busy.
    pub fn settle(&mut self, jobs: &[JobId]) {
        let deadline = Instant::now() + Duration::from_secs(900);
        loop {
            self.pool.step(&mut self.journal).expect("step");
            let done = jobs.iter().all(|id| {
                let phase = &self.pool.coordinator().job(id).expect("job").phase;
                phase.is_terminal() || matches!(phase, JobPhase::Verified { .. })
            });
            if done && self.pool.busy() == 0 {
                return;
            }
            assert!(Instant::now() < deadline, "workers did not finish");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn job_phase(&self, job: &JobId) -> JobPhase {
        self.pool.coordinator().job(job).expect("job").phase.clone()
    }

    pub fn evidence(&self) -> EvidenceStore {
        EvidenceStore::load(&self.journal).expect("evidence store")
    }

    /// The promotion target for a validated group: the exact group definition
    /// travels with the candidate.
    pub fn target(&self, validation: &Validation) -> Target {
        Target {
            repository: repository(),
            branch: Branch::new("main").expect("branch"),
            expected_base: self.base(),
            candidate: validation.candidate.clone(),
            group: validation.group.definition().expect("group definition"),
        }
    }

    /// The lead issues a grant for `actor` to promote exactly `target`.
    pub fn issue(&mut self, target: &Target, actor: &str) -> GrantId {
        let version = self
            .authority
            .policy(&repository())
            .expect("policy")
            .version;
        let grant = Grant {
            target: target.clone(),
            actor: who(actor),
            policy_version: version,
            not_before: AuthorityMillis(0),
            expires: AuthorityMillis(10_000),
        };
        self.authority
            .issue(&mut self.journal, &person(LEAD), grant)
            .expect("issue")
    }

    /// `approver` approves `grant`, citing the validation evidence.
    pub fn approve(
        &mut self,
        approver: &str,
        grant: &GrantId,
        evidence: &Evidence,
    ) -> Result<(), continuum_authority::AuthorityError> {
        self.authority.approve(
            &mut self.journal,
            &person(approver),
            grant,
            EvidenceRef(*evidence.key().digest()),
        )
    }

    /// Gate the recorded evidence, check the candidate, authorize and record
    /// the intent.
    pub fn prepare(
        &mut self,
        actor: &str,
        target: Target,
        grant: GrantId,
        validation: &Validation,
        evidence: Option<&Evidence>,
    ) -> Result<(OperationId, Permit), PromotionError> {
        let store = self.evidence();
        let logs = match evidence {
            Some(e) => Logs::of(&store, &self.journal, e),
            None => Logs(BTreeMap::new()),
        };
        let mut objects = GitCli::open(&self.repo.dir()).expect("open");
        self.promotions.prepare(
            &mut self.journal,
            &mut self.authority,
            &promoter(actor),
            &mut objects,
            Preparation {
                target,
                grant,
                inputs: &validation.inputs,
                evidence,
                artifacts: &logs,
            },
        )
    }

    pub fn promote(
        &mut self,
        actor: &str,
        permit: &Permit,
        remote: &mut dyn Remote,
        id: &OperationId,
    ) -> Result<Phase, PromotionError> {
        self.promotions.promote(
            &mut self.journal,
            &mut self.authority,
            &promoter(actor),
            permit,
            remote,
            id,
        )
    }

    pub fn wire(&self, lose_reply: bool) -> Wire {
        Wire {
            inner: GitRemote::new(
                repository(),
                &self.repo.dir(),
                path_str(&self.remote_dir),
                Duration::from_secs(30),
            ),
            sent: 0,
            lose_reply,
        }
    }

    /// The remote branch head, read straight from the bare repository.
    pub fn remote_main(&self) -> GitObjectId {
        let hex = support::run(
            &self.remote_dir,
            &["rev-parse", "refs/heads/main"],
            b"",
            None,
        )
        .expect("rev-parse");
        self.repo.oid(&hex)
    }

    /// Mirror the authoritative remote into the local branch, as a fetch would.
    pub fn follow_remote(&mut self) {
        let head = continuum_git::hex(&self.remote_main());
        self.repo.set_main(&head);
        self.main = head;
    }

    /// Record on the coordinator that `job`'s result was integrated by `op`.
    /// The pool owns its coordinator; a second one over the same journal
    /// writes the event and the pool replays it on its next call.
    pub fn integrated(&mut self, job: &JobId, op: &OperationId) {
        let mut coordinator =
            Coordinator::load(&self.journal, Box::new(SystemClock)).expect("coordinator");
        coordinator
            .integrated(&mut self.journal, *job, name(&op.to_string()))
            .expect("integrated");
    }

    pub fn coordinator(&self) -> Coordinator {
        Coordinator::load(&self.journal, Box::new(SystemClock)).expect("coordinator")
    }

    pub fn admissions(&self) -> Vec<Record> {
        records(&self.journal).expect("records")
    }

    /// Drop and reopen the journal and rebuild every projection and the pool,
    /// as after a process restart.
    pub fn restart(&mut self) {
        // Release the journal lock before reopening it.
        let scratch = Journal::open(self.repo.root.join("journal-restart"))
            .expect("scratch journal")
            .0;
        drop(std::mem::replace(&mut self.journal, scratch));
        self.journal = reopen(&self.repo.root.join("journal"));
        self.pool = new_pool(&self.repo, &self.journal, &self.setup, &self.workers);
        self.authority =
            Authority::load(&self.journal, Box::new(AuthorityTime)).expect("authority");
        self.promotions = Promotions::load(&self.journal, retries()).expect("promotions");
    }
}

/// Open the journal just released. A worker thread spawning a check can fork
/// while the old handle is dropped, and the child holds a copy of the lock's
/// descriptor until it execs; so `Locked`, and only `Locked`, is retried
/// briefly.
fn reopen(root: &Path) -> Journal {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match Journal::open(root) {
            Ok((journal, _)) => return journal,
            Err(continuum_journal::JournalError::Locked { .. }) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("reopen: {e:?}"),
        }
    }
}

/// The transaction and planner branch name; authority and promotion name it
/// `main`.
fn planner_branch() -> continuum_transaction::Branch {
    continuum_transaction::Branch::new("refs/heads/main").expect("branch")
}

fn retries() -> RetryPolicy {
    RetryPolicy {
        max_attempts: NonZeroU32::new(3).expect("nonzero"),
    }
}

fn toolchain() -> Toolchain {
    let version = String::from_utf8(
        Command::new(cargo())
            .arg("-V")
            .output()
            .expect("cargo -V")
            .stdout,
    )
    .expect("utf-8");
    let probe = continuum_validation::Check::new("probe", &[path_str(&cargo()), "-V"], MINUTES)
        .expect("probe");
    Toolchain::new(probe, version.trim()).expect("toolchain")
}

fn capabilities() -> Capabilities {
    Capabilities {
        max_checks: 64,
        max_process: MINUTES,
        max_log_bytes: 1 << 20,
    }
}

fn new_pool(repo: &Repo, journal: &Journal, setup: &Setup, workers: &[Arc<dyn Worker>]) -> Pool {
    let coordinator = Coordinator::load(journal, Box::new(SystemClock)).expect("coordinator");
    let budget = Resources {
        cpu_millis: u64::MAX,
        memory_mib: u64::MAX,
        disk_mib: u64::MAX,
        slots: setup.slots,
    };
    let config = Config {
        max_attempts: setup.max_attempts,
        allowance: setup.allowance,
        policy: Admit {
            validation: budget,
            development: Resources::ZERO,
            aging_step_ms: 1_000,
            starvation_ms: u64::MAX,
            workstream_slots: 2,
            max_waiting: 64,
        },
    };
    Pool::new(
        journal,
        coordinator,
        workers.to_vec(),
        &repo.root.join("pool"),
        config,
    )
    .expect("pool")
}

/// The base workspace; `Cargo.lock` is generated by Cargo.
fn base_files(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<(String, Vec<u8>)> = [
        ("Cargo.toml", ROOT.to_owned()),
        ("kernel/Cargo.toml", manifest_toml("kernel", &[])),
        ("kernel/src/lib.rs", KERNEL_LIB.to_owned()),
        ("app/Cargo.toml", manifest_toml("app", &["kernel"])),
        ("app/src/lib.rs", APP_LIB.to_owned()),
        ("tool/Cargo.toml", manifest_toml("tool", &[])),
        ("tool/src/lib.rs", TOOL_LIB.to_owned()),
    ]
    .into_iter()
    .map(|(p, t)| (p.to_owned(), t.into_bytes()))
    .collect();
    let dir = root.join("lockgen");
    for (path, bytes) in &files {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        std::fs::write(path, bytes).expect("write");
    }
    let status = Command::new(cargo())
        .args(["generate-lockfile", "--offline", "--quiet"])
        .current_dir(&dir)
        .status()
        .expect("spawn cargo");
    assert!(status.success(), "cargo generate-lockfile");
    let lock = std::fs::read(dir.join("Cargo.lock")).expect("lock");
    files.push(("Cargo.lock".to_owned(), lock));
    files
}

/// What the main scenario observed, for the assertions and the report.
pub struct Run {
    pub plan: Plan,
    pub feature: Validation,
    pub rival: Validation,
    pub feature_job: JobId,
    pub rival_job: JobId,
    pub admissions: Vec<Record>,
    /// Runs recorded for the feature's inputs after the reuse request.
    pub feature_runs: usize,
    /// The reuse request found passing evidence without a run.
    pub reused: bool,
    pub self_approval: String,
    pub unapproved: String,
    /// Preparing with the rival's evidence.
    pub foreign: String,
    pub feature_op: OperationId,
    pub feature_phase: Phase,
    pub rival_phase: Phase,
    pub remote_head: GitObjectId,
    pub updates_sent: usize,
    pub replan: Plan,
    pub rebased: Validation,
    pub rebased_job: JobId,
    pub rebased_phase: JobPhase,
    pub rebased_gate: String,
    /// The rebased run's recorded checks: name, status and log.
    pub rebased_results: Vec<(String, String, String)>,
    /// Whether the failed evidence was offered for reuse.
    pub rebased_reusable: bool,
    pub feature_card: mill::FixtureCard,
    pub rival_card: mill::FixtureCard,
    pub telemetry: continuum_telemetry::model::Snapshot,
    pub replay: Replay,
    pub elapsed: Duration,
}

/// Live state before a restart and the state rebuilt from the journal after it.
#[derive(Debug)]
pub struct Replay {
    pub events: u64,
    pub jobs_live: Vec<(JobId, JobPhase)>,
    pub jobs_replayed: Vec<(JobId, JobPhase)>,
    pub admissions_live: usize,
    pub admissions_replayed: usize,
    pub operations_live: Vec<Phase>,
    pub operations_replayed: Vec<Phase>,
    pub rejected: usize,
    pub verified: bool,
}

fn jobs(coordinator: &Coordinator) -> Vec<(JobId, JobPhase)> {
    coordinator
        .jobs()
        .map(|j| (j.id, j.phase.clone()))
        .collect()
}

/// The main scenario: two agent roles on one card, a rival on another, one
/// conflicting path, one pool slot, independent approval, conditional
/// promotion, a stale rival, a semantically conflicting rebase, telemetry
/// and replay.
pub fn run() -> Run {
    let started = Instant::now();
    let mut s = Slice::new(1);

    // Agents start work on their cards.
    let mut builder = s.desk(BUILDER, FEATURE_CARD);
    let mut rival_desk = s.desk(RIVAL, RIVAL_CARD);

    // Each agent commits on its own; Converge imports the commits.
    let (_, build) = s.publish(&[("tool/src/lib.rs", TOOL_EIGHT)]);
    let (_, test) = s.publish(&[("tool/tests/tool.rs", TOOL_TEST)]);
    let (_, rival) = s.publish(&[("tool/src/lib.rs", TOOL_NINE), ("NOTES.md", "nine\n")]);
    let feature_v = s.define(FEATURE, &[&build, &test], &["test:tool"]);
    let rival_v = s.define(RIVAL_TX, &[&rival], &["test:tool"]);

    let plan = s.plan(&[(FEATURE, feature_v), (RIVAL_TX, rival_v)]);
    let proposal = |tx: &str| {
        plan.proposals
            .iter()
            .find(|p| {
                p.group
                    .pins()
                    .iter()
                    .any(|pin| pin.transaction.as_str() == tx)
            })
            .expect("proposal")
            .clone()
    };
    let feature = s.validation(&proposal(FEATURE), BUILDER);
    let rival_validation = s.validation(&proposal(RIVAL_TX), RIVAL);

    // One validation slot: the second job waits for the first.
    let feature_job = s.submit(&feature, "card-feature");
    let rival_job = s.submit(&rival_validation, "card-rival");
    s.settle(&[feature_job, rival_job]);
    let coordinator = s.coordinator();
    builder.report(&coordinator, &feature_job);
    rival_desk.report(&coordinator, &rival_job);

    // The tester asks for the same validation again: reused, not rerun.
    let mut store = s.evidence();
    let reused = store
        .reusable(&s.journal, &feature.inputs)
        .expect("store")
        .is_some();
    let again = s.submit(&feature, "card-feature");
    assert_eq!(again, feature_job, "the same inputs are the same job");
    s.settle(&[again]);
    let feature_runs = store
        .recorded(&s.journal, &feature.inputs.key())
        .expect("store");
    let feature_evidence = store
        .reusable(&s.journal, &feature.inputs)
        .expect("store")
        .expect("passing feature evidence");
    let rival_evidence = store
        .reusable(&s.journal, &rival_validation.inputs)
        .expect("store")
        .expect("passing rival evidence");

    // Independent manual authorization: the agent cannot approve itself, and
    // an unapproved grant authorizes nothing.
    let feature_target = s.target(&feature);
    let grant = s.issue(&feature_target, BUILDER);
    let self_approval = format!(
        "{:?}",
        s.approve(BUILDER, &grant, &feature_evidence)
            .expect_err("an agent may not approve")
    );
    let unapproved = match s
        .prepare(
            BUILDER,
            feature_target.clone(),
            grant,
            &feature,
            Some(&feature_evidence),
        )
        .expect_err("unapproved")
    {
        PromotionError::Denied(decision) => format!("{:?}", decision.record.verdict),
        other => format!("{other:?}"),
    };
    s.approve(REVIEWER, &grant, &feature_evidence)
        .expect("approve");
    // Evidence for another group's candidate never stands in.
    let foreign = format!(
        "{:?}",
        s.prepare(
            BUILDER,
            feature_target.clone(),
            grant,
            &feature,
            Some(&rival_evidence)
        )
        .expect_err("foreign evidence")
    );
    let (feature_op, feature_permit) = s
        .prepare(
            BUILDER,
            feature_target,
            grant,
            &feature,
            Some(&feature_evidence),
        )
        .expect("prepare feature");

    // The rival is authorized for the same base too.
    let rival_target = s.target(&rival_validation);
    let rival_grant = s.issue(&rival_target, RIVAL);
    s.approve(REVIEWER, &rival_grant, &rival_evidence)
        .expect("approve rival");
    let (rival_op, rival_permit) = s
        .prepare(
            RIVAL,
            rival_target,
            rival_grant,
            &rival_validation,
            Some(&rival_evidence),
        )
        .expect("prepare rival");

    // Conditional promotion with read-back: the first wins, the second diverges.
    let mut wire = s.wire(false);
    let feature_phase = s
        .promote(BUILDER, &feature_permit, &mut wire, &feature_op)
        .expect("promote feature");
    let rival_phase = s
        .promote(RIVAL, &rival_permit, &mut wire, &rival_op)
        .expect("promote rival");
    let updates_sent = wire.sent;
    let remote_head = s.remote_main();

    s.integrated(&feature_job, &feature_op);
    let coordinator = s.coordinator();
    builder.report(&coordinator, &feature_job);
    builder.comment(
        CommentKind::Handoff,
        &format!(
            "Promoted {} to main ({feature_op}), read back.\nNext: independent review of the run.\nDetails: journal, operation {feature_op}",
            continuum_git::hex(&remote_head)
        ),
    );
    builder.hand_off();
    rival_desk.comment(
        CommentKind::Blocker,
        &format!("Promotion {rival_op} diverged: main moved. Re-plan on the new base."),
    );

    // The rival's transaction is stale on the new base; its agent rebases.
    s.follow_remote();
    let replan = s.plan(&[(FEATURE, feature_v), (RIVAL_TX, rival_v)]);
    let (_, rebased_change) = s.publish(&[("tool/src/lib.rs", TOOL_NINE)]);
    let rebased_v = s.define(RIVAL_TX, &[&rebased_change], &["test:tool"]);
    let rebased_plan = s.plan(&[(RIVAL_TX, rebased_v)]);
    let rebased = s.validation(&rebased_plan.proposals[0], RIVAL);
    let rebased_job = s.submit(&rebased, "card-rival");
    s.settle(&[rebased_job]);
    let rebased_phase = s.job_phase(&rebased_job);
    rival_desk.report(&s.coordinator(), &rebased_job);
    let mut store = s.evidence();
    let failed = store
        .latest(&s.journal, &rebased.inputs)
        .expect("store")
        .expect("failed evidence recorded");
    let rebased_reusable = store
        .reusable(&s.journal, &rebased.inputs)
        .expect("store")
        .is_some();
    let logs = store.logs(&s.journal);
    let rebased_results: Vec<(String, String, String)> = failed
        .results()
        .iter()
        .map(|r| {
            let log = logs.read(&r.log).expect("read log").unwrap_or_default();
            (
                r.name.clone(),
                format!("{:?}", r.status),
                String::from_utf8_lossy(&log).into_owned(),
            )
        })
        .collect();
    let rebased_target = s.target(&rebased);
    let rebased_grant = s.issue(&rebased_target, RIVAL);
    let rebased_gate = format!(
        "{:?}",
        s.prepare(
            RIVAL,
            rebased_target,
            rebased_grant,
            &rebased,
            Some(&failed)
        )
        .expect_err("failed evidence is not ready")
    );

    let admissions = s.admissions();
    let telemetry = continuum_telemetry::live::observe(
        &s.journal,
        continuum_telemetry::model::Config::default(),
    )
    .expect("telemetry");

    // Event replay: rebuild everything from the journal and compare.
    let jobs_live = jobs(&s.coordinator());
    let operations = [feature_op, rival_op];
    let phases = |p: &Promotions| -> Vec<Phase> {
        operations
            .iter()
            .map(|id| p.get(id).expect("operation").phase.clone())
            .collect()
    };
    let operations_live = phases(&s.promotions);
    s.restart();
    let coordinator = s.coordinator();
    let replay = Replay {
        events: s.journal.head().seq,
        jobs_live,
        jobs_replayed: jobs(&coordinator),
        admissions_live: admissions.len(),
        admissions_replayed: s.admissions().len(),
        operations_live,
        operations_replayed: phases(&s.promotions),
        rejected: coordinator.rejected().len()
            + s.promotions.rejected().len()
            + s.evidence().rejected().len(),
        verified: s.journal.verify().is_ok(),
    };

    Run {
        plan,
        feature,
        rival: rival_validation,
        feature_job,
        rival_job,
        admissions,
        feature_runs,
        reused,
        self_approval,
        unapproved,
        foreign,
        feature_op,
        feature_phase,
        rival_phase,
        remote_head,
        updates_sent,
        replan,
        rebased,
        rebased_job,
        rebased_phase,
        rebased_gate,
        rebased_results,
        rebased_reusable,
        feature_card: s.mill.card(FEATURE_CARD),
        rival_card: s.mill.card(RIVAL_CARD),
        telemetry,
        replay,
        elapsed: started.elapsed(),
    }
}

/// The selected members of an affected plan, `full (<why>)`, or `stated` when
/// the caller gave the requirements.
pub fn scope(plan: &Option<continuum_affected::Plan>) -> String {
    let Some(plan) = plan else {
        return "stated".into();
    };
    match plan.selection() {
        Selection::Full(Fallback::Unknown(_, path)) => format!(
            "full ({} is owned by no member)",
            String::from_utf8_lossy(path.as_bytes())
        ),
        Selection::Full(why) => format!("full ({why:?})"),
        Selection::Affected(members) => {
            let names: Vec<_> = members.keys().map(String::as_str).collect();
            format!("affected: {}", names.join(", "))
        }
    }
}

/// The report the example prints.
pub fn markdown(run: &Run) -> String {
    let mut out = String::new();
    let mut line = |text: String| {
        out.push_str(&text);
        out.push('\n');
    };
    line("## Plan".into());
    line(format!(
        "- base {}; {} proposals, {} blocked, {} contention",
        continuum_git::hex(&run.plan.base),
        run.plan.proposals.len(),
        run.plan.blocked.len(),
        run.plan.contention.len()
    ));
    for c in &run.plan.contention {
        if let continuum_planner::Contention::Paths {
            first,
            second,
            paths,
        } = c
        {
            let paths: Vec<_> = paths
                .iter()
                .map(|p| String::from_utf8_lossy(p.as_bytes()).into_owned())
                .collect();
            line(format!(
                "- contention: groups {} and {} both change {paths:?}",
                hex32(&first.0),
                hex32(&second.0)
            ));
        }
    }
    line("## Validation".into());
    for (label, v, job) in [
        ("feature", &run.feature, run.feature_job),
        ("rival", &run.rival, run.rival_job),
        ("rival rebased", &run.rebased, run.rebased_job),
    ] {
        line(format!(
            "- {label}: group {} ({:?}), {} members, {}; checks {:?}; job {}",
            hex32(&v.group.id().0),
            v.group.combination(),
            v.provenance.applied.len(),
            scope(&v.affected),
            v.check_names(),
            short(&job)
        ));
    }
    line(format!(
        "- reuse: passing evidence found = {}; runs recorded for the feature inputs = {}",
        run.reused, run.feature_runs
    ));
    line("## Admission".into());
    let start = run.admissions.first().map_or(0, |r| r.at.0);
    for r in &run.admissions {
        let what = match &r.scheduled {
            Scheduled::Admitted { reserved, rank } => format!(
                "admitted, {} slot, waited {} ms",
                reserved.slots, rank.waited_ms
            ),
            Scheduled::Deferred { reason, .. } => format!("deferred: {reason:?}"),
            Scheduled::Blocked { prerequisite } => format!("blocked by {}", short(prerequisite)),
            Scheduled::Released(ending) => format!("released: {ending:?}"),
        };
        line(format!(
            "- +{} ms job {}: {what}",
            r.at.0 - start,
            short(&r.job)
        ));
    }
    line("## Authorization and promotion".into());
    line(format!("- agent self-approval: {}", run.self_approval));
    line(format!("- unapproved prepare: {}", run.unapproved));
    line(format!(
        "- prepare with the rival's evidence: {}",
        run.foreign
    ));
    line(format!(
        "- feature {}: {}; rival: {}; remote main {}; updates sent {}",
        run.feature_op,
        phase(&run.feature_phase),
        phase(&run.rival_phase),
        continuum_git::hex(&run.remote_head),
        run.updates_sent
    ));
    for b in &run.replan.blocked {
        let why = match &b.block {
            continuum_planner::Block::StaleBase { defined } => {
                format!("StaleBase (defined on {})", continuum_git::hex(defined))
            }
            other => format!("{other:?}"),
        };
        line(format!(
            "- re-plan: {}@{} blocked: {why}",
            b.transaction.as_str(),
            b.version.get()
        ));
    }
    line(format!(
        "- rebased rival: job {:?}; prepare: {}",
        run.rebased_phase, run.rebased_gate
    ));
    line("## Mill Board".into());
    for (label, card) in [("feature", &run.feature_card), ("rival", &run.rival_card)] {
        line(format!(
            "- {label} #{}: {} (claim {:?})",
            card.number, card.column, card.claim
        ));
        for (by, kind, text) in &card.comments {
            line(format!("  - {by} [{kind}] {}", text.replace('\n', " / ")));
        }
    }
    line("## Replay".into());
    let r = &run.replay;
    line(format!(
        "- {} journal events; jobs equal: {}; admissions {} = {}; operations equal: {}; rejected {}; integrity verified: {}",
        r.events,
        r.jobs_live == r.jobs_replayed,
        r.admissions_live,
        r.admissions_replayed,
        r.operations_live == r.operations_replayed,
        r.rejected,
        r.verified
    ));
    line(format!("- wall time {:.1} s", run.elapsed.as_secs_f64()));
    line("## Telemetry".into());
    out.push_str(&continuum_telemetry::report::render(&run.telemetry));
    out
}

fn phase(p: &Phase) -> String {
    match p {
        Phase::Diverged {
            observed: Some(seen),
        } => format!("Diverged (observed {})", continuum_git::hex(seen)),
        other => format!("{other:?}"),
    }
}

fn short(job: &JobId) -> String {
    job.to_hex()[..12].to_owned()
}

fn hex32(bytes: &[u8; 32]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()[..12].to_owned()
}
