//! Journal-backed policy, grants and audited decisions.

use continuum_journal::{
    Command, CommandKey, Cursor, EventKind, ExpectedVersion, Journal, JournalError, NewEvent,
    RecordedEvent, ReplayError, StreamId,
};
use continuum_ports::{AuthContext, EvidenceRef, Principal, RepositoryId};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;

use crate::{
    AuthorityError, Refusal,
    codec::{self, Event},
    evaluate::{GrantState, PolicyAt, evaluate},
    model::{Decision, DecisionRecord, Grant, GrantId, Level, Millis, Policy, Request, Stage},
};

const SCHEMA: u16 = 1;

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

/// Promotion authority for every repository in one journal.
///
/// State is a projection of the journal's `authority.*` events: each call first
/// catches up from the last applied cursor, so other writers of the same journal
/// (through their own `Authority`) are seen. Events of other kinds are skipped.
#[derive(Debug)]
pub struct Authority {
    cursor: Cursor,
    policies: BTreeMap<RepositoryId, (u64, Policy)>,
    grants: BTreeMap<GrantId, GrantState>,
}

impl Authority {
    /// Rebuild state from the whole journal.
    pub fn load(journal: &Journal) -> Result<Self, AuthorityError> {
        let mut authority = Self {
            cursor: Cursor::START,
            policies: BTreeMap::new(),
            grants: BTreeMap::new(),
        };
        authority.sync(journal)?;
        Ok(authority)
    }

