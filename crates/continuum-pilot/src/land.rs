//! Lands one named pull request: settle what an earlier run left open, turn
//! the reviewers' approvals of the exact head into a grant for that head
//! alone, and promote it through `continuum-merge`.

use crate::preflight::{Block, ReadOnly, blocks, github};
use crate::{Plan, SignError, Signed};
use continuum_authority::{
    Authority, Clock, Grant, GrantId, Level, Millis, Policy, SystemClock, Target,
};
use continuum_coordinator::JobId;
use continuum_git::ObjectReader;
use continuum_group::Group;
use continuum_journal::{Cursor, Journal};
use continuum_kernel::GitObjectId;
use continuum_merge::{
    Fetch, FetchError, HostedRemote, Hosting, Landing, Ledger, Login, Merges, PullNumber,
    PullState, Review, Trace, assess, review_evidence,
};
use continuum_ports::{AuthContext, GroupDefinition, Permission, Principal};
use continuum_promotion::{Blocker, Disposition, Phase, Promotions, Recovered, RetryPolicy};
use continuum_validation::{Artifacts, Evidence, Inputs};
use std::cell::Cell;
use std::collections::BTreeSet;
use std::fmt;
use std::num::NonZeroU32;
use std::path::Path;

/// Who asks for every landing. It is never an approver.
const ACTOR: &str = "converge:pilot";
/// How long a grant lasts. It also never outlives the plan.
const GRANT_MS: u64 = 10 * 60 * 1000;

type Failure = Box<dyn std::error::Error + Send + Sync>;

/// Why nothing was landed, or why it is not known whether something was.
#[derive(Debug)]
pub enum LandError {
    /// The plan does not name this pull request.
    NotInPlan(PullNumber),
    Blocked(Vec<Block>),
    /// An earlier merge request may still take effect. Nothing else lands until
    /// GitHub shows it merged, or a person closes that pull request.
    Unsettled(PullNumber),
    /// The head did not pass validation.
    NotValidated(PullNumber),
    /// GitHub refused the merge. It cannot take effect later.
    Refused(PullNumber),
    /// The ledger was made under other bounds.
    OtherPlan,
    Failed(Failure),
}

impl fmt::Display for LandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInPlan(pull) => write!(f, "the plan does not name {pull}"),
            Self::Blocked(blocks) => {
                f.write_str("held:")?;
                blocks.iter().try_for_each(|b| write!(f, "\n  - {b}"))
            }
            Self::Unsettled(pull) => write!(
                f,
                "the outcome of merging {pull} is unknown; the next run reads it before anything else"
            ),
            Self::NotValidated(pull) => write!(f, "{pull} did not pass validation"),
            Self::Refused(pull) => write!(f, "GitHub refused to merge {pull}"),
            Self::OtherPlan => f.write_str("the ledger belongs to another plan"),
            Self::Failed(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for LandError {}

pub(crate) fn failed(e: impl Into<Failure>) -> LandError {
    LandError::Failed(e.into())
}

/// A validated head, as `continuum_shadow::engine::Passed` holds it.
pub(crate) struct Validated<'a, A: Artifacts> {
    pub job: JobId,
    pub group: &'a Group,
    pub inputs: &'a Inputs,
    pub evidence: &'a Evidence,
    pub logs: &'a A,
}

/// The pilot's journal: its policy, grants, decisions and merges. One per
/// branch, opened by [`Signed::book`] and kept for the whole pilot; opening
/// it locks out a second landing.
pub struct Book {
    /// The one plan it lands for. No landing can bring another.
    signed: Signed,
    journal: Journal,
    authority: Authority,
    promotions: Promotions,
}

