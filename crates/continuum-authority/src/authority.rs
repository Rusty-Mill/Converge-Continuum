//! Journal-backed policy, grants and audited decisions.

use continuum_journal::{
    Command, CommandKey, Cursor, EventKind, ExpectedVersion, Journal, JournalError, NewEvent,
    RecordedEvent, ReplayError, StreamId,
};
use continuum_ports::{AuthContext, EvidenceRef, Permission, Principal, RepositoryId};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use crate::{
    AuthorityError, Refusal,
    codec::{self, Event},
    evaluate::{GrantState, PolicyAt, evaluate},
    model::{
        Decision, DecisionRecord, Denial, Grant, GrantId, Level, Millis, Policy, Request, Stage,
        Verdict,
    },
};

const SCHEMA: u16 = 1;

/// Where decision times come from. The authority reads it itself, so the party
/// being authorized cannot choose the time its grant is checked at.
pub trait Clock {
    fn now(&self) -> Millis;
}

/// The system wall clock. A time before the Unix epoch reads as 0.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Millis {
        let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        Millis(since.map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)))
    }
}

/// Proof that a promotion was allowed when prepared. The only way to reach the
/// promotion-boundary check, [`Authority::recheck`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Permit {
    pub prepared: Decision,
    request: Request,
}

impl Permit {
    pub fn request(&self) -> &Request {
        &self.request
    }
}

/// The projection of the journal's `authority.*` events.
#[derive(Clone, Debug, Default)]
struct State {
    policies: BTreeMap<RepositoryId, (u64, Policy)>,
    /// Repositories installed with one admin whose admins never changed, so
    /// nobody could cosign. Any change of admins ends it for good.
    solo: BTreeSet<RepositoryId>,
    grants: BTreeMap<GrantId, GrantState>,
    /// Latest decision time per repository: decision times never go backwards.
    last_at: BTreeMap<RepositoryId, Millis>,
    /// Decisions accepted on replay, in journal order.
    decisions: Vec<Decision>,
    /// Journal sequence numbers of `authority.*` events that confer nothing.
    rejected: Vec<u64>,
}

/// Promotion authority for every repository in one journal.
///
/// State is a projection of the journal's `authority.*` events: each call first
/// catches up from the last applied cursor, so other writers of the same journal
/// are seen. Every event is re-checked against the rules of the command that
/// writes it, on the stream that command uses; one that fails (a direct journal
/// write that skipped the rules, a malformed payload, a wrong stream) confers
/// nothing and is listed by [`Authority::rejected`]. Events of other kinds are skipped.
pub struct Authority {
    cursor: Cursor,
    state: State,
    clock: Box<dyn Clock>,
}