    /// The current policy of `repository` and its version.
    pub fn policy(&self, repository: &RepositoryId) -> Option<PolicyAt<'_>> {
        self.policies
            .get(repository)
            .map(|(version, policy)| PolicyAt {
                version: *version,
                policy,
            })
    }

    pub fn grant(&self, id: &GrantId) -> Option<&GrantState> {
        self.grants.get(id)
    }

    /// Install the first policy of `repository`: operator configuration, not a
    /// principal's action. Refused once a policy exists. Returns version 1.
    pub fn install(
        &mut self,
        journal: &mut Journal,
        repository: &RepositoryId,
        policy: Policy,
    ) -> Result<u64, AuthorityError> {
        self.sync(journal)?;
        if self.policies.contains_key(repository) {
            return Err(AuthorityError::Refused(Refusal::PolicyExists));
        }
        check_policy(&policy)?;
        let event = Event::Policy {
            repository: repository.clone(),
            author: None,
            policy,
        };
        let key = format!("authority/policy/{}/1", digest_hex(repository.as_str()));
        self.commit(
            journal,
            &key,
            &policy_stream(repository)?,
            ExpectedVersion::NoStream,
            event,
        )?;
        Ok(1)
    }

    /// Replace the policy of `repository` at version `expected` with `next`.
    ///
    /// Only a current admin may change it. Level 3 is refused. A change that gives
    /// anyone more authority may not add its own author to `approvers` or `admins`:
    /// no principal grants itself broader authority. Returns the new version.
    pub fn change_policy(
        &mut self,
        journal: &mut Journal,
        auth: &AuthContext,
        repository: &RepositoryId,
        expected: u64,
        next: Policy,
    ) -> Result<u64, AuthorityError> {
        self.sync(journal)?;
        let Some((actual, current)) = self.policies.get(repository) else {
            return Err(AuthorityError::Refused(Refusal::NoPolicy));
        };
        let author = auth.principal();
        if !current.admins.contains(author) {
            return Err(AuthorityError::Refused(Refusal::NotAdmin));
        }
        check_policy(&next)?;
        if *actual != expected {
            return Err(AuthorityError::PolicyConflict {
                expected,
                actual: *actual,
            });
        }
        let gains = |old: &std::collections::BTreeSet<Principal>,
                     new: &std::collections::BTreeSet<Principal>| {
            new.contains(author) && !old.contains(author)
        };
        let self_grant =
            gains(&current.approvers, &next.approvers) || gains(&current.admins, &next.admins);
        if current.broadened_by(&next) && self_grant {
            return Err(AuthorityError::Refused(Refusal::SelfElevation));
        }
        let version = expected + 1;
        let event = Event::Policy {
            repository: repository.clone(),
            author: Some(author.clone()),
            policy: next,
        };
        let key = format!(
            "authority/policy/{}/{version}",
            digest_hex(repository.as_str())
        );
        let stream = policy_stream(repository)?;
        self.commit(
            journal,
            &key,
            &stream,
            ExpectedVersion::Exact(expected),
            event,
        )?;
        Ok(version)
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
        let policy = self.current(&grant.target.repository)?;
        let issuer = auth.principal();
        if !policy.policy.approvers.contains(issuer) && !policy.policy.admins.contains(issuer) {
            return Err(AuthorityError::Refused(Refusal::NotApprover));
        }
        let id = codec::grant_id(&grant);
        if self.grants.contains_key(&id) {
            return Ok(id);
        }
        if grant.policy_version != policy.version {
            return Err(AuthorityError::Refused(Refusal::StalePolicy));
        }
        let event = Event::Grant {
            issuer: issuer.clone(),
            grant,
        };
        let key = format!("authority/grant/{}", hex(&id.0));
        self.commit(
            journal,
            &key,
            &grant_stream(&id)?,
            ExpectedVersion::NoStream,
            event,
        )?;
        Ok(id)
    }

    /// Record the caller's approval of `grant`, with its evidence. The caller must
    /// be a current approver and not the grant's actor.
    pub fn approve(
        &mut self,
        journal: &mut Journal,
        auth: &AuthContext,
        grant: &GrantId,
        evidence: EvidenceRef,
    ) -> Result<(), AuthorityError> {
        self.sync(journal)?;
        let state = self.live_grant(grant)?;
        let approver = auth.principal();
        if &state.grant.actor == approver {
            return Err(AuthorityError::Refused(Refusal::SelfApproval));
        }
        let repository = &state.grant.target.repository;
        if !self
            .current(repository)?
            .policy
            .approvers
            .contains(approver)
        {
            return Err(AuthorityError::Refused(Refusal::NotApprover));
        }
        if let Some(existing) = state.approvals.get(approver) {
            if *existing == evidence {
                return Ok(());
            }
            return Err(AuthorityError::Refused(Refusal::AlreadyApproved));
        }
        let mut hash = Sha256::new();
        hash.update(grant.0);
        hash.update(approver.as_str().as_bytes());
        let key = format!("authority/approval/{}", hex(&hash.finalize()));
        let event = Event::Approval {
            grant: *grant,
            approver: approver.clone(),
            evidence,
        };
        self.commit(
            journal,
            &key,
            &grant_stream(grant)?,
            ExpectedVersion::Any,
            event,
        )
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
        let Some(state) = self.grants.get(grant) else {
            return Err(AuthorityError::Refused(Refusal::UnknownGrant));
        };
        if state.revoked {
            return Ok(());
        }
        let by = auth.principal();
        let policy = self.current(&state.grant.target.repository)?.policy;
        let may =
            &state.grant.actor == by || policy.approvers.contains(by) || policy.admins.contains(by);
        if !may {
            return Err(AuthorityError::Refused(Refusal::NotApprover));
        }
        let key = format!("authority/revocation/{}", hex(&grant.0));
        let event = Event::Revocation {
            grant: *grant,
            by: by.clone(),
        };
        self.commit(
            journal,
            &key,
            &grant_stream(grant)?,
            ExpectedVersion::Any,
            event,
        )
    }

    /// Decide `request` when preparing a promotion, and record the decision,
    /// allowed or denied. An allowed decision comes with the [`Permit`] that the
    /// promotion boundary re-checks.
    pub fn authorize(
        &mut self,
        journal: &mut Journal,
        auth: &AuthContext,
        request: Request,
        now: Millis,
    ) -> Result<(Decision, Option<Permit>), AuthorityError> {
        let decision = self.decide(journal, auth, &request, Stage::Prepare, now)?;
        let permit = decision.allowed().then(|| Permit {
            prepared: decision.clone(),
            request,
        });
        Ok((decision, permit))
    }

    /// Decide the permitted request again at the promotion boundary, against the
    /// state now (revocations, expiry, policy changes since), and record it.
    /// Promote only if this decision is allowed.
    pub fn recheck(
        &mut self,
        journal: &mut Journal,
        auth: &AuthContext,
        permit: &Permit,
        now: Millis,
    ) -> Result<Decision, AuthorityError> {
        self.decide(journal, auth, &permit.request, Stage::Promote, now)
    }

    fn decide(
        &mut self,
        journal: &mut Journal,
        auth: &AuthContext,
        request: &Request,
        stage: Stage,
        now: Millis,
    ) -> Result<Decision, AuthorityError> {
        self.sync(journal)?;
        let policy = self.policy(&request.target.repository);
        let grant = request.grant.and_then(|id| self.grants.get(&id));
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
        let key = format!("authority/decision/{}", hex(&id.0));
        let repository = digest_hex(request.target.repository.as_str());
        let stream = stream("authority/decisions/", &repository)?;
        let event = Event::Decision(record.clone());
        self.commit(journal, &key, &stream, ExpectedVersion::Any, event)?;
        Ok(Decision { id, record })
    }

    /// The audited decisions, in journal order.
    pub fn decisions(journal: &Journal) -> Result<Vec<Decision>, AuthorityError> {
        let mut out = Vec::new();
        replay(journal, Cursor::START, |event| {
            if let Event::Decision(record) = event {
                let id = codec::decision_id(&record);
                out.push(Decision { id, record });
            }
        })?;
        Ok(out)
    }

    fn current(&self, repository: &RepositoryId) -> Result<PolicyAt<'_>, AuthorityError> {
        self.policy(repository)
            .ok_or(AuthorityError::Refused(Refusal::NoPolicy))
    }

    fn live_grant(&self, id: &GrantId) -> Result<&GrantState, AuthorityError> {
        let state = self
            .grants
            .get(id)
            .ok_or(AuthorityError::Refused(Refusal::UnknownGrant))?;
        if state.revoked {
            return Err(AuthorityError::Refused(Refusal::Revoked));
        }
        Ok(state)
    }

    fn commit(
        &mut self,
        journal: &mut Journal,
        key: &str,
        stream: &StreamId,
        expected: ExpectedVersion,
        event: Event,
    ) -> Result<(), AuthorityError> {
        let command = Command {
            key: CommandKey::new(key).map_err(|_| AuthorityError::Invalid("command key"))?,
            stream: stream.clone(),
            expected,
            events: vec![NewEvent {
                kind: EventKind::new(event.kind())
                    .map_err(|_| AuthorityError::Invalid("event kind"))?,
                schema: SCHEMA,
                artifacts: Vec::new(),
                payload: event.encode(),
            }],
        };
        journal.append(command).map_err(AuthorityError::Journal)?;
        self.sync(journal)
    }

    fn sync(&mut self, journal: &Journal) -> Result<(), AuthorityError> {
        let mut failure = None;
        let cursor = replay(journal, self.cursor, |event| {
            if failure.is_none() {
                failure = self.apply(event).err();
            }
        })?;
        if let Some(e) = failure {
            return Err(e);
        }
        self.cursor = cursor;
        Ok(())
    }

    fn apply(&mut self, event: Event) -> Result<(), AuthorityError> {
        match event {
            Event::Policy {
                repository, policy, ..
            } => {
                let version = self.policies.get(&repository).map_or(1, |(v, _)| v + 1);
                self.policies.insert(repository, (version, policy));
            }
            Event::Grant { grant, .. } => {
                let id = codec::grant_id(&grant);
                if self.grants.contains_key(&id) {
                    return Err(AuthorityError::Corrupt {
                        why: "grant issued twice",
                    });
                }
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
                let state = self.grants.get_mut(&grant).ok_or(AuthorityError::Corrupt {
                    why: "approval of an unknown grant",
                })?;
                state.approvals.insert(approver, evidence);
            }
            Event::Revocation { grant, .. } => {
                let state = self.grants.get_mut(&grant).ok_or(AuthorityError::Corrupt {
                    why: "revocation of an unknown grant",
                })?;
                state.revoked = true;
            }
            Event::Decision(_) => {}
        }
        Ok(())
    }
}

