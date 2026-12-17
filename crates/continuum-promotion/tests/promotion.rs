//! The promotion protocol end to end: a real candidate validated by
//! `continuum-validation`, authorized by `continuum-authority`, recorded in the
//! journal, and promoted through a scripted remote (fault injection) or a real
//! bare repository.
#[path = "../../continuum-worktree/tests/support/mod.rs"]
mod support;

use continuum_application::{Application, Attempt, Report, Strategy};
use continuum_authority::{
    Authority, Branch, Clock, Grant, GrantId, Level, Millis, Permit, Policy, Target,
};
use continuum_closure::{Closure, resolve};
use continuum_git::GitCli;
use continuum_journal::{
    Command, CommandKey, EventKind, ExpectedVersion, Journal, NewEvent, StreamId,
};
use continuum_kernel::GitObjectId;
use continuum_ports::{
    AuthContext, EvidenceRef, GroupDefinition, Permission, Principal, RepositoryId, TransactionId,
    Version,
};
use continuum_promotion::{
    Cas, GitRemote, OperationId, Phase, Preparation, PromotionError, Promotions, Remote,
    RemoteError, RetryPolicy,
};
use continuum_validation::{
    Check, Evidence, FsArtifacts, Inputs, Lock, Policy as CheckPolicy, Requirements, Scope,
    Toolchain, run,
};
use continuum_worktree::{CandidateWorktree, prepare};
use std::{
    collections::{BTreeSet, VecDeque},
    num::{NonZeroU8, NonZeroU32},
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::atomic::AtomicBool,
    time::Duration,
};
use support::{KEY, Memory, Repo, put};

const LOCK: &[u8] = b"# lock v1\n";

fn who(name: &str) -> Principal {
    Principal::new(name).expect("principal")
}

fn repo_id() -> RepositoryId {
    RepositoryId::new(KEY).expect("repository")
}

fn auth(name: &str, promote: bool) -> AuthContext {
    AuthContext::new(who(name), promote.then(|| (Permission::Promote, repo_id())))
}

fn retries(n: u32) -> RetryPolicy {
    RetryPolicy {
        max_attempts: NonZeroU32::new(n).expect("nonzero"),
    }
}

struct FixedClock;

impl Clock for FixedClock {
    fn now(&self) -> Millis {
        Millis(1_000)
    }
}

/// What the scripted remote does with the next compare-and-swap.
#[derive(Clone, Copy, Debug)]
enum Step {
    /// Update if the ref holds `expected`; report honestly.
    Honest,
    /// Apply the update, then lose the response.
    ApplyThenLose,
    /// Lose the request: nothing applied, outcome unknown.
    Lose,
    /// Refuse before sending.
    Unsupported,
    /// Apply the update, then crash the process.
    ApplyThenCrash,
}

/// An in-memory remote branch with injected faults.
struct Scripted {
    repository: RepositoryId,
    value: Option<GitObjectId>,
    steps: VecDeque<Step>,
    sent: usize,
    read_fails: bool,
}

impl Scripted {
    fn at(value: &GitObjectId) -> Self {
        Self {
            repository: repo_id(),
            value: Some(value.clone()),
            steps: VecDeque::new(),
            sent: 0,
            read_fails: false,
        }
    }
    fn then(mut self, steps: &[Step]) -> Self {
        self.steps.extend(steps);
        self
    }
}

impl Remote for Scripted {
    fn repository(&self) -> &RepositoryId {
        &self.repository
    }
    fn read(&mut self, _: &Branch) -> Result<Option<GitObjectId>, RemoteError> {
        if self.read_fails {
            return Err(RemoteError("connection refused".into()));
        }
        Ok(self.value.clone())
    }
    fn compare_and_swap(&mut self, _: &Branch, expected: &GitObjectId, new: &GitObjectId) -> Cas {
        let step = self.steps.pop_front().unwrap_or(Step::Honest);
        if matches!(step, Step::Unsupported) {
            return Cas::NotSent("provider lacks compare-and-swap".into());
        }
        self.sent += 1;
        let holds = self.value.as_ref() == Some(expected);
        match step {
            Step::Lose => Cas::Unknown("timed out".into()),
            _ if !holds => Cas::Rejected("stale info".into()),
            Step::Honest => {
                self.value = Some(new.clone());
                Cas::Updated
            }
            Step::ApplyThenLose => {
                self.value = Some(new.clone());
                Cas::Unknown("connection reset".into())
            }
            Step::ApplyThenCrash => {
                self.value = Some(new.clone());
                panic!("crash after the remote applied the update");
            }
            Step::Unsupported => unreachable!("handled above"),
        }
    }
}