impl Book {
    /// Open the journal in `dir`. Once it has recorded anything, it serves only
    /// the plan it did that for: any change to it, even its window, is refused.
    pub(crate) fn open(dir: &Path, signed: Signed) -> Result<Self, LandError> {
        let mut private = std::fs::DirBuilder::new();
        // Whatever the umask, or the next run would refuse it.
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut private, 0o700);
        private.recursive(true).create(dir).map_err(failed)?;
        let (journal, _) = Journal::open(dir.join("journal")).map_err(failed)?;
        // The journal's lock is held, so nothing else writes this file.
        let path = dir.join("plan.json");
        if journal.head() == Cursor::START {
            std::fs::write(&path, signed.plan().to_json()).map_err(failed)?;
        } else {
            let kept = std::fs::read_to_string(&path).map_err(failed)?;
            if Plan::from_json(&kept).map_err(failed)? != *signed.plan() {
                return Err(LandError::OtherPlan);
            }
        }
        let retry = RetryPolicy {
            max_attempts: NonZeroU32::MIN,
        };
        Ok(Self {
            authority: Authority::load(&journal, Box::new(SystemClock)).map_err(failed)?,
            promotions: Promotions::load(&journal, retry, Box::new(SystemClock)).map_err(failed)?,
            journal,
            signed,
        })
    }

    pub fn plan(&self) -> &Plan {
        self.signed.plan()
    }

    fn ledger(&mut self) -> Ledger<'_> {
        Ledger {
            journal: &mut self.journal,
            authority: &mut self.authority,
            promotions: &mut self.promotions,
        }
    }

    /// Read the outcome of any merge an earlier run asked for, and close
    /// operations that can no longer merge anything. Only reads GitHub.
    pub(crate) fn settle<F: Fetch>(
        &mut self,
        objects: &mut dyn ObjectReader,
        fetch: &F,
    ) -> Result<(), LandError> {
        let plan = &self.plan().clone();
        let Some(&any) = plan.pulls.first() else {
            return Ok(());
        };
        let mut hosting = github(plan, ReadOnly(fetch)).map_err(failed)?;
        let found = self
            .promotions
            .recover(
                &mut self.journal,
                &mut HostedRemote::new(&mut hosting, any),
                objects,
            )
            .map_err(failed)?;
        for Recovered {
            id, disposition, ..
        } in found
        {
            match disposition {
                Disposition::Settled(Phase::Confirmed) => {
                    Merges::record_landed(&mut self.ledger(), &mut hosting, &id).map_err(failed)?;
                    continue;
                }
                Disposition::Settled(_) => continue,
                Disposition::Blocked(Blocker::Unreadable(e)) => return Err(failed(e)),
                Disposition::Resume { .. } | Disposition::Blocked(_) => {}
            }
            // The branch still reads as it was, which does not show that a
            // request already sent will not merge. Only a pull request closed
            // unmerged does: GitHub cannot merge that one any more.
            let sent = self.promotions.get(&id).is_some_and(|op| op.attempts > 0);
            let trace = Merges::trace(&self.journal, &self.promotions, &id).map_err(failed)?;
            if let Some(trace) = trace
                && sent
                && hosting.pull(trace.pull).map_err(failed)?.state != PullState::Closed
            {
                return Err(LandError::Unsettled(trace.pull));
            }
            self.promotions
                .cancel(&mut self.journal, &actor(plan)?, &id)
                .map_err(failed)?;
        }
        Ok(())
    }

    /// Put the plan's bounds in force: its one branch and its approvers, at
    /// Level 2, as its signer, the one admin.
    fn adopt(&mut self, plan: &Plan) -> Result<u64, LandError> {
        let repository = &plan.repository;
        let signer = principal(&plan.signer)?;
        let admins = BTreeSet::from([signer.clone()]);
        let wanted = Policy {
            level: Level::Preparation,
            branches: [plan.branch.clone()].into(),
            approvers: plan.approvers().map(principal).collect::<Result<_, _>>()?,
            min_approvals: plan.rules.min_approvals(),
            admins: admins.clone(),
        };
        let current = self.authority.policy(repository);
        let current = current.map(|p| (p.version, p.policy.clone()));
        let version = match current {
            Some((version, policy)) if policy == wanted => return Ok(version),
            Some((version, policy)) if policy == Policy::initial(admins.clone()) => version,
            Some(_) => return Err(LandError::OtherPlan),
            None => self
                .authority
                .install(&mut self.journal, repository, admins)
                .map_err(failed)?,
        };
        self.authority
            .change_policy(
                &mut self.journal,
                &AuthContext::new(signer, []),
                None,
                repository,
                version,
                wanted,
            )
            .map_err(failed)
    }

    /// One grant for exactly `target`, approved by each of `reviews`.
    fn grant(
        &mut self,
        plan: &Plan,
        pull: PullNumber,
        target: &Target,
        reviews: &[Review],
    ) -> Result<GrantId, LandError> {
        let policy_version = self.adopt(plan)?;
        let first = reviews.first();
        let first = first.ok_or_else(|| failed("no approval to record"))?;
        let now = SystemClock.now().0;
        let grant = Grant {
            target: target.clone(),
            actor: actor(plan)?.principal().clone(),
            policy_version,
            not_before: Millis(now.max(plan.starts.saturating_mul(1000))),
            expires: Millis((now + GRANT_MS).min(plan.ends.saturating_mul(1000))),
        };
        let issuer = AuthContext::new(principal(&first.reviewer)?, []);
        let id = self
            .authority
            .issue(&mut self.journal, &issuer, grant)
            .map_err(failed)?;
        for review in reviews {
            let approver = AuthContext::new(principal(&review.reviewer)?, []);
            let evidence = review_evidence(&plan.repository, pull, review);
            self.authority
                .approve(&mut self.journal, &approver, &id, evidence)
                .map_err(failed)?;
        }
        Ok(id)
    }
}

/// Stands between the last check and GitHub: the merge request leaves only while
/// the plan is still switched on. Notes whether the request is known to have no
/// effect. A lost answer or a server error does not show that.
struct Gate<'a, F: Fetch> {
    fetch: &'a F,
    signed: Signed,
    refused: &'a Cell<bool>,
    stopped: &'a Cell<Option<SignError>>,
}

