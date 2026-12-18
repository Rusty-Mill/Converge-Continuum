//! The review and merge path end to end: a real candidate validated by
//! `continuum-validation`, granted and approved in `continuum-authority`,
//! gated on a scripted hosting provider, and promoted through
//! `continuum-promotion` to a real bare remote or a scripted one.
#[path = "../../continuum-promotion/tests/common/mod.rs"]
mod common;

use common::*;
use continuum_coordinator::JobId;
use continuum_merge::{
    CheckRun, CheckState, Hold, Hosting, HostingError, Landing, Ledger, Login, MergeError, Merges,
    Prepared, Protection, Provider, Pull, PullNumber, PullState, RequiredCheck, Review,
    ReviewState, Rules, review_evidence,
};

/// GitHub Actions' App id: the trusted producer of `ci`.
const ACTIONS: u64 = 15368;

const JOB: JobId = JobId([5; 32]);
const PR: PullNumber = PullNumber(7);

/// A scripted provider: one pull request, its check runs and reviews.
struct Forge {
    repository: RepositoryId,
    pull: Pull,
    checks: Vec<CheckRun>,
    reviews: Vec<Review>,
    down: bool,
}

impl Forge {
    /// Open, authored by `bot`, head `head`, `ci` green and approved by alice.
    fn ready(head: &GitObjectId) -> Self {
        Self {
            repository: repo_id(),
            pull: Pull {
                number: PR,
                state: PullState::Open,
                draft: false,
                author: login("bot"),
                base_branch: "main".into(),
                head: head.clone(),
                protection: Protection::Satisfied,
            },
            checks: vec![run(1, head, CheckState::Succeeded)],
            reviews: vec![review(1, "alice", head, ReviewState::Approved)],
            down: false,
        }
    }

    fn up(&self) -> Result<(), HostingError> {
        if self.down {
            return Err(HostingError("HTTP 502".into()));
        }
        Ok(())
    }
}

impl Hosting for Forge {
    fn repository(&self) -> &RepositoryId {
        &self.repository
    }
    fn pull(&mut self, _: PullNumber) -> Result<Pull, HostingError> {
        self.up()?;
        Ok(self.pull.clone())
    }
    fn checks(&mut self, commit: &GitObjectId) -> Result<Vec<CheckRun>, HostingError> {
        self.up()?;
        Ok(self
            .checks
            .iter()
            .filter(|r| &r.head == commit)
            .cloned()
            .collect())
    }
    fn reviews(&mut self, _: PullNumber) -> Result<Vec<Review>, HostingError> {
        self.up()?;
        Ok(self.reviews.clone())
    }
}

fn login(name: &str) -> Login {
    Login::new(name).expect("login")
}

fn run(id: u64, head: &GitObjectId, state: CheckState) -> CheckRun {
    CheckRun {
        id,
        name: "ci".into(),
        app: ACTIONS,
        head: head.clone(),
        state,
    }
}

fn review(id: u64, who: &str, commit: &GitObjectId, state: ReviewState) -> Review {
    Review {
        id,
        reviewer: login(who),
        commit: commit.clone(),
        state,
    }
}

fn merges() -> Merges {
    let ci = RequiredCheck {
        name: "ci".into(),
        app: ACTIONS,
    };
    Merges::new(Rules::new([ci].into(), NonZeroU8::MIN).expect("rules"))
}

/// Gate and prepare `candidate` for PR #7 under a fresh grant to `bot`.
fn land(
    f: &mut Fixture,
    forge: &mut Forge,
    remote: &mut dyn Remote,
    candidate: &GitObjectId,
) -> Result<Prepared, MergeError> {
    let target = f.target(candidate);
    let grant = f.grant(&target);
    land_with(f, forge, remote, target, grant)
}

fn land_with(
    f: &mut Fixture,
    forge: &mut Forge,
    remote: &mut dyn Remote,
    target: Target,
    grant: GrantId,
) -> Result<Prepared, MergeError> {
    let mut objects = GitCli::open(&f.repo.dir()).expect("open");
    merges().prepare(
        &mut Ledger {
            journal: &mut f.journal,
            authority: &mut f.authority,
            promotions: &mut f.promotions,
        },
        &auth("bot", true),
        &mut Provider {
            hosting: forge,
            remote,
        },
        &mut objects,
        Landing {
            job: JOB,
            pull: PR,
            target,
            grant,
            inputs: &f.inputs,
            evidence: Some(&f.evidence),
            artifacts: &f.artifacts,
        },
    )
}