/// A validated candidate commit on `main`, a bare remote at `main`, and an
/// authority with a grant for `bot` approved by `bob`.
struct Fixture {
    repo: Repo,
    remote_dir: PathBuf,
    base: GitObjectId,
    tree: String,
    main: String,
    inputs: Inputs,
    evidence: Evidence,
    artifacts: FsArtifacts,
    journal: Journal,
    authority: Authority,
    promotions: Promotions,
    _worktree: CandidateWorktree,
}

impl Fixture {
    fn new() -> Self {
        let repo = Repo::new();
        let main = repo.commit(
            None,
            &[
                put("100644", "Cargo.lock", LOCK),
                put("100644", "a.txt", b"a0\n"),
            ],
        );
        repo.set_main(&main);
        let change = repo.commit(Some(&main), &[put("100644", "a.txt", b"a1\n")]);
        let change = repo.change(&change, &[]);
        let closure: Closure = resolve(
            &Memory::with(&[&change]),
            &repo.target(&main),
            &[change.id().clone()],
        )
        .expect("closure");
        let worktree = prepare(&repo.dir(), &repo.scratch(), &closure).expect("worktree");
        let candidate = worktree.candidate().clone();
        let strategy =
            Strategy::new("exact-path", candidate.git_version.as_str()).expect("strategy");
        let application: Application = Attempt::begin(&closure, strategy, who("bot"))
            .finish(
                &candidate.base_revision,
                Report::Applied {
                    tree: candidate.tree.clone(),
                    evidence: Vec::new(),
                },
            )
            .expect("applied");
        let probe = Check::new(
            "probe",
            &["sh", "-c", "echo tool 1"],
            Duration::from_secs(10),
        )
        .expect("probe");
        let requirements = Requirements {
            toolchain: Toolchain::new(probe, "tool 1").expect("toolchain"),
            environment: vec![("PATH".into(), std::env::var("PATH").expect("PATH"))],
            policy: CheckPolicy::new("default", "1").expect("policy"),
            scope: Scope::Full,
            checks: vec![
                Check::new(
                    "a1",
                    &["grep", "-q", "a1", "a.txt"],
                    Duration::from_secs(10),
                )
                .expect("check"),
            ],
            max_log_bytes: 4096,
        };
        let inputs = Inputs::bind(
            &application,
            &candidate,
            Lock::of("Cargo.lock", LOCK).expect("lock"),
            requirements,
        )
        .expect("bind");
        let artifacts = FsArtifacts::open(&repo.root.join("artifacts")).expect("artifacts");
        let evidence = run(&worktree, &inputs, &artifacts, &AtomicBool::new(false)).expect("run");
        assert!(evidence.passed());
        let tree = continuum_git::hex(&candidate.tree);

        let remote_dir = repo.root.join("remote.git");
        support::run(
            &repo.root,
            &["init", "--quiet", "--bare", "remote.git"],
            b"",
            None,
        )
        .expect("init remote");
        let url = remote_dir.to_string_lossy().into_owned();
        repo.git(&["push", "--quiet", &url, "main:refs/heads/main"], b"");

        let journal = Journal::open(repo.root.join("journal")).expect("journal").0;
        let authority = Authority::load(&journal, Box::new(FixedClock)).expect("authority");
        let promotions = Promotions::load(&journal, retries(3)).expect("promotions");
        let mut f = Self {
            base: repo.oid(&main),
            repo,
            remote_dir,
            tree,
            main,
            inputs,
            evidence,
            artifacts,
            journal,
            authority,
            promotions,
            _worktree: worktree,
        };
        f.install_policy();
        f
    }