impl<F: Fetch> Fetch for Gate<'_, F> {
    fn get(&self, path: &str) -> Result<Vec<u8>, FetchError> {
        self.fetch.get(path)
    }

    fn put(&self, path: &str, body: &[u8]) -> Result<Vec<u8>, FetchError> {
        if let Err(e) = self.signed.active() {
            let message = format!("not sent: {e}");
            self.refused.set(true);
            self.stopped.set(Some(e));
            // Counts as a refusal: without a status it may have been applied.
            let status = Some(403);
            return Err(FetchError { status, message });
        }
        let reply = self.fetch.put(path, body);
        let status = reply.as_ref().err().and_then(|e| e.status);
        self.refused.set(matches!(status, Some(400..=499)));
        reply
    }
}

/// Merge `pull` at exactly `head`, the commit `validated` is about, and say
/// what became of it. Everything is read again first, and again right before
/// the merge; a hold sends nothing.
pub(crate) fn land<F: Fetch, A: Artifacts>(
    pull: PullNumber,
    head: &GitObjectId,
    validated: &Validated<'_, A>,
    objects: &mut dyn ObjectReader,
    book: &mut Book,
    fetch: &F,
) -> Result<Trace, LandError> {
    book.settle(objects, fetch)?;
    // Someone may have switched the pilot off since the journal was opened.
    book.signed.active().map_err(failed)?;
    let plan = &book.plan().clone();
    check(plan, pull, head, fetch)?;
    let auth = actor(plan)?;
    let (refused, stopped) = (Cell::new(false), Cell::new(None));
    let gate = Gate {
        fetch,
        signed: book.signed.clone(),
        refused: &refused,
        stopped: &stopped,
    };
    let mut hosting = github(plan, gate).map_err(failed)?;

    let pins = validated.group.pins().iter();
    let pins = pins.map(|p| (p.transaction.clone(), p.version)).collect();
    let target = Target {
        repository: plan.repository.clone(),
        branch: plan.branch.clone(),
        expected_base: validated.inputs.base().clone(),
        candidate: head.clone(),
        group: GroupDefinition::new(pins).map_err(failed)?,
    };
    let seen = Merges::observe(&mut hosting, &target, pull).map_err(failed)?;
    let approved = assess(&plan.rules, &target, &seen)
        .map_err(|holds| LandError::Blocked(holds.into_iter().map(Block::Held).collect()))?;
    let grant = book.grant(plan, pull, &target, &approved.reviews)?;

    let merges = Merges::new(plan.rules.clone());
    let landing = Landing {
        job: validated.job,
        pull,
        target,
        grant,
        group: validated.group,
        inputs: validated.inputs,
        evidence: Some(validated.evidence),
        artifacts: validated.logs,
    };
    let prepared = merges
        .prepare(&mut book.ledger(), &auth, &mut hosting, objects, landing)
        .map_err(failed)?;
    let operation = prepared.operation;
    let phase = merges
        .promote(
            &mut book.ledger(),
            &auth,
            &prepared.permit,
            &mut hosting,
            &operation,
        )
        .map_err(failed)?;
    if matches!(phase, Phase::OutcomeUnknown { .. }) {
        Merges::reconcile(&mut book.ledger(), &mut hosting, &operation).map_err(failed)?;
    } else if refused.get() && !phase.is_final() {
        // GitHub said no or was never asked, so nothing can merge later.
        book.promotions
            .cancel(&mut book.journal, &auth, &operation)
            .map_err(failed)?;
    }
    if let Some(e) = stopped.take() {
        return Err(failed(e));
    }
    Merges::trace(&book.journal, &book.promotions, &operation)
        .map_err(failed)?
        .ok_or_else(|| failed("the landing left no trace"))
}

/// Whether `pull` is in the plan and nothing holds it at `head` now. Reads only.
pub(crate) fn check<F: Fetch>(
    plan: &Plan,
    pull: PullNumber,
    head: &GitObjectId,
    fetch: &F,
) -> Result<(), LandError> {
    if !plan.pulls.contains(&pull) {
        return Err(LandError::NotInPlan(pull));
    }
    let now = SystemClock.now().0 / 1000;
    let blocks = blocks(plan, fetch, pull, Some(head), now).map_err(failed)?;
    if blocks.is_empty() {
        Ok(())
    } else {
        Err(LandError::Blocked(blocks))
    }
}

fn actor(plan: &Plan) -> Result<AuthContext, LandError> {
    let actor = Principal::new(ACTOR).map_err(failed)?;
    let promote = (Permission::Promote, plan.repository.clone());
    Ok(AuthContext::new(actor, [promote]))
}

fn principal(login: &Login) -> Result<Principal, LandError> {
    Principal::new(login.as_str()).map_err(failed)
}