fn push(
    f: &mut Fixture,
    forge: &mut Forge,
    remote: &mut dyn Remote,
    prepared: &Prepared,
) -> Result<Phase, MergeError> {
    merges().promote(
        &mut Ledger {
            journal: &mut f.journal,
            authority: &mut f.authority,
            promotions: &mut f.promotions,
        },
        &auth("bot", true),
        &prepared.permit,
        &mut Provider {
            hosting: forge,
            remote,
        },
        &prepared.operation,
    )
}

fn held(result: Result<impl std::fmt::Debug, MergeError>) -> Vec<Hold> {
    match result {
        Err(MergeError::Held(holds)) => holds,
        other => panic!("expected a hold, got {other:?}"),
    }
}

fn nothing_recorded(f: &Fixture) {
    assert_eq!(f.promotions.pending().count(), 0, "no intent recorded");
}

#[test]
fn a_job_s_pull_request_lands_and_traces_to_the_merged_commit() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let mut forge = Forge::ready(&candidate);
    let mut remote = f.git_remote();
    let prepared = land(&mut f, &mut forge, &mut remote, &candidate).expect("prepare");
    assert_eq!(prepared.approved.reviews.len(), 1);
    assert_eq!(f.remote_main(), f.main, "preparing touches nothing remote");

    assert_eq!(
        push(&mut f, &mut forge, &mut remote, &prepared).expect("promote"),
        Phase::Confirmed
    );
    assert_eq!(f.remote_main(), continuum_git::hex(&candidate));

    f.restart();
    let trace = Merges::trace(&f.journal, &f.promotions, &prepared.operation)
        .expect("trace")
        .expect("linked");
    assert_eq!((trace.job, trace.pull), (JOB, PR));
    assert_eq!(trace.head, candidate);
    assert_eq!(trace.phase, Phase::Confirmed);
    assert_eq!(trace.merged, Some(candidate));
}

#[test]
fn a_stale_head_holds_before_and_after_preparing() {
    let mut f = Fixture::new();
    let (c1, c2) = (f.candidate("c1"), f.candidate("c2"));
    let mut remote = Scripted::at(&f.base);

    // The pull request's head is not the candidate: nothing is recorded.
    let mut forge = Forge::ready(&c2);
    let holds = held(land(&mut f, &mut forge, &mut remote, &c1));
    assert!(holds.contains(&Hold::StaleHead(c2.clone())), "{holds:?}");
    nothing_recorded(&f);

    // The head moves after preparing: the fresh gate holds and nothing is sent.
    let mut forge = Forge::ready(&c1);
    let prepared = land(&mut f, &mut forge, &mut remote, &c1).expect("prepare");
    forge.pull.head = c2.clone();
    let holds = held(push(&mut f, &mut forge, &mut remote, &prepared));
    assert_eq!(holds, vec![Hold::StaleHead(c2)]);
    assert_eq!(remote.sent, 0);
    assert_eq!(f.phase(&prepared.operation), Phase::Prepared);
}

#[test]
fn a_changed_base_holds_and_sends_nothing() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let moved = f.candidate("someone else");
    let mut forge = Forge::ready(&candidate);

    let mut remote = Scripted::at(&moved);
    let holds = held(land(&mut f, &mut forge, &mut remote, &candidate));
    assert_eq!(holds, vec![Hold::BaseMoved(Some(moved.clone()))]);
    nothing_recorded(&f);

    let mut remote = Scripted::at(&f.base);
    let prepared = land(&mut f, &mut forge, &mut remote, &candidate).expect("prepare");
    remote.value = Some(moved.clone());
    let holds = held(push(&mut f, &mut forge, &mut remote, &prepared));
    assert_eq!(holds, vec![Hold::BaseMoved(Some(moved))]);
    assert_eq!(remote.sent, 0);
}

