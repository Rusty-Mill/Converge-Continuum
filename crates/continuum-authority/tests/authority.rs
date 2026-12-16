//! Promotion authorization: policy, grants, audit and the promotion-boundary re-check.

use continuum_authority::{
    Authority, AuthorityError, Branch, Denial, Grant, GrantId, Level, Millis, Policy, Refusal,
    Request, ScopeField, Stage, Target, Verdict,
};
use continuum_journal::{
    Command, CommandKey, EventKind, ExpectedVersion, Journal, NewEvent, StreamId,
};
use continuum_kernel::GitObjectId;
use continuum_ports::{
    AuthContext, EvidenceRef, GroupDefinition, Permission, Principal, RepositoryId, TransactionId,
    Version,
};
use std::{
    collections::BTreeSet,
    fs,
    num::NonZeroU8,
    path::PathBuf,
    sync::atomic::{AtomicU32, Ordering},
};

static NEXT: AtomicU32 = AtomicU32::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("continuum-authority-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
    fn journal(&self) -> Journal {
        Journal::open(self.0.join("j")).expect("open journal").0
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn who(name: &str) -> Principal {
    Principal::new(name).expect("principal")
}

fn repo(name: &str) -> RepositoryId {
    RepositoryId::new(name).expect("repository")
}

fn branch(name: &str) -> Branch {
    Branch::new(name).expect("branch")
}

fn rev(n: u8) -> GitObjectId {
    GitObjectId::Sha1([n; 20])
}

fn group(version: u64) -> GroupDefinition {
    let id = TransactionId::new("T-1").expect("transaction");
    let v = Version::new(version).expect("version");
    GroupDefinition::new(vec![(id, v)]).expect("group")
}

fn set(names: &[&str]) -> BTreeSet<Principal> {
    names.iter().map(|n| who(n)).collect()
}

/// The caller with `Promote` (or not) on `demo`.
fn auth(name: &str, promote: bool) -> AuthContext {
    let grants = promote.then(|| (Permission::Promote, repo("demo")));
    AuthContext::new(who(name), grants)
}

fn target() -> Target {
    Target {
        repository: repo("demo"),
        branch: branch("main"),
        expected_base: rev(1),
        candidate: rev(2),
        group: group(1),
    }
}

fn policy() -> Policy {
    Policy {
        level: Level::Preparation,
        branches: [branch("main")].into(),
        approvers: set(&["alice", "bob"]),
        min_approvals: NonZeroU8::MIN,
        admins: set(&["admin"]),
    }
}

fn evidence(n: u8) -> EvidenceRef {
    EvidenceRef([n; 32])
}

const NOW: Millis = Millis(1_000);

/// A journal with the demo policy installed and one approved grant for `bot`.
struct Fixture {
    _dir: Dir,
    journal: Journal,
    authority: Authority,
    grant: GrantId,
}

impl Fixture {
    fn new() -> Self {
        Self::with(policy())
    }
    fn with(policy: Policy) -> Self {
        let dir = Dir::new();
        let mut journal = dir.journal();
        let mut authority = Authority::load(&journal).expect("load");
        let v = authority
            .install(&mut journal, &repo("demo"), policy)
            .expect("install");
        let grant = authority
            .issue(&mut journal, &auth("alice", false), grant(v))
            .expect("issue");
        authority
            .approve(&mut journal, &auth("bob", false), &grant, evidence(9))
            .expect("approve");
        Self {
            _dir: dir,
            journal,
            authority,
            grant,
        }
    }
    fn request(&self) -> Request {
        Request {
            target: target(),
            evidence: vec![evidence(7)],
            grant: Some(self.grant),
        }
    }
    fn decide(&mut self, caller: &AuthContext, request: Request, now: Millis) -> Verdict {
        let (decision, _) = self
            .authority
            .authorize(&mut self.journal, caller, request, now)
            .expect("authorize");
        decision.record.verdict
    }
}

fn grant(policy_version: u64) -> Grant {
    Grant {
        target: target(),
        actor: who("bot"),
        policy_version,
        not_before: Millis(500),
        expires: Millis(2_000),
    }
}

fn denied(d: Denial) -> Verdict {
    Verdict::Denied(d)
}

#[test]
fn allowed_then_rechecked_at_the_promotion_boundary() {
    let mut f = Fixture::new();
    let bot = auth("bot", true);
    let request = f.request();
    let (prepared, permit) = f
        .authority
        .authorize(&mut f.journal, &bot, request, NOW)
        .expect("authorize");
    assert_eq!(prepared.record.verdict, Verdict::Allowed);
    assert_eq!(prepared.record.policy_version, Some(1));
    assert_eq!(prepared.record.approvals, vec![evidence(9)]);
    assert_eq!(prepared.record.actor, who("bot"));
    let permit = permit.expect("permit");
    let promoted = f
        .authority
        .recheck(&mut f.journal, &bot, &permit, Millis(1_001))
        .expect("recheck");
    assert!(promoted.allowed());
    assert_eq!(promoted.record.stage, Stage::Promote);
}

#[test]
fn passing_validation_does_not_grant_permission() {
    let mut f = Fixture::new();
    let mut ready = f.request();
    ready.grant = None;
    let v = f.decide(&auth("bot", true), ready, NOW);
    assert_eq!(v, denied(Denial::NoAuthorization));
    let v = f.decide(&auth("bot", false), f.request(), NOW);
    assert_eq!(v, denied(Denial::MissingPromoteGrant));
}

#[test]
fn absent_policy_and_unknown_grant_are_denied() {
    let mut f = Fixture::new();
    let mut unknown = f.request();
    unknown.grant = Some(GrantId([0; 32]));
    let v = f.decide(&auth("bot", true), unknown, NOW);
    assert_eq!(v, denied(Denial::UnknownAuthorization));

    let mut other = f.request();
    other.target.repository = repo("other");
    let caller = AuthContext::new(who("bot"), [(Permission::Promote, repo("other"))]);
    assert_eq!(f.decide(&caller, other, NOW), denied(Denial::NoPolicy));
}

type Edit = fn(&mut Target);

#[test]
fn wrong_scope_is_denied_field_by_field() {
    let mut f = Fixture::new();
    let bot = auth("bot", true);
    let cases: [(Edit, ScopeField); 4] = [
        (|t| t.branch = branch("dev"), ScopeField::Branch),
        (|t| t.expected_base = rev(3), ScopeField::ExpectedBase),
        (|t| t.candidate = rev(4), ScopeField::Candidate),
        (|t| t.group = group(2), ScopeField::Group),
    ];
    for (change, field) in cases {
        let mut request = f.request();
        change(&mut request.target);
        assert_eq!(
            f.decide(&bot, request, NOW),
            denied(Denial::WrongScope(field))
        );
    }
    let v = f.decide(&auth("eve", true), f.request(), NOW);
    assert_eq!(v, denied(Denial::WrongScope(ScopeField::Actor)));
}

#[test]
fn branch_outside_the_policy_is_denied_even_when_granted() {
    let mut p = policy();
    p.branches = [branch("release")].into();
    let mut f = Fixture::with(p);
    let v = f.decide(&auth("bot", true), f.request(), NOW);
    assert_eq!(v, denied(Denial::WrongScope(ScopeField::Branch)));
}

#[test]
fn revocation_after_prepare_is_caught_at_the_promotion_boundary() {
    let mut f = Fixture::new();
    let bot = auth("bot", true);
    let request = f.request();
    let (_, permit) = f
        .authority
        .authorize(&mut f.journal, &bot, request, NOW)
        .expect("authorize");
    let permit = permit.expect("permit");
    f.authority
        .revoke(&mut f.journal, &auth("alice", false), &f.grant)
        .expect("revoke");
    let promoted = f
        .authority
        .recheck(&mut f.journal, &bot, &permit, NOW)
        .expect("recheck");
    assert_eq!(promoted.record.verdict, denied(Denial::Revoked));
    assert_eq!(f.decide(&bot, f.request(), NOW), denied(Denial::Revoked));
}

#[test]
fn expiry_is_enforced_at_both_checks() {
    let mut f = Fixture::new();
    let bot = auth("bot", true);
    assert_eq!(
        f.decide(&bot, f.request(), Millis(499)),
        denied(Denial::NotYetValid)
    );
    assert_eq!(
        f.decide(&bot, f.request(), Millis(2_000)),
        denied(Denial::Expired)
    );
    let request = f.request();
    let (_, permit) = f
        .authority
        .authorize(&mut f.journal, &bot, request, Millis(1_999))
        .expect("authorize");
    let permit = permit.expect("permit");
    let late = f
        .authority
        .recheck(&mut f.journal, &bot, &permit, Millis(2_000))
        .expect("recheck");
    assert_eq!(late.record.verdict, denied(Denial::Expired));
}

#[test]
fn a_policy_change_makes_existing_grants_stale() {
    let mut f = Fixture::new();
    let mut narrower = policy();
    narrower.approvers = set(&["bob"]);
    let v = f
        .authority
        .change_policy(
            &mut f.journal,
            &auth("admin", false),
            &repo("demo"),
            1,
            narrower,
        )
        .expect("change");
    assert_eq!(v, 2);
    let verdict = f.decide(&auth("bot", true), f.request(), NOW);
    assert_eq!(
        verdict,
        denied(Denial::StalePolicy {
            granted: 1,
            current: 2
        })
    );
    let mut fresh = grant(1);
    fresh.target.candidate = rev(5);
    let issue = f
        .authority
        .issue(&mut f.journal, &auth("bob", false), fresh);
    assert!(matches!(
        issue,
        Err(AuthorityError::Refused(Refusal::StalePolicy))
    ));
}

#[test]
fn approvals_must_be_enough_distinct_current_approvers() {
    let mut p = policy();
    p.min_approvals = NonZeroU8::new(2).expect("two");
    let mut f = Fixture::with(p);
    let bot = auth("bot", true);
    assert_eq!(
        f.decide(&bot, f.request(), NOW),
        denied(Denial::InsufficientApprovals { have: 1, need: 2 })
    );
    let refused = |r: Result<(), AuthorityError>, want: Refusal| {
        assert!(matches!(r, Err(AuthorityError::Refused(got)) if got == want));
    };
    let grant = f.grant;
    let a = &mut f.authority;
    let j = &mut f.journal;
    refused(
        a.approve(j, &auth("bot", false), &grant, evidence(1)),
        Refusal::SelfApproval,
    );
    refused(
        a.approve(j, &auth("eve", false), &grant, evidence(1)),
        Refusal::NotApprover,
    );
    refused(
        a.approve(j, &auth("bob", false), &grant, evidence(1)),
        Refusal::AlreadyApproved,
    );
    a.approve(j, &auth("bob", false), &grant, evidence(9))
        .expect("repeat approval is idempotent");
    a.approve(j, &auth("alice", false), &grant, evidence(8))
        .expect("second approver");
    assert_eq!(f.decide(&bot, f.request(), NOW), Verdict::Allowed);
}

#[test]
fn level_one_forbids_promotion_and_level_three_cannot_be_enabled() {
    let mut p = policy();
    p.level = Level::Analysis;
    let mut f = Fixture::with(p);
    let v = f.decide(&auth("bot", true), f.request(), NOW);
    assert_eq!(v, denied(Denial::LevelForbids(Level::Analysis)));

    let mut l3 = policy();
    l3.level = Level::Integration;
    let r = f.authority.change_policy(
        &mut f.journal,
        &auth("admin", false),
        &repo("demo"),
        1,
        l3.clone(),
    );
    assert!(matches!(
        r,
        Err(AuthorityError::Refused(Refusal::LevelThreeUnavailable))
    ));
    let r = f.authority.install(&mut f.journal, &repo("fresh"), l3);
    assert!(matches!(
        r,
        Err(AuthorityError::Refused(Refusal::LevelThreeUnavailable))
    ));
}

#[test]
fn unauthorized_policy_elevation_is_refused() {
    let mut f = Fixture::new();
    let demo = repo("demo");
    let mut wider = policy();
    wider.approvers.insert(who("bot"));
    let r = f
        .authority
        .change_policy(&mut f.journal, &auth("bot", true), &demo, 1, wider);
    assert!(matches!(r, Err(AuthorityError::Refused(Refusal::NotAdmin))));

    let mut self_grant = policy();
    self_grant.approvers.insert(who("admin"));
    let r = f
        .authority
        .change_policy(&mut f.journal, &auth("admin", false), &demo, 1, self_grant);
    assert!(matches!(
        r,
        Err(AuthorityError::Refused(Refusal::SelfElevation))
    ));

    let r = f
        .authority
        .change_policy(&mut f.journal, &auth("admin", false), &demo, 7, policy());
    assert!(matches!(
        r,
        Err(AuthorityError::PolicyConflict {
            expected: 7,
            actual: 1
        })
    ));
    let r = f.authority.install(&mut f.journal, &demo, policy());
    assert!(matches!(
        r,
        Err(AuthorityError::Refused(Refusal::PolicyExists))
    ));
    assert_eq!(f.authority.policy(&demo).map(|p| p.version), Some(1));

    let mut other = policy();
    other.approvers.insert(who("carol"));
    let v = f
        .authority
        .change_policy(&mut f.journal, &auth("admin", false), &demo, 1, other)
        .expect("an admin may name another approver");
    assert_eq!(v, 2);
}

#[test]
fn issuing_and_revoking_need_an_approver_or_admin() {
    let mut f = Fixture::new();
    let (a, j) = (&mut f.authority, &mut f.journal);
    let r = a.issue(j, &auth("alice", false), grant(1));
    assert!(
        matches!(r, Ok(id) if id == f.grant),
        "re-issue returns the id"
    );
    let r = a.issue(j, &auth("bot", true), grant(1));
    assert!(matches!(
        r,
        Err(AuthorityError::Refused(Refusal::NotApprover))
    ));
    let r = a.revoke(j, &auth("eve", false), &f.grant);
    assert!(matches!(
        r,
        Err(AuthorityError::Refused(Refusal::NotApprover))
    ));
    let mut backwards = grant(1);
    backwards.expires = backwards.not_before;
    let r = a.issue(j, &auth("alice", false), backwards);
    assert!(matches!(r, Err(AuthorityError::Invalid(_))));
}

#[test]
fn the_initial_policy_promotes_nothing() {
    let dir = Dir::new();
    let mut journal = dir.journal();
    let mut authority = Authority::load(&journal).expect("load");
    let demo = repo("demo");
    let v = authority
        .install(&mut journal, &demo, Policy::initial(set(&["admin"])))
        .expect("install");
    let at = authority.policy(&demo).map(|p| p.policy.level);
    assert_eq!(at, Some(Level::Preparation));
    let id = authority
        .issue(&mut journal, &auth("admin", false), grant(v))
        .expect("an admin may issue");
    let r = authority.approve(&mut journal, &auth("bob", false), &id, evidence(9));
    assert!(matches!(
        r,
        Err(AuthorityError::Refused(Refusal::NotApprover))
    ));
    let request = Request {
        target: target(),
        evidence: vec![],
        grant: Some(id),
    };
    let (decision, permit) = authority
        .authorize(&mut journal, &auth("bot", true), request, NOW)
        .expect("authorize");
    let want = denied(Denial::WrongScope(ScopeField::Branch));
    assert_eq!(decision.record.verdict, want);
    assert!(permit.is_none());
}

#[test]
fn every_attempt_is_audited_and_survives_restart() {
    let dir = Dir::new();
    let mut journal = dir.journal();
    let mut authority = Authority::load(&journal).expect("load");
    authority
        .install(&mut journal, &repo("demo"), policy())
        .expect("install");
    let id = authority
        .issue(&mut journal, &auth("alice", false), grant(1))
        .expect("issue");
    authority
        .approve(&mut journal, &auth("bob", false), &id, evidence(9))
        .expect("approve");
    let request = Request {
        target: target(),
        evidence: vec![evidence(7)],
        grant: Some(id),
    };
    let (denied_one, _) = authority
        .authorize(&mut journal, &auth("eve", true), request.clone(), NOW)
        .expect("denied attempt");
    let (allowed_one, _) = authority
        .authorize(&mut journal, &auth("bot", true), request, NOW)
        .expect("allowed attempt");

    // Another component's events in the same journal are skipped.
    journal
        .append(Command {
            key: CommandKey::new("other/1").expect("key"),
            stream: StreamId::new("other").expect("stream"),
            expected: ExpectedVersion::Any,
            events: vec![NewEvent {
                kind: EventKind::new("other.event").expect("kind"),
                schema: 9,
                artifacts: vec![],
                payload: vec![1, 2, 3],
            }],
        })
        .expect("foreign event");
    drop(authority);
    drop(journal);

    let journal = dir.journal();
    let reloaded = Authority::load(&journal).expect("reload");
    let state = reloaded.grant(&id).expect("grant survives");
    assert_eq!(state.approvals.len(), 1);
    assert_eq!(reloaded.policy(&repo("demo")).map(|p| p.version), Some(1));
    let audit = Authority::decisions(&journal).expect("decisions");
    assert_eq!(audit, vec![denied_one.clone(), allowed_one]);
    assert_eq!(
        denied_one.record.verdict,
        denied(Denial::WrongScope(ScopeField::Actor))
    );
    assert_eq!(denied_one.record.grant, Some(id));
    assert_eq!(denied_one.record.evidence, vec![evidence(7)]);
}