/// Replay the `authority.*` events after `after`, decoded, and return the cursor reached.
fn replay(
    journal: &Journal,
    after: Cursor,
    mut apply: impl FnMut(Event),
) -> Result<Cursor, AuthorityError> {
    let result = journal.replay(after, |recorded: &RecordedEvent| {
        let Some(decoded) = Event::decode(recorded.kind.as_str(), &recorded.payload) else {
            return Ok(());
        };
        if recorded.schema != SCHEMA {
            return Err("unknown schema");
        }
        decoded.map(&mut apply)
    });
    result.map_err(|e| match e {
        ReplayError::Journal(e) => AuthorityError::Journal(e),
        ReplayError::Apply(why) => AuthorityError::Corrupt { why },
    })
}

fn check_policy(policy: &Policy) -> Result<(), AuthorityError> {
    if policy.level == Level::Integration {
        return Err(AuthorityError::Refused(Refusal::LevelThreeUnavailable));
    }
    if policy.admins.is_empty() {
        return Err(AuthorityError::Invalid("Policy: needs at least one admin"));
    }
    Ok(())
}

fn policy_stream(repository: &RepositoryId) -> Result<StreamId, AuthorityError> {
    stream("authority/policy/", &digest_hex(repository.as_str()))
}

fn grant_stream(id: &GrantId) -> Result<StreamId, AuthorityError> {
    stream("authority/grant/", &hex(&id.0))
}

fn stream(prefix: &str, hex: &str) -> Result<StreamId, AuthorityError> {
    StreamId::new(format!("{prefix}{hex}")).map_err(|_| AuthorityError::Invalid("stream name"))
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