impl fmt::Debug for Authority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Authority")
            .field("cursor", &self.cursor)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl Authority {
    /// Rebuild state from the whole journal. Decisions take their time from `clock`.
    pub fn load(journal: &Journal, clock: Box<dyn Clock>) -> Result<Self, AuthorityError> {
        let mut authority = Self {
            cursor: Cursor::START,
            state: State::default(),
            clock,
        };
        authority.sync(journal)?;
        Ok(authority)
    }

    /// The current policy of `repository` and its version.
    pub fn policy(&self, repository: &RepositoryId) -> Option<PolicyAt<'_>> {
        self.state.policy(repository)
    }

    pub fn grant(&self, id: &GrantId) -> Option<&GrantState> {
        self.state.grants.get(id)
    }

    /// Sequence numbers of `authority.*` events that were refused when replayed.
    pub fn rejected(&self) -> &[u64] {
        &self.state.rejected
    }

    /// Install [`Policy::initial`] for `repository` with `admins`: operator
    /// configuration. It promotes nothing; widening it needs two admins, or the only
    /// one if `admins` names just one ([`Authority::change_policy`]). Refused once a policy exists. Returns its version.
    pub fn install(
        &mut self,
        journal: &mut Journal,
        repository: &RepositoryId,
        admins: BTreeSet<Principal>,
    ) -> Result<u64, AuthorityError> {
        self.sync(journal)?;
        let event = Event::Policy {
            repository: repository.clone(),
            author: None,
            cosigner: None,
            policy: Policy::initial(admins),
        };
        self.state.check(&event)?;
        self.commit_policy(journal, repository, 0, event)
    }

    /// Replace the policy of `repository` at version `expected` with `next`.
    ///
    /// `auth` must be a current admin. A change that gives anyone more authority
    /// also needs `cosigner`, a different current admin, and may not add either of
    /// them to `approvers` or `admins`. Only the admin a repository was installed
    /// with, as its only one ever, needs no cosigner. Level 3 is refused. Returns the new version.
    pub fn change_policy(
        &mut self,
        journal: &mut Journal,
        auth: &AuthContext,
        cosigner: Option<&AuthContext>,
        repository: &RepositoryId,
        expected: u64,
        next: Policy,
    ) -> Result<u64, AuthorityError> {
        self.sync(journal)?;
        let event = Event::Policy {
            repository: repository.clone(),
            author: Some(auth.principal().clone()),
            cosigner: cosigner.map(|c| c.principal().clone()),
            policy: next,
        };
        self.state.check(&event)?;
        self.commit_policy(journal, repository, expected, event)
    }

    /// Issue a manual grant under the current policy. The issuer must be one of its
    /// approvers or admins. Issuing the same grant again returns the same id.
    /// Issuing grants nothing by itself: approvals and the decision checks follow.
    pub fn issue(
        &mut self,
        journal: &mut Journal,
        auth: &AuthContext,
        grant: Grant,
    ) -> Result<GrantId, AuthorityError> {
        self.sync(journal)?;
        if grant.expires <= grant.not_before {
            return Err(AuthorityError::Invalid(
                "Grant: expires must follow not_before",
            ));
        }
        let id = codec::grant_id(&grant);
        let event = Event::Grant {
            issuer: auth.principal().clone(),
            grant,
        };
        match self.state.check(&event) {
            Err(AuthorityError::Refused(Refusal::AlreadyIssued)) => return Ok(id),
            other => other?,
        }
        let key = format!("authority/grant/{}", hex(&id.0));
        self.commit(journal, &key, ExpectedVersion::NoStream, event)?;
        Ok(id)
    }

    /// Record the caller's approval of `grant`, with its evidence. The caller must
    /// be a current approver and not the grant's actor, and the grant must be live:
    /// not revoked, not expired, issued under the current policy.
    pub fn approve(
        &mut self,
        journal: &mut Journal,
        auth: &AuthContext,
        grant: &GrantId,
        evidence: EvidenceRef,
    ) -> Result<(), AuthorityError> {
        self.sync(journal)?;
        let approver = auth.principal();
        let event = Event::Approval {
            grant: *grant,
            approver: approver.clone(),
            evidence,
        };
        match self.state.check(&event) {
            Err(AuthorityError::Refused(Refusal::AlreadyApproved))
                if self.state.approval(grant, approver) == Some(&evidence) =>
            {
                return Ok(());
            }
            other => other?,
        }
        if let Some(state) = self.state.grants.get(grant) {
            if self.clock.now() >= state.grant.expires {
                return Err(AuthorityError::Refused(Refusal::Expired));
            }
            let current = self.state.policy(&state.grant.target.repository);
            if current.map(|p| p.version) != Some(state.grant.policy_version) {
                return Err(AuthorityError::Refused(Refusal::StalePolicy));
            }
        }
        let mut hash = Sha256::new();
        hash.update(grant.0);
        hash.update(approver.as_str().as_bytes());
        let key = format!("authority/approval/{}", hex(&hash.finalize()));
        self.commit(journal, &key, ExpectedVersion::Any, event)
    }

    /// Revoke `grant`. Its actor, or a current approver or admin, may revoke it.
    /// Revoking a revoked grant does nothing.
    pub fn revoke(
        &mut self,
        journal: &mut Journal,
        auth: &AuthContext,
        grant: &GrantId,
    ) -> Result<(), AuthorityError> {
        self.sync(journal)?;
        let event = Event::Revocation {
            grant: *grant,
            by: auth.principal().clone(),
        };
        match self.state.check(&event) {
            Err(AuthorityError::Refused(Refusal::Revoked)) => return Ok(()),
            other => other?,
        }
        let key = format!("authority/revocation/{}", hex(&grant.0));
        self.commit(journal, &key, ExpectedVersion::Any, event)
    }

    /// Decide `request` when preparing a promotion, and record the decision,
    /// allowed or denied. An allowed decision comes with the [`Permit`] that the
    /// promotion boundary re-checks.
    pub fn authorize(
        &mut self,
        journal: &mut Journal,
        auth: &AuthContext,
        request: Request,
    ) -> Result<(Decision, Option<Permit>), AuthorityError> {
        let decision = self.decide(journal, auth, &request, Stage::Prepare)?;
        let permit = decision.allowed().then(|| Permit {
            prepared: decision.clone(),
            request,
        });
        Ok((decision, permit))
    }

    /// Decide the permitted request again at the promotion boundary, against the
    /// state and time now (revocations, expiry, policy changes since), and record it.
    /// Promote only if this decision is allowed.
    pub fn recheck(
        &mut self,
        journal: &mut Journal,
        auth: &AuthContext,
        permit: &Permit,
    ) -> Result<Decision, AuthorityError> {
        self.decide(journal, auth, &permit.request, Stage::Promote)
    }

    fn decide(
        &mut self,
        journal: &mut Journal,
        auth: &AuthContext,
        request: &Request,
        stage: Stage,
    ) -> Result<Decision, AuthorityError> {
        self.sync(journal)?;
        let repository = &request.target.repository;
        let now = self.clock.now();
        if let Some(&last) = self.state.last_at.get(repository)
            && now < last
        {
            return Err(AuthorityError::ClockRegressed { last, now });
        }
        let policy = self.state.policy(repository);
        let grant = request.grant.and_then(|id| self.state.grants.get(&id));
        let (verdict, approvals) = evaluate(auth, policy, grant, request, now);
        let record = DecisionRecord {
            stage,
            target: request.target.clone(),
            actor: auth.principal().clone(),
            evidence: request.evidence.clone(),
            grant: request.grant,
            policy_version: policy.map(|p| p.version),
            approvals,
            at: now,
            verdict,
        };
        let id = codec::decision_id(&record);
        let event = Event::Decision(record.clone());
        let stream = event.stream()?;
        // Keyed by stream position, so every attempt is its own record, even an
        // identical one in the same millisecond.
        let position = journal.stream_version(&stream);
        let key = format!(
            "authority/decision/{}/{}",
            digest_hex(repository.as_str()),
            position + 1
        );
        self.commit(journal, &key, expected_at(position), event)?;
        Ok(Decision { id, record })
    }

    /// The audited decisions accepted on replay, in journal order. Catches up first.
    pub fn decisions(&mut self, journal: &Journal) -> Result<&[Decision], AuthorityError> {
        self.sync(journal)?;
        Ok(&self.state.decisions)
    }

    fn commit_policy(
        &mut self,
        journal: &mut Journal,
        repository: &RepositoryId,
        expected: u64,
        event: Event,
    ) -> Result<u64, AuthorityError> {
        let actual = self.state.policy(repository).map_or(0, |p| p.version);
        if actual != expected {
            return Err(AuthorityError::PolicyConflict { expected, actual });
        }
        let position = journal.stream_version(&event.stream()?);
        let version = position + 1;
        let key = format!(
            "authority/policy/{}/{version}",
            digest_hex(repository.as_str())
        );
        match self.commit(journal, &key, expected_at(position), event) {
            Err(AuthorityError::Journal(
                JournalError::KeyConflict { .. } | JournalError::VersionConflict { .. },
            )) => Err(AuthorityError::PolicyConflict {
                expected,
                actual: self.state.policy(repository).map_or(0, |p| p.version),
            }),
            other => other.map(|()| version),
        }
    }

    fn commit(
        &mut self,
        journal: &mut Journal,
        key: &str,
        expected: ExpectedVersion,
        event: Event,
    ) -> Result<(), AuthorityError> {
        let command = Command {
            key: CommandKey::new(key).map_err(|_| AuthorityError::Invalid("command key"))?,
            stream: event.stream()?,
            expected,
            events: vec![NewEvent {
                kind: EventKind::new(event.kind())
                    .map_err(|_| AuthorityError::Invalid("event kind"))?,
                schema: SCHEMA,
                artifacts: Vec::new(),
                payload: event.encode(),
            }],
        };
        let appended = journal.append(command);
        // Catch up even after a refused append: a conflict means someone else wrote.
        self.sync(journal)?;
        appended.map(|_| ()).map_err(AuthorityError::Journal)
    }

    /// Apply events after the cursor to a copy of the state, and keep the copy and
    /// the new cursor only if replay completes: a failure leaves both unchanged.
    fn sync(&mut self, journal: &Journal) -> Result<(), AuthorityError> {
        let mut next = self.state.clone();
        let cursor = replay(journal, self.cursor, |recorded, event| {
            next.apply(recorded, event);
        })?;
        self.state = next;
        self.cursor = cursor;
        Ok(())
    }
}