    fn install_policy(&mut self) {
        let admins: BTreeSet<_> = ["admin", "admin2"].iter().map(|n| who(n)).collect();
        let v = self
            .authority
            .install(&mut self.journal, &repo_id(), admins.clone())
            .expect("install");
        let policy = Policy {
            level: Level::Preparation,
            branches: [Branch::new("main").expect("branch")].into(),
            approvers: ["alice", "bob"].iter().map(|n| who(n)).collect(),
            min_approvals: NonZeroU8::MIN,
            admins,
        };
        self.authority
            .change_policy(
                &mut self.journal,
                &auth("admin", false),
                Some(&auth("admin2", false)),
                &repo_id(),
                v,
                policy,
            )
            .expect("policy");
    }

    /// A new candidate commit: the validated tree on `main`.
    fn candidate(&self, message: &str) -> GitObjectId {
        let hex = self.repo.git(
            &["commit-tree", &self.tree, "-p", &self.main, "-m", message],
            b"",
        );
        self.repo.oid(&hex)
    }

    fn target(&self, candidate: &GitObjectId) -> Target {
        let group = GroupDefinition::new(vec![(
            TransactionId::new("T-1").expect("tx"),
            Version::new(3).expect("version"),
        )])
        .expect("group");
        Target {
            repository: repo_id(),
            branch: Branch::new("main").expect("branch"),
            expected_base: self.base.clone(),
            candidate: candidate.clone(),
            group,
        }
    }

    fn grant(&mut self, target: &Target) -> GrantId {
        let version = self.authority.policy(&repo_id()).expect("policy").version;
        let grant = Grant {
            target: target.clone(),
            actor: who("bot"),
            policy_version: version,
            not_before: Millis(0),
            expires: Millis(10_000),
        };
        let id = self
            .authority
            .issue(&mut self.journal, &auth("alice", false), grant)
            .expect("issue");
        self.authority
            .approve(
                &mut self.journal,
                &auth("bob", false),
                &id,
                EvidenceRef([9; 32]),
            )
            .expect("approve");
        id
    }

    fn prepare(
        &mut self,
        candidate: &GitObjectId,
    ) -> Result<(OperationId, Permit), PromotionError> {
        let target = self.target(candidate);
        let grant = self.grant(&target);
        self.prepare_with(target, grant, Some(&self.evidence.clone()))
    }

    fn prepare_with(
        &mut self,
        target: Target,
        grant: GrantId,
        evidence: Option<&Evidence>,
    ) -> Result<(OperationId, Permit), PromotionError> {
        let mut objects = GitCli::open(&self.repo.dir()).expect("open");
        self.promotions.prepare(
            &mut self.journal,
            &mut self.authority,
            &auth("bot", true),
            &mut objects,
            Preparation {
                target,
                grant,
                inputs: &self.inputs,
                evidence,
                artifacts: &self.artifacts,
            },
        )
    }

    fn promote(
        &mut self,
        permit: &Permit,
        remote: &mut dyn Remote,
        id: &OperationId,
    ) -> Result<Phase, PromotionError> {
        self.promotions.promote(
            &mut self.journal,
            &mut self.authority,
            &auth("bot", true),
            permit,
            remote,
            id,
        )
    }

    fn git_remote(&self) -> GitRemote {
        GitRemote::new(
            repo_id(),
            &self.repo.dir(),
            &self.remote_dir.to_string_lossy(),
            Duration::from_secs(30),
        )
    }

    fn remote_main(&self) -> String {
        support::run(
            &self.remote_dir,
            &["rev-parse", "refs/heads/main"],
            b"",
            None,
        )
        .expect("rev-parse")
    }

    /// Drop and reopen the journal and both projections, as after a restart.
    fn restart(&mut self) {
        let root = self.repo.root.join("journal");
        // Release the journal lock before reopening.
        self.journal = Journal::open(self.repo.root.join("journal-tmp"))
            .expect("tmp")
            .0;
        self.journal = Journal::open(root).expect("reopen").0;
        self.authority = Authority::load(&self.journal, Box::new(FixedClock)).expect("authority");
        self.promotions = Promotions::load(&self.journal, retries(3)).expect("promotions");
    }