#[test]
fn approval_is_required_on_the_provider_and_in_the_authority() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let mut remote = Scripted::at(&f.base);

    // No review, or only the author's own: held.
    let mut forge = Forge::ready(&candidate);
    forge.reviews = vec![review(1, "BOT", &candidate, ReviewState::Approved)];
    assert_eq!(
        held(land(&mut f, &mut forge, &mut remote, &candidate)),
        vec![Hold::Approvals { have: 0, need: 1 }]
    );
    // An approval of an earlier head is stale.
    forge.reviews = vec![review(1, "alice", &f.base, ReviewState::Approved)];
    assert_eq!(
        held(land(&mut f, &mut forge, &mut remote, &candidate)),
        vec![Hold::Approvals { have: 0, need: 1 }]
    );
    nothing_recorded(&f);

    // Approved on the provider, but the grant has no authority approval: denied.
    // (A window unlike the fixture's, so this is not the grant bob approved above.)
    let mut forge = Forge::ready(&candidate);
    let target = f.target(&candidate);
    let version = f.authority.policy(&repo_id()).expect("policy").version;
    let grant = f
        .authority
        .issue(
            &mut f.journal,
            &auth("alice", false),
            Grant {
                target: target.clone(),
                actor: who("bot"),
                policy_version: version,
                not_before: Millis(0),
                expires: Millis(9_999),
            },
        )
        .expect("issue");
    let err = land_with(&mut f, &mut forge, &mut remote, target, grant).expect_err("denied");
    assert!(
        matches!(err, MergeError::Promotion(PromotionError::Denied(_))),
        "{err:?}"
    );
    nothing_recorded(&f);

    // The provider review is what the approver records in the authority.
    let evidence = review_evidence(&repo_id(), PR, &forge.reviews[0]);
    f.authority
        .approve(&mut f.journal, &auth("bob", false), &grant, evidence)
        .expect("approve");
    let target = f.target(&candidate);
    land_with(&mut f, &mut forge, &mut remote, target, grant).expect("prepare");
}

#[test]
fn failed_or_pending_checks_on_the_exact_head_hold() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let mut remote = Scripted::at(&f.base);
    let mut forge = Forge::ready(&candidate);
    forge
        .checks
        .push(run(2, &candidate, CheckState::Concluded("failure".into())));
    assert_eq!(
        held(land(&mut f, &mut forge, &mut remote, &candidate)),
        vec![Hold::CheckFailed {
            name: "ci".into(),
            conclusion: "failure".into()
        }]
    );
    // Green on another commit does not count for the candidate.
    forge.checks = vec![run(3, &f.base, CheckState::Succeeded)];
    assert_eq!(
        held(land(&mut f, &mut forge, &mut remote, &candidate)),
        vec![Hold::CheckMissing("ci".into())]
    );
    nothing_recorded(&f);

    // Green when prepared, re-run and pending at the promotion boundary.
    forge.checks = vec![run(4, &candidate, CheckState::Succeeded)];
    let prepared = land(&mut f, &mut forge, &mut remote, &candidate).expect("prepare");
    forge.checks.push(run(5, &candidate, CheckState::Pending));
    assert_eq!(
        held(push(&mut f, &mut forge, &mut remote, &prepared)),
        vec![Hold::CheckPending("ci".into())]
    );
    assert_eq!(remote.sent, 0);
}

#[test]
fn ambiguous_provider_outcomes_never_promote_blind() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let mut forge = Forge::ready(&candidate);

    // The provider cannot be read: nothing is recorded or sent.
    let mut remote = Scripted::at(&f.base);
    forge.down = true;
    let err = land(&mut f, &mut forge, &mut remote, &candidate).expect_err("down");
    assert!(matches!(err, MergeError::Hosting(_)), "{err:?}");
    nothing_recorded(&f);
    forge.down = false;

    // The remote applies the update and the reply is lost: outcome unknown,
    // not merged, until a read of the remote confirms it.
    let mut remote = Scripted::at(&f.base).then(&[Step::ApplyThenLose]);
    let prepared = land(&mut f, &mut forge, &mut remote, &candidate).expect("prepare");
    let phase = push(&mut f, &mut forge, &mut remote, &prepared).expect("promote");
    assert!(matches!(phase, Phase::OutcomeUnknown { .. }), "{phase:?}");
    let trace = Merges::trace(&f.journal, &f.promotions, &prepared.operation)
        .expect("trace")
        .expect("linked");
    assert_eq!(trace.merged, None);

    let phase = f
        .promotions
        .reconcile(&mut f.journal, &mut remote, &prepared.operation)
        .expect("reconcile");
    assert_eq!(phase, Phase::Confirmed);
    let trace = Merges::trace(&f.journal, &f.promotions, &prepared.operation)
        .expect("trace")
        .expect("linked");
    assert_eq!(trace.merged, Some(candidate));
    assert_eq!(remote.sent, 1, "exactly one update");
}

#[test]
fn a_head_already_on_the_branch_confirms_without_sending() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let mut forge = Forge::ready(&candidate);
    let mut remote = Scripted::at(&f.base);
    let prepared = land(&mut f, &mut forge, &mut remote, &candidate).expect("prepare");
    // Someone else pushed the same head; the provider now reports it merged.
    remote.value = Some(candidate.clone());
    forge.pull.state = PullState::Merged;
    assert_eq!(
        push(&mut f, &mut forge, &mut remote, &prepared).expect("promote"),
        Phase::Confirmed
    );
    assert_eq!(remote.sent, 0);
}