impl State {
    fn policy(&self, repository: &RepositoryId) -> Option<PolicyAt<'_>> {
        self.policies
            .get(repository)
            .map(|(version, policy)| PolicyAt {
                version: *version,
                policy,
            })
    }

    fn approval(&self, grant: &GrantId, approver: &Principal) -> Option<&EvidenceRef> {
        self.grants.get(grant)?.approvals.get(approver)
    }

    fn current(&self, repository: &RepositoryId) -> Result<PolicyAt<'_>, AuthorityError> {
        self.policy(repository)
            .ok_or(AuthorityError::Refused(Refusal::NoPolicy))
    }

    fn grant_state(&self, id: &GrantId) -> Result<&GrantState, AuthorityError> {
        self.grants
            .get(id)
            .ok_or(AuthorityError::Refused(Refusal::UnknownGrant))
    }

    /// The rules of the command that writes `event`, against this state. Commands
    /// check them before writing; replay checks them again before applying.
    ///
    /// A decision must be one this state would have produced at its own time, and
    /// not earlier than the repository's previous decision, so a written-in decision
    /// cannot claim an impossible verdict. Its time is not compared with the clock:
    /// a decision dated after the clock is kept, and blocks new decisions with
    /// `ClockRegressed` until the clock passes it (fail closed).
    fn check(&self, event: &Event) -> Result<(), AuthorityError> {
        let refuse = |r| Err(AuthorityError::Refused(r));
        match event {
            Event::Policy {
                repository,
                author,
                cosigner,
                policy,
            } => self.check_policy(repository, author.as_ref(), cosigner.as_ref(), policy),
            Event::Grant { issuer, grant } => {
                let current = self.current(&grant.target.repository)?;
                if !may_issue(current.policy, issuer) {
                    return refuse(Refusal::NotApprover);
                }
                if grant.policy_version != current.version {
                    return refuse(Refusal::StalePolicy);
                }
                if self.grants.contains_key(&codec::grant_id(grant)) {
                    return refuse(Refusal::AlreadyIssued);
                }
                Ok(())
            }
            Event::Approval {
                grant, approver, ..
            } => {
                let state = self.grant_state(grant)?;
                if state.revoked {
                    return refuse(Refusal::Revoked);
                }
                if &state.grant.actor == approver {
                    return refuse(Refusal::SelfApproval);
                }
                let current = self.current(&state.grant.target.repository)?;
                if !current.policy.approvers.contains(approver) {
                    return refuse(Refusal::NotApprover);
                }
                if state.approvals.contains_key(approver) {
                    return refuse(Refusal::AlreadyApproved);
                }
                Ok(())
            }
            Event::Revocation { grant, by } => {
                let state = self.grant_state(grant)?;
                let current = self.current(&state.grant.target.repository)?;
                if &state.grant.actor != by && !may_issue(current.policy, by) {
                    return refuse(Refusal::NotApprover);
                }
                if state.revoked {
                    return refuse(Refusal::Revoked);
                }
                Ok(())
            }
            Event::Decision(record) => self.check_decision(record),
        }
    }

    fn check_decision(&self, record: &DecisionRecord) -> Result<(), AuthorityError> {
        let repository = &record.target.repository;
        let not_earlier = self
            .last_at
            .get(repository)
            .is_none_or(|&last| record.at >= last);
        if !not_earlier {
            return Err(AuthorityError::Refused(Refusal::InvalidDecision));
        }
        // The actor's `Promote` grant is not in the record; the verdict says
        // whether it was held, and every other input is replayed state.
        let held = record.verdict != Verdict::Denied(Denial::MissingPromoteGrant);
        let grants = held.then(|| (Permission::Promote, repository.clone()));
        let auth = AuthContext::new(record.actor.clone(), grants);
        let request = Request {
            target: record.target.clone(),
            evidence: record.evidence.clone(),
            grant: record.grant,
        };
        let policy = self.policy(repository);
        let grant = record.grant.and_then(|id| self.grants.get(&id));
        let (verdict, approvals) = evaluate(&auth, policy, grant, &request, record.at);
        let same = verdict == record.verdict
            && approvals == record.approvals
            && policy.map(|p| p.version) == record.policy_version;
        if !same {
            return Err(AuthorityError::Refused(Refusal::InvalidDecision));
        }
        Ok(())
    }

    fn check_policy(
        &self,
        repository: &RepositoryId,
        author: Option<&Principal>,
        cosigner: Option<&Principal>,
        next: &Policy,
    ) -> Result<(), AuthorityError> {
        let refuse = |r| Err(AuthorityError::Refused(r));
        if next.level == Level::Integration {
            return refuse(Refusal::LevelThreeUnavailable);
        }
        if next.admins.is_empty() {
            return refuse(Refusal::NoAdmin);
        }
        let current = self.policies.get(repository).map(|(_, p)| p);
        let (Some(current), Some(author)) = (current, author) else {
            // Installation: only the initial policy, only where there is none.
            return match (current, author) {
                (Some(_), _) => refuse(Refusal::PolicyExists),
                (None, Some(_)) => refuse(Refusal::NoPolicy),
                (None, None) if *next != Policy::initial(next.admins.clone()) => {
                    refuse(Refusal::NotInitial)
                }
                (None, None) => Ok(()),
            };
        };
        if !current.admins.contains(author) {
            return refuse(Refusal::NotAdmin);
        }
        if let Some(cosigner) = cosigner
            && (cosigner == author || !current.admins.contains(cosigner))
        {
            return refuse(Refusal::NeedsCosigner);
        }
        if !current.broadened_by(next) {
            return Ok(());
        }
        if cosigner.is_none() && !self.solo.contains(repository) {
            return refuse(Refusal::NeedsCosigner);
        }
        let gains = |who: &Principal| {
            (next.approvers.contains(who) && !current.approvers.contains(who))
                || (next.admins.contains(who) && !current.admins.contains(who))
        };
        if gains(author) || cosigner.is_some_and(gains) {
            return refuse(Refusal::SelfElevation);
        }
        Ok(())
    }

    /// Apply one replayed event, or record it as rejected.
    fn apply(&mut self, recorded: &RecordedEvent, event: Result<Event, codec::Bad>) {
        let accepted = event.ok().filter(|e| {
            recorded.schema == SCHEMA && event_on_its_stream(recorded, e) && self.check(e).is_ok()
        });
        let Some(event) = accepted else {
            self.rejected.push(recorded.seq);
            return;
        };
        match event {
            Event::Policy {
                repository,
                author,
                policy,
                ..
            } => {
                let before = self.policies.get(&repository).map(|(_, p)| &p.admins);
                if author.is_none() && policy.admins.len() == 1 {
                    self.solo.insert(repository.clone());
                } else if before != Some(&policy.admins) {
                    self.solo.remove(&repository);
                }
                self.policies.insert(repository, (recorded.version, policy));
            }
            Event::Grant { grant, .. } => {
                let id = codec::grant_id(&grant);
                let state = GrantState {
                    grant,
                    approvals: BTreeMap::new(),
                    revoked: false,
                };
                self.grants.insert(id, state);
            }
            Event::Approval {
                grant,
                approver,
                evidence,
            } => {
                if let Some(state) = self.grants.get_mut(&grant) {
                    state.approvals.insert(approver, evidence);
                }
            }
            Event::Revocation { grant, .. } => {
                if let Some(state) = self.grants.get_mut(&grant) {
                    state.revoked = true;
                }
            }
            Event::Decision(record) => {
                self.last_at
                    .insert(record.target.repository.clone(), record.at);
                let id = codec::decision_id(&record);
                self.decisions.push(Decision { id, record });
            }
        }
    }
}