    fn phase(&self, id: &OperationId) -> Phase {
        self.promotions.get(id).expect("operation").phase.clone()
    }
}

#[test]
fn intent_is_durable_before_the_update_and_the_real_remote_confirms() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let (id, permit) = f.prepare(&candidate).expect("prepare");
    let op = f.promotions.get(&id).expect("op").clone();
    assert_eq!(op.phase, Phase::Prepared);
    assert_eq!(op.intent.target.candidate, candidate);
    assert_eq!(op.intent.target.expected_base, f.base);
    assert_eq!(op.intent.validation.0, *f.inputs.key().digest());
    assert_eq!(f.remote_main(), f.main, "preparing touches nothing remote");

    let mut remote = f.git_remote();
    assert_eq!(
        f.promote(&permit, &mut remote, &id).expect("promote"),
        Phase::Confirmed
    );
    assert_eq!(f.remote_main(), continuum_git::hex(&candidate));
    f.restart();
    let op = f.promotions.get(&id).expect("op");
    assert_eq!((op.phase.clone(), op.attempts), (Phase::Confirmed, 1));
    assert!(f.promotions.rejected().is_empty());
}

#[test]
fn concurrent_promotions_on_one_base_let_only_one_win() {
    let mut f = Fixture::new();
    let (c1, c2) = (f.candidate("c1"), f.candidate("c2"));
    let (first, p1) = f.prepare(&c1).expect("prepare 1");
    let (second, p2) = f.prepare(&c2).expect("prepare 2");
    let mut remote = f.git_remote();
    assert_eq!(
        f.promote(&p1, &mut remote, &first).expect("first"),
        Phase::Confirmed
    );
    assert_eq!(
        f.promote(&p2, &mut remote, &second).expect("second"),
        Phase::Diverged {
            observed: Some(c1.clone())
        }
    );
    assert_eq!(f.remote_main(), continuum_git::hex(&c1));
    assert_eq!(
        f.promotions.get(&second).expect("op").attempts,
        0,
        "the loser sent nothing"
    );
}

#[test]
fn the_git_adapter_never_overwrites_and_fails_closed() {
    let f = Fixture::new();
    let branch = Branch::new("main").expect("branch");
    let candidate = f.candidate("c1");
    let mut remote = f.git_remote();
    // Stale expectation: the lease refuses, the ref is untouched.
    let wrong = f.candidate("unrelated-base");
    assert!(matches!(
        remote.compare_and_swap(&branch, &wrong, &candidate),
        Cas::Rejected(_) | Cas::NotSent(_)
    ));
    assert_eq!(f.remote_main(), f.main);
    // Not a fast-forward of the expected base: never sent.
    let orphan = f
        .repo
        .oid(&f.repo.git(&["commit-tree", &f.tree, "-m", "orphan"], b""));
    assert!(matches!(
        remote.compare_and_swap(&branch, &f.base, &orphan),
        Cas::NotSent(_)
    ));
    // Base moved between read and update: rejected by the lease.
    let mut racing = f.git_remote();
    assert_eq!(
        racing.compare_and_swap(&branch, &f.base, &candidate),
        Cas::Updated
    );
    let late = f.candidate("late");
    assert!(matches!(
        remote.compare_and_swap(&branch, &f.base, &late),
        Cas::Rejected(_)
    ));
    assert_eq!(f.remote_main(), continuum_git::hex(&candidate));
    // A transport without a locked old-value check is refused before sending.
    let mut plain = GitRemote::new(
        repo_id(),
        &f.repo.dir(),
        "http://example.invalid/r",
        Duration::from_secs(5),
    );
    assert!(matches!(
        plain.compare_and_swap(&branch, &candidate, &late),
        Cas::NotSent(_)
    ));
    // An unreachable remote cannot be read.
    let mut gone = GitRemote::new(
        repo_id(),
        &f.repo.dir(),
        "/nonexistent/remote.git",
        Duration::from_secs(5),
    );
    assert!(gone.read(&branch).is_err());
}

