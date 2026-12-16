//! The authorization decision as a pure function: no I/O, no clock.

use continuum_ports::{AuthContext, EvidenceRef, Permission, Principal};
use std::collections::BTreeMap;

use crate::model::{Denial, Grant, Level, Millis, Policy, Request, ScopeField, Target, Verdict};

/// A grant with the approvals and revocation recorded against it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantState {
    pub grant: Grant,
    pub approvals: BTreeMap<Principal, EvidenceRef>,
    pub revoked: bool,
}

/// A policy at the version it was committed as.
#[derive(Clone, Copy, Debug)]
pub struct PolicyAt<'a> {
    pub version: u64,
    pub policy: &'a Policy,
}

/// Decide whether `auth` may promote `request` at `now`.
///
/// `grant` is the state of `request.grant`, if it was issued. Readiness is not an
/// input: validation evidence is recorded but never authorizes. Returns the verdict
/// and the approvals that counted (empty when the decision stopped before them).
pub fn evaluate(
    auth: &AuthContext,
    policy: Option<PolicyAt<'_>>,
    grant: Option<&GrantState>,
    request: &Request,
    now: Millis,
) -> (Verdict, Vec<(Principal, EvidenceRef)>) {
    match check(auth, policy, grant, request, now) {
        Ok(approvals) => (Verdict::Allowed, approvals),
        Err((denial, approvals)) => (Verdict::Denied(denial), approvals),
    }
}

type Counted = Vec<(Principal, EvidenceRef)>;
type Denied = (Denial, Counted);

fn deny(denial: Denial) -> Denied {
    (denial, Vec::new())
}

fn check(
    auth: &AuthContext,
    policy: Option<PolicyAt<'_>>,
    grant: Option<&GrantState>,
    request: &Request,
    now: Millis,
) -> Result<Counted, Denied> {
    let target = &request.target;
    if !auth.allows(Permission::Promote, &target.repository) {
        return Err(deny(Denial::MissingPromoteGrant));
    }
    let Some(PolicyAt { version, policy }) = policy else {
        return Err(deny(Denial::NoPolicy));
    };
    if policy.level != Level::Preparation {
        return Err(deny(Denial::LevelForbids(policy.level)));
    }
    if request.grant.is_none() {
        return Err(deny(Denial::NoAuthorization));
    }
    let Some(state) = grant else {
        return Err(deny(Denial::UnknownAuthorization));
    };
    let g = &state.grant;
    if state.revoked {
        return Err(deny(Denial::Revoked));
    }
    if now < g.not_before {
        return Err(deny(Denial::NotYetValid));
    }
    if now >= g.expires {
        return Err(deny(Denial::Expired));
    }
    if g.policy_version != version {
        return Err(deny(Denial::StalePolicy {
            granted: g.policy_version,
            current: version,
        }));
    }
    if let Some(field) = scope_mismatch(target, &g.target) {
        return Err(deny(Denial::WrongScope(field)));
    }
    if !policy.branches.contains(&target.branch) {
        return Err(deny(Denial::WrongScope(ScopeField::Branch)));
    }
    if &g.actor != auth.principal() {
        return Err(deny(Denial::WrongScope(ScopeField::Actor)));
    }
    let counted: Counted = state
        .approvals
        .iter()
        .filter(|(who, _)| policy.approvers.contains(*who) && *who != &g.actor)
        .map(|(who, evidence)| (who.clone(), *evidence))
        .collect();
    let need = policy.min_approvals.get();
    if counted.len() < usize::from(need) {
        let have = counted.len();
        return Err((Denial::InsufficientApprovals { have, need }, counted));
    }
    Ok(counted)
}

fn scope_mismatch(asked: &Target, granted: &Target) -> Option<ScopeField> {
    if asked.repository != granted.repository {
        return Some(ScopeField::Repository);
    }
    if asked.branch != granted.branch {
        return Some(ScopeField::Branch);
    }
    if asked.expected_base != granted.expected_base {
        return Some(ScopeField::ExpectedBase);
    }
    if asked.candidate != granted.candidate {
        return Some(ScopeField::Candidate);
    }
    if asked.group != granted.group {
        return Some(ScopeField::Group);
    }
    None
}