/// A remote whose branch is moved by someone else just before each queued read.
struct Moving {
    inner: Scripted,
    before_reads: VecDeque<Option<GitObjectId>>,
}

impl Remote for Moving {
    fn repository(&self) -> &RepositoryId {
        self.inner.repository()
    }
    fn read(&mut self, branch: &Branch) -> Result<Option<GitObjectId>, RemoteError> {
        if let Some(value) = self.before_reads.pop_front() {
            self.inner.value = value;
        }
        self.inner.read(branch)
    }
    fn compare_and_swap(
        &mut self,
        branch: &Branch,
        expected: &GitObjectId,
        new: &GitObjectId,
    ) -> Cas {
        self.inner.compare_and_swap(branch, expected, new)
    }
}

#[test]
fn a_landed_head_reverted_before_promoting_is_never_resent() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let mut forge = Forge::ready(&candidate);
    let mut scripted = Scripted::at(&f.base);
    let prepared = land(&mut f, &mut forge, &mut scripted, &candidate).expect("prepare");
    // The gate sees the head already landed (and the pull request closed,
    // its approval gone), then the branch goes back to the base before the
    // promotion's own read: nothing may be sent without a passing gate.
    forge.pull.state = PullState::Closed;
    forge.reviews.clear();
    let mut remote = Moving {
        inner: scripted,
        before_reads: [Some(candidate.clone()), Some(f.base.clone())].into(),
    };
    let phase = push(&mut f, &mut forge, &mut remote, &prepared).expect("promote");
    assert!(matches!(phase, Phase::Failed { .. }), "{phase:?}");
    assert_eq!(remote.inner.sent, 0);
    assert_eq!(remote.inner.value, Some(f.base.clone()));
}

#[test]
fn unsatisfied_hosting_protection_holds() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let mut forge = Forge::ready(&candidate);
    forge.pull.protection = Protection::Unsatisfied("blocked".into());
    let mut remote = Scripted::at(&f.base);
    assert_eq!(
        held(land(&mut f, &mut forge, &mut remote, &candidate)),
        vec![Hold::Protected("blocked".into())]
    );
    nothing_recorded(&f);
}

#[test]
fn a_provider_saying_merged_does_not_move_anything() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let mut forge = Forge::ready(&candidate);
    forge.pull.state = PullState::Merged;
    let mut remote = Scripted::at(&f.base);
    assert_eq!(
        held(land(&mut f, &mut forge, &mut remote, &candidate)),
        vec![Hold::NotOpen(PullState::Merged)]
    );
    assert_eq!(remote.value, Some(f.base.clone()));
}

#[test]
fn adapters_for_another_repository_are_refused() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let mut forge = Forge::ready(&candidate);
    forge.repository = RepositoryId::new("other").expect("repo");
    let mut remote = Scripted::at(&f.base);
    let err = land(&mut f, &mut forge, &mut remote, &candidate).expect_err("refused");
    assert!(matches!(err, MergeError::WrongRepository), "{err:?}");
}

#[test]
fn an_operation_links_to_one_job_and_pull_request() {
    let mut f = Fixture::new();
    let candidate = f.candidate("c1");
    let mut forge = Forge::ready(&candidate);
    let mut remote = Scripted::at(&f.base);
    let target = f.target(&candidate);
    let grant = f.grant(&target);
    let first = land_with(&mut f, &mut forge, &mut remote, target.clone(), grant).expect("first");
    // An identical retry replays the link.
    let again = land_with(&mut f, &mut forge, &mut remote, target.clone(), grant).expect("again");
    assert_eq!(first.operation, again.operation);
    // The same operation for another pull request is refused.
    forge.pull.number = PullNumber(8);
    let mut objects = GitCli::open(&f.repo.dir()).expect("open");
    let err = merges()
        .prepare(
            &mut Ledger {
                journal: &mut f.journal,
                authority: &mut f.authority,
                promotions: &mut f.promotions,
            },
            &auth("bot", true),
            &mut Provider {
                hosting: &mut forge,
                remote: &mut remote,
            },
            &mut objects,
            Landing {
                job: JOB,
                pull: PullNumber(8),
                target,
                grant,
                inputs: &f.inputs,
                evidence: Some(&f.evidence),
                artifacts: &f.artifacts,
            },
        )
        .expect_err("conflict");
    assert!(matches!(err, MergeError::LinkConflict), "{err:?}");
}