#[test]
fn a_lost_response_after_success_is_unknown_then_confirmed_without_a_second_update() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let (id, permit) = f.prepare(&candidate).expect("prepare");
    let mut remote = Scripted::at(&f.base).then(&[Step::ApplyThenLose]);
    // An unknown reply is recorded as such, never as success or failure.
    let phase = f.promote(&permit, &mut remote, &id).expect("promote");
    assert!(
        matches!(phase, Phase::OutcomeUnknown { attempt: 1, .. }),
        "{phase:?}"
    );
    // Reconciliation reads the candidate and confirms without updating again.
    assert_eq!(
        f.promotions
            .reconcile(&mut f.journal, &mut remote, &id)
            .expect("reconcile"),
        Phase::Confirmed
    );
    assert_eq!(remote.sent, 1);
}

#[test]
fn an_unreadable_remote_after_an_ambiguous_reply_is_outcome_unknown_until_reconciled() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let (id, permit) = f.prepare(&candidate).expect("prepare");
    let mut remote = Scripted::at(&f.base).then(&[Step::Lose]);
    let phase = f.promote(&permit, &mut remote, &id).expect("promote");
    assert!(
        matches!(phase, Phase::OutcomeUnknown { attempt: 1, .. }),
        "{phase:?}"
    );
    // Unknown is never retried blind, nor cancelled.
    assert!(matches!(
        f.promote(&permit, &mut remote, &id),
        Err(PromotionError::WrongPhase { .. })
    ));
    assert!(matches!(
        f.promotions.cancel(&mut f.journal, &auth("bot", true), &id),
        Err(PromotionError::WrongPhase { .. })
    ));
    // A failed read records nothing.
    remote.read_fails = true;
    assert!(matches!(
        f.promotions.reconcile(&mut f.journal, &mut remote, &id),
        Err(PromotionError::Remote(_))
    ));
    assert!(matches!(f.phase(&id), Phase::OutcomeUnknown { .. }));
    // Base unchanged: retry is eligible, and the retry confirms.
    remote.read_fails = false;
    assert_eq!(
        f.promotions
            .reconcile(&mut f.journal, &mut remote, &id)
            .expect("reconcile"),
        Phase::RetryEligible { attempts: 1 }
    );
    assert_eq!(
        f.promote(&permit, &mut remote, &id).expect("retry"),
        Phase::Confirmed
    );
    assert_eq!(f.promotions.get(&id).expect("op").attempts, 2);
}

#[test]
fn a_crash_after_intent_resumes_from_prepared_with_a_new_permit() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let (id, _lost) = f.prepare(&candidate).expect("prepare");
    f.restart();
    let pending: Vec<_> = f.promotions.pending().map(|op| op.id).collect();
    assert_eq!(pending, vec![id]);
    let intent = f.promotions.get(&id).expect("op").intent.clone();
    let (_, permit) = f
        .authority
        .authorize(&mut f.journal, &auth("bot", true), intent.request())
        .expect("authorize");
    let permit = permit.expect("allowed");
    let mut remote = Scripted::at(&f.base);
    assert_eq!(
        f.promote(&permit, &mut remote, &id).expect("promote"),
        Phase::Confirmed
    );
}

#[test]
fn a_crash_after_the_remote_applied_reconciles_to_confirmed() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let (id, permit) = f.prepare(&candidate).expect("prepare");
    let mut remote = Scripted::at(&f.base).then(&[Step::ApplyThenCrash]);
    let crashed = catch_unwind(AssertUnwindSafe(|| f.promote(&permit, &mut remote, &id)));
    assert!(crashed.is_err());
    f.restart();
    assert_eq!(f.phase(&id), Phase::Attempted { attempt: 1 });
    assert_eq!(
        f.promotions
            .reconcile(&mut f.journal, &mut remote, &id)
            .expect("reconcile"),
        Phase::Confirmed
    );
    assert_eq!(remote.sent, 1, "no duplicate promotion");
}