fn may_issue(policy: &Policy, who: &Principal) -> bool {
    policy.approvers.contains(who) || policy.admins.contains(who)
}

fn event_on_its_stream(recorded: &RecordedEvent, event: &Event) -> bool {
    event.stream().is_ok_and(|s| s == recorded.stream)
}

fn expected_at(position: u64) -> ExpectedVersion {
    match position {
        0 => ExpectedVersion::NoStream,
        n => ExpectedVersion::Exact(n),
    }
}

/// Replay the `authority.*` events after `after`, decoded, and return the cursor reached.
fn replay(
    journal: &Journal,
    after: Cursor,
    mut apply: impl FnMut(&RecordedEvent, Result<Event, codec::Bad>),
) -> Result<Cursor, AuthorityError> {
    let result = journal.replay(after, |recorded: &RecordedEvent| {
        if let Some(decoded) = Event::decode(recorded.kind.as_str(), &recorded.payload) {
            apply(recorded, decoded);
        }
        Ok::<(), std::convert::Infallible>(())
    });
    result.map_err(|e| match e {
        ReplayError::Journal(e) => AuthorityError::Journal(e),
        ReplayError::Apply(never) => match never {},
    })
}

impl Event {
    /// The stream the command that writes this event uses.
    fn stream(&self) -> Result<StreamId, AuthorityError> {
        let (prefix, id) = match self {
            Self::Policy { repository, .. } => {
                ("authority/policy/", digest_hex(repository.as_str()))
            }
            Self::Grant { grant, .. } => ("authority/grant/", hex(&codec::grant_id(grant).0)),
            Self::Approval { grant, .. } | Self::Revocation { grant, .. } => {
                ("authority/grant/", hex(&grant.0))
            }
            Self::Decision(record) => (
                "authority/decisions/",
                digest_hex(record.target.repository.as_str()),
            ),
        };
        StreamId::new(format!("{prefix}{id}")).map_err(|_| AuthorityError::Invalid("stream name"))
    }
}

fn digest_hex(text: &str) -> String {
    hex(&Sha256::digest(text.as_bytes()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl From<JournalError> for AuthorityError {
    fn from(e: JournalError) -> Self {
        Self::Journal(e)
    }
}