#[test]
fn an_external_rewrite_is_divergence_and_halts() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let (id, permit) = f.prepare(&candidate).expect("prepare");
    let mut remote = Scripted::at(&f.candidate("someone else"));
    let phase = f.promote(&permit, &mut remote, &id).expect("promote");
    assert!(matches!(phase, Phase::Diverged { observed: Some(_) }));
    assert_eq!(remote.sent, 0);
    assert!(matches!(
        f.promote(&permit, &mut remote, &id),
        Err(PromotionError::WrongPhase { .. })
    ));
    // A deleted branch is divergence too.
    let (id2, permit2) = f.prepare(&f.candidate("c2")).expect("prepare 2");
    let mut deleted = Scripted::at(&f.base);
    deleted.value = None;
    assert_eq!(
        f.promote(&permit2, &mut deleted, &id2).expect("promote"),
        Phase::Diverged { observed: None }
    );
}

#[test]
fn an_unsupported_provider_fails_closed_and_sends_nothing() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let (id, permit) = f.prepare(&candidate).expect("prepare");
    let mut remote = Scripted::at(&f.base).then(&[Step::Unsupported]);
    let phase = f.promote(&permit, &mut remote, &id).expect("promote");
    assert!(matches!(phase, Phase::Failed { .. }), "{phase:?}");
    assert_eq!(remote.value, Some(f.base.clone()));
}

#[test]
fn a_revoked_grant_is_caught_at_the_boundary_before_any_attempt() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let (id, permit) = f.prepare(&candidate).expect("prepare");
    let grant = f.promotions.get(&id).expect("op").intent.grant;
    f.authority
        .revoke(&mut f.journal, &auth("bob", false), &grant)
        .expect("revoke");
    let mut remote = Scripted::at(&f.base);
    assert!(matches!(
        f.promote(&permit, &mut remote, &id),
        Err(PromotionError::Denied(_))
    ));
    assert_eq!((f.phase(&id), remote.sent), (Phase::Prepared, 0));
    assert_eq!(
        f.promotions
            .cancel(&mut f.journal, &auth("bot", true), &id)
            .expect("cancel"),
        Phase::Canceled
    );
}

#[test]
fn nothing_is_recorded_without_readiness_authorization_or_a_matching_candidate() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let target = f.target(&candidate);
    let grant = f.grant(&target);
    assert!(matches!(
        f.prepare_with(target.clone(), grant, None),
        Err(PromotionError::NotReady(_))
    ));
    // A grant for another candidate does not authorize this one.
    let other = f.target(&f.candidate("c2"));
    assert!(matches!(
        f.prepare_with(other, grant, Some(&f.evidence.clone())),
        Err(PromotionError::Denied(_))
    ));
    // The candidate must carry the validated tree on the expected base.
    let wrong_tree = f
        .repo
        .git(&["rev-parse", &format!("{}^{{tree}}", f.main)], b"");
    let bad = f.repo.oid(
        &f.repo
            .git(&["commit-tree", &wrong_tree, "-p", &f.main, "-m", "x"], b""),
    );
    let bad_target = f.target(&bad);
    let bad_grant = f.grant(&bad_target);
    assert!(matches!(
        f.prepare_with(bad_target, bad_grant, Some(&f.evidence.clone())),
        Err(PromotionError::Mismatch("candidate tree"))
    ));
    assert_eq!(f.promotions.pending().count(), 0);
}

#[test]
fn retries_stop_at_the_policy_limit_and_permits_must_match_the_intent() {
    let mut f = Fixture::new();
    let (c1, c2) = (f.candidate("c1"), f.candidate("c2"));
    let (id, permit) = f.prepare(&c1).expect("prepare");
    let (_, other_permit) = f.prepare(&c2).expect("prepare 2");
    let mut remote = Scripted::at(&f.base).then(&[Step::Lose]);
    assert!(matches!(
        f.promote(&other_permit, &mut remote, &id),
        Err(PromotionError::PermitMismatch)
    ));
    f.promote(&permit, &mut remote, &id).expect("attempt 1");
    f.promotions
        .reconcile(&mut f.journal, &mut remote, &id)
        .expect("reconcile");
    f.promotions = Promotions::load(&f.journal, retries(1)).expect("reload");
    assert!(matches!(
        f.promote(&permit, &mut remote, &id),
        Err(PromotionError::RetryLimit { attempts: 1 })
    ));
}

#[test]
fn forged_transitions_written_straight_to_the_journal_confer_nothing() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let (id, _) = f.prepare(&candidate).expect("prepare");
    let stream = StreamId::new(format!("promotion/{}", id.hex())).expect("stream");
    // An attempt numbered 5 skips attempts 1 to 4; outcome tag 9 does not exist.
    let forged = [
        (
            1u8,
            vec![0, 0, 0, 5]
                .into_iter()
                .chain([7u8; 32])
                .collect::<Vec<_>>(),
        ),
        (2, vec![9]),
    ];
    for (n, (kind, payload)) in forged.into_iter().enumerate() {
        let kind = ["", "promotion.attempt", "promotion.outcome"][kind as usize];
        let position = f.journal.stream_version(&stream);
        f.journal
            .append(Command {
                key: CommandKey::new(format!("forged/{n}")).expect("key"),
                stream: stream.clone(),
                expected: ExpectedVersion::Exact(position),
                events: vec![NewEvent {
                    kind: EventKind::new(kind).expect("kind"),
                    schema: 1,
                    artifacts: Vec::new(),
                    payload,
                }],
            })
            .expect("append");
    }
    f.restart();
    assert_eq!(f.phase(&id), Phase::Prepared);
    assert_eq!(f.promotions.rejected().len(), 2);
}

#[test]
fn configuration_cannot_redirect_or_widen_the_update() {
    let f = Fixture::new();
    let branch = Branch::new("main").expect("branch");
    let url = f.remote_dir.to_string_lossy().into_owned();
    let decoy = f.repo.root.join("decoy.git");
    support::run(
        &f.repo.root,
        &["init", "--quiet", "--bare", "decoy.git"],
        b"",
        None,
    )
    .expect("init decoy");
    let decoy = decoy.to_string_lossy().into_owned();
    let config = |args: &[&str]| f.repo.git(&[&["config"][..], args].concat(), b"");
    let unset = |key: &str| f.repo.git(&["config", "--unset-all", key], b"");
    let candidate = f.candidate("c1");

    // pushInsteadOf would send the update elsewhere than reads look.
    config(&[&format!("url.{decoy}.pushInsteadOf"), &url]);
    let mut remote = f.git_remote();
    assert!(remote.read(&branch).is_err());
    assert!(matches!(
        remote.compare_and_swap(&branch, &f.base, &candidate),
        Cas::NotSent(_)
    ));
    unset(&format!("url.{decoy}.pushinsteadof"));
    // insteadOf rewrites both, to a destination nobody named.
    config(&[&format!("url.{decoy}.insteadOf"), &url]);
    assert!(f.git_remote().read(&branch).is_err());
    unset(&format!("url.{decoy}.insteadof"));
    // A remote name can carry several push URLs.
    f.repo.git(&["remote", "add", "origin", &url], b"");
    let mut named = GitRemote::new(repo_id(), &f.repo.dir(), "origin", Duration::from_secs(30));
    assert!(matches!(
        named.compare_and_swap(&branch, &f.base, &candidate),
        Cas::NotSent(_)
    ));
    assert_eq!(f.remote_main(), f.main, "nothing was pushed");

    // push.followTags would publish an annotated tag on the candidate.
    f.repo.git(
        &[
            "tag",
            "-a",
            "-m",
            "t",
            "v1",
            &continuum_git::hex(&candidate),
        ],
        b"",
    );
    config(&["push.followTags", "true"]);
    assert_eq!(
        f.git_remote()
            .compare_and_swap(&branch, &f.base, &candidate),
        Cas::Updated
    );
    let tags = support::run(&f.remote_dir, &["tag", "--list"], b"", None).expect("tags");
    assert_eq!(tags, "", "only the leased branch moved");
}
