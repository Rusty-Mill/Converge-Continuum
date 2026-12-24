//! Promotion authorization: policy, grants, audit and the promotion-boundary re-check.

use continuum_authority::{
    Authority, AuthorityError, Branch, Clock, Denial, Grant, GrantId, Level, Millis, Policy,
    Refusal, Request, ScopeField, Stage, Target, Verdict,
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
    sync::{
        Arc,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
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

/// A clock the test sets; the authority reads it, the actor never passes a time.
#[derive(Clone, Default)]
struct TestClock(Arc<AtomicU64>);

impl TestClock {
    fn set(&self, ms: u64) {
        self.0.store(ms, Ordering::SeqCst);
    }
}

impl Clock for TestClock {
    fn now(&self) -> Millis {
        Millis(self.0.load(Ordering::SeqCst))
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

fn admin() -> AuthContext {
    auth("admin", false)
}

fn admin2() -> AuthContext {
    auth("admin2", false)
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

const ADMINS: [&str; 3] = ["admin", "admin2", "admin3"];

fn policy() -> Policy {
    Policy {
        level: Level::Preparation,
        branches: [branch("main")].into(),
        approvers: set(&["alice", "bob"]),
        min_approvals: NonZeroU8::MIN,
        admins: set(&ADMINS),
    }
}

fn evidence(n: u8) -> EvidenceRef {
    EvidenceRef([n; 32])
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

fn refused<T: std::fmt::Debug>(r: Result<T, AuthorityError>, want: Refusal) {
    match r {
        Err(AuthorityError::Refused(got)) => assert_eq!(got, want),
        other => panic!("expected {want:?}, got {other:?}"),
    }
}

/// A journal with the demo policy (installed, then widened by two admins) and one
/// grant for `bot` approved by bob. The clock reads 1000.
struct Fixture {
    dir: Dir,
    journal: Journal,
    authority: Authority,
    clock: TestClock,
    grant: GrantId,
    version: u64,
}

impl Fixture {
    fn new() -> Self {
        Self::with(policy())
    }
    fn with(p: Policy) -> Self {
        let dir = Dir::new();
        let mut journal = dir.journal();
        let clock = TestClock::default();
        clock.set(1_000);
        let mut authority = Authority::load(&journal, Box::new(clock.clone())).expect("load");
        let demo = repo("demo");
        let v = authority
            .install(&mut journal, &demo, set(&ADMINS))
            .expect("install");
        let version = authority
            .change_policy(&mut journal, &admin(), Some(&admin2()), &demo, v, p)
            .expect("widen with two admins");
        let issuer = if authority
            .policy(&demo)
            .is_some_and(|p| p.policy.approvers.contains(&who("alice")))
        {
            auth("alice", false)
        } else {
            admin()
        };
        let grant = authority
            .issue(&mut journal, &issuer, grant(version))
            .expect("issue");
        let _ = authority.approve(&mut journal, &auth("bob", false), &grant, evidence(9));
        Self {
            dir,
            journal,
            authority,
            clock,
            grant,
            version,
        }
    }
    fn request(&self) -> Request {
        Request {
            target: target(),
            evidence: vec![evidence(7)],
            grant: Some(self.grant),
        }
    }
    fn decide(&mut self, caller: &AuthContext, request: Request) -> Verdict {
        let (decision, _) = self
            .authority
            .authorize(&mut self.journal, caller, request)
            .expect("authorize");
        decision.record.verdict
    }
    fn change(
        &mut self,
        by: &AuthContext,
        cosigner: Option<&AuthContext>,
        next: Policy,
    ) -> Result<u64, AuthorityError> {
        let demo = repo("demo");
        let v = self.authority.policy(&demo).map_or(0, |p| p.version);
        self.authority
            .change_policy(&mut self.journal, by, cosigner, &demo, v, next)
    }
}

#[test]
fn allowed_then_rechecked_at_the_promotion_boundary() {
    let mut f = Fixture::new();
    let bot = auth("bot", true);
    let request = f.request();
    let (prepared, permit) = f
        .authority
        .authorize(&mut f.journal, &bot, request)
        .expect("authorize");
    assert_eq!(prepared.record.verdict, Verdict::Allowed);
    assert_eq!(prepared.record.policy_version, Some(f.version));
    assert_eq!(prepared.record.approvals, vec![(who("bob"), evidence(9))]);
    assert_eq!(prepared.record.actor, who("bot"));
    assert_eq!(prepared.record.at, Millis(1_000));
    let permit = permit.expect("permit");
    f.clock.set(1_001);
    let promoted = f
        .authority
        .recheck(&mut f.journal, &bot, &permit)
        .expect("recheck");
    assert!(promoted.allowed());
    assert_eq!(promoted.record.stage, Stage::Promote);
}

#[test]
fn passing_validation_does_not_grant_permission() {
    let mut f = Fixture::new();
    let mut ready = f.request();
    ready.grant = None;
    let v = f.decide(&auth("bot", true), ready);
    assert_eq!(v, denied(Denial::NoAuthorization));
    let v = f.decide(&auth("bot", false), f.request());
    assert_eq!(v, denied(Denial::MissingPromoteGrant));
}

#[test]
fn absent_policy_and_unknown_grant_are_denied() {
    let mut f = Fixture::new();
    let mut unknown = f.request();
    unknown.grant = Some(GrantId([0; 32]));
    let v = f.decide(&auth("bot", true), unknown);
    assert_eq!(v, denied(Denial::UnknownAuthorization));

    let mut other = f.request();
    other.target.repository = repo("other");
    let caller = AuthContext::new(who("bot"), [(Permission::Promote, repo("other"))]);
    assert_eq!(f.decide(&caller, other), denied(Denial::NoPolicy));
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
        assert_eq!(f.decide(&bot, request), denied(Denial::WrongScope(field)));
    }
    let v = f.decide(&auth("eve", true), f.request());
    assert_eq!(v, denied(Denial::WrongScope(ScopeField::Actor)));
}

#[test]
fn branch_outside_the_policy_is_denied_even_when_granted() {
    let mut p = policy();
    p.branches = [branch("release")].into();
    let mut f = Fixture::with(p);
    let v = f.decide(&auth("bot", true), f.request());
    assert_eq!(v, denied(Denial::WrongScope(ScopeField::Branch)));
}

#[test]
fn revocation_after_prepare_is_caught_at_the_promotion_boundary() {
    let mut f = Fixture::new();
    let bot = auth("bot", true);
    let request = f.request();
    let (_, permit) = f
        .authority
        .authorize(&mut f.journal, &bot, request)
        .expect("authorize");
    let permit = permit.expect("permit");
    f.authority
        .revoke(&mut f.journal, &auth("alice", false), &f.grant)
        .expect("revoke");
    let promoted = f
        .authority
        .recheck(&mut f.journal, &bot, &permit)
        .expect("recheck");
    assert_eq!(promoted.record.verdict, denied(Denial::Revoked));
    assert_eq!(f.decide(&bot, f.request()), denied(Denial::Revoked));
}

#[test]
fn expiry_is_enforced_at_both_checks_by_the_authority_clock() {
    let mut f = Fixture::new();
    let bot = auth("bot", true);
    f.clock.set(1_999);
    let request = f.request();
    let (_, permit) = f
        .authority
        .authorize(&mut f.journal, &bot, request)
        .expect("authorize");
    let permit = permit.expect("permit");
    f.clock.set(2_000);
    let late = f
        .authority
        .recheck(&mut f.journal, &bot, &permit)
        .expect("recheck");
    assert_eq!(late.record.verdict, denied(Denial::Expired));
    refused(
        f.authority
            .approve(&mut f.journal, &auth("alice", false), &f.grant, evidence(3)),
        Refusal::Expired,
    );
}

#[test]
fn a_grant_is_not_valid_before_its_window() {
    let mut f = Fixture::new();
    // A grant whose window opens later than the clock.
    let mut later = grant(f.version);
    later.not_before = Millis(1_500);
    let id = f
        .authority
        .issue(&mut f.journal, &auth("alice", false), later.clone())
        .expect("issue");
    f.authority
        .approve(&mut f.journal, &auth("bob", false), &id, evidence(9))
        .expect("approve");
    let request = Request {
        target: target(),
        evidence: vec![],
        grant: Some(id),
    };
    assert_eq!(
        f.decide(&auth("bot", true), request),
        denied(Denial::NotYetValid)
    );
}

#[test]
fn the_clock_may_not_run_backwards() {
    let mut f = Fixture::new();
    let bot = auth("bot", true);
    let request = f.request();
    let (_, permit) = f
        .authority
        .authorize(&mut f.journal, &bot, request)
        .expect("authorize");
    let permit = permit.expect("permit");
    f.clock.set(999);
    let r = f.authority.recheck(&mut f.journal, &bot, &permit);
    assert!(matches!(
        r,
        Err(AuthorityError::ClockRegressed {
            last: Millis(1_000),
            now: Millis(999)
        })
    ));
}

#[test]
fn a_policy_change_makes_existing_grants_stale() {
    let mut f = Fixture::new();
    let mut narrower = policy();
    narrower.approvers = set(&["bob", "carol"]);
    let v = f
        .change(&admin(), Some(&admin2()), narrower)
        .expect("two admins may name carol");
    assert_eq!(v, f.version + 1);
    let verdict = f.decide(&auth("bot", true), f.request());
    assert_eq!(
        verdict,
        denied(Denial::StalePolicy {
            granted: f.version,
            current: v
        })
    );
    let mut fresh = grant(f.version);
    fresh.target.candidate = rev(5);
    refused(
        f.authority
            .issue(&mut f.journal, &auth("bob", false), fresh),
        Refusal::StalePolicy,
    );
    let r = f
        .authority
        .approve(&mut f.journal, &auth("carol", false), &f.grant, evidence(4));
    refused(r, Refusal::StalePolicy);
}

#[test]
fn approvals_must_be_enough_distinct_current_approvers() {
    let mut p = policy();
    p.min_approvals = NonZeroU8::new(2).expect("two");
    let mut f = Fixture::with(p);
    let bot = auth("bot", true);
    assert_eq!(
        f.decide(&bot, f.request()),
        denied(Denial::InsufficientApprovals { have: 1, need: 2 })
    );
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
    assert_eq!(f.decide(&bot, f.request()), Verdict::Allowed);
}

#[test]
fn level_one_forbids_promotion_and_level_three_cannot_be_enabled() {
    let mut p = policy();
    p.level = Level::Analysis;
    let mut f = Fixture::with(p);
    let v = f.decide(&auth("bot", true), f.request());
    assert_eq!(v, denied(Denial::LevelForbids(Level::Analysis)));

    let mut l3 = policy();
    l3.level = Level::Integration;
    let r = f.change(&admin(), Some(&admin2()), l3);
    refused(r, Refusal::LevelThreeUnavailable);
}

#[test]
fn broadening_needs_two_admins_who_gain_nothing() {
    let mut f = Fixture::new();
    let mut more = policy();
    more.min_approvals = NonZeroU8::MIN;
    more.branches.insert(branch("release"));
    refused(
        f.change(&auth("bot", true), Some(&admin2()), more.clone()),
        Refusal::NotAdmin,
    );
    refused(
        f.change(&admin(), None, more.clone()),
        Refusal::NeedsCosigner,
    );
    refused(
        f.change(&admin(), Some(&admin()), more.clone()),
        Refusal::NeedsCosigner,
    );
    refused(
        f.change(&admin(), Some(&auth("alice", false)), more.clone()),
        Refusal::NeedsCosigner,
    );

    let mut self_grant = policy();
    self_grant.approvers.insert(who("admin"));
    refused(
        f.change(&admin(), Some(&admin2()), self_grant),
        Refusal::SelfElevation,
    );
    // Mutual elevation: admin adds admin2 as approver, cosigned by admin2.
    let mut mutual = policy();
    mutual.approvers.insert(who("admin2"));
    refused(
        f.change(&admin(), Some(&admin2()), mutual.clone()),
        Refusal::SelfElevation,
    );
    // A third admin, who gains nothing, may cosign it.
    f.change(&admin(), Some(&auth("admin3", false)), mutual)
        .expect("two admins who gain nothing");

    let demo = repo("demo");
    let current = f.authority.policy(&demo).map_or(0, |p| p.version);
    let r = f.authority.change_policy(
        &mut f.journal,
        &admin(),
        Some(&admin2()),
        &demo,
        current + 5,
        policy(),
    );
    assert!(matches!(r, Err(AuthorityError::PolicyConflict { .. })));
}

#[test]
fn install_is_only_the_initial_policy_once() {
    let mut f = Fixture::new();
    refused(
        f.authority
            .install(&mut f.journal, &repo("demo"), set(&["x"])),
        Refusal::PolicyExists,
    );
    refused(
        f.authority
            .install(&mut f.journal, &repo("fresh"), BTreeSet::new()),
        Refusal::NoAdmin,
    );
    // The initial policy promotes nothing: no branches, no approvers.
    let fresh = repo("fresh");
    f.authority
        .install(&mut f.journal, &fresh, set(&["admin"]))
        .expect("install");
    let p = f.authority.policy(&fresh).expect("policy");
    assert_eq!(p.policy.level, Level::Preparation);
    assert!(p.policy.branches.is_empty() && p.policy.approvers.is_empty());
}

#[test]
fn a_repository_with_one_admin_from_the_start_needs_no_cosigner() {
    let mut f = Fixture::new();
    let solo = repo("solo");
    f.authority
        .install(&mut f.journal, &solo, set(&["admin"]))
        .expect("install");
    let mut change = |next: Policy| {
        let version = f.authority.policy(&solo).map_or(0, |p| p.version);
        let (a, j) = (&mut f.authority, &mut f.journal);
        a.change_policy(j, &admin(), None, &solo, version, next)
    };
    let named = |approvers: &[&str], admins: &[&str]| Policy {
        approvers: set(approvers),
        admins: set(admins),
        ..policy()
    };
    // Still not for themselves.
    refused(
        change(named(&["admin"], &["admin"])),
        Refusal::SelfElevation,
    );
    change(named(&["alice"], &["admin"])).expect("the only admin");
    // With a second admin the usual rule holds, also after that one is gone.
    change(named(&["alice"], &["admin", "admin2"])).expect("a second admin");
    let more = change(named(&["alice", "bob"], &["admin", "admin2"]));
    refused(more, Refusal::NeedsCosigner);
    change(named(&["alice"], &["admin"])).expect("narrower");
    let more = change(named(&["alice", "bob"], &["admin"]));
    refused(more, Refusal::NeedsCosigner);

    // A restart reads the same from the journal.
    let mut again =
        Authority::load(&f.journal, Box::new(continuum_authority::SystemClock)).expect("load");
    assert!(again.rejected().is_empty());
    let version = again.policy(&solo).map_or(0, |p| p.version);
    let more = named(&["alice", "bob"], &["admin"]);
    let r = again.change_policy(&mut f.journal, &admin(), None, &solo, version, more);
    refused(r, Refusal::NeedsCosigner);
}

#[test]
fn the_only_admin_cannot_hand_the_exception_to_another() {
    let mut f = Fixture::new();
    let solo = repo("solo");
    f.authority
        .install(&mut f.journal, &solo, set(&["admin"]))
        .expect("install");
    let named = |approvers: &[&str], admin: &str| Policy {
        approvers: set(approvers),
        admins: set(&[admin]),
        ..policy()
    };
    let change = |a: &mut Authority, j: &mut Journal, by: &AuthContext, next: Policy| {
        let version = a.policy(&solo).map_or(0, |p| p.version);
        a.change_policy(j, by, None, &solo, version, next)
    };
    let (a, j) = (&mut f.authority, &mut f.journal);
    change(a, j, &admin(), named(&["alice"], "admin2")).expect("replaced");
    let more = named(&["alice", "bob"], "admin2");
    let r = change(a, j, &admin2(), more.clone());
    refused(r, Refusal::NeedsCosigner);
    // Nor can it come back, because naming the first admin again broadens too.
    let r = change(a, j, &admin2(), named(&["alice"], "admin"));
    refused(r, Refusal::NeedsCosigner);

    let clock = Box::new(continuum_authority::SystemClock);
    let mut again = Authority::load(&f.journal, clock).expect("load");
    assert!(again.rejected().is_empty());
    let r = change(&mut again, &mut f.journal, &admin2(), more);
    refused(r, Refusal::NeedsCosigner);
}

#[test]
fn issuing_and_revoking_need_an_approver_or_admin() {
    let mut f = Fixture::new();
    let (a, j) = (&mut f.authority, &mut f.journal);
    let r = a.issue(j, &auth("alice", false), grant(f.version));
    assert!(
        matches!(r, Ok(id) if id == f.grant),
        "re-issue returns the id"
    );
    refused(
        a.issue(j, &auth("bot", true), grant(f.version)),
        Refusal::NotApprover,
    );
    refused(
        a.revoke(j, &auth("eve", false), &f.grant),
        Refusal::NotApprover,
    );
    a.revoke(j, &auth("bot", false), &f.grant)
        .expect("the actor may give it up");
    refused(
        a.revoke(j, &auth("eve", false), &f.grant),
        Refusal::NotApprover,
    );
    let mut backwards = grant(f.version);
    backwards.expires = backwards.not_before;
    let r = a.issue(j, &auth("alice", false), backwards);
    assert!(matches!(r, Err(AuthorityError::Invalid(_))));
}

#[test]
fn every_attempt_is_audited_even_identical_ones() {
    let mut f = Fixture::new();
    let bot = auth("bot", true);
    let eve = auth("eve", true);
    let mut made = Vec::new();
    for caller in [&eve, &eve, &bot, &bot] {
        let request = f.request();
        let (d, _) = f
            .authority
            .authorize(&mut f.journal, caller, request)
            .expect("attempt");
        made.push(d);
    }
    let audit = f
        .authority
        .decisions(&f.journal)
        .expect("decisions")
        .to_vec();
    assert_eq!(audit, made);
    assert_eq!(audit.len(), 4);
    assert_eq!(
        audit[0].record.verdict,
        denied(Denial::WrongScope(ScopeField::Actor))
    );
    assert_eq!(audit[0].record.grant, Some(f.grant));
    assert_eq!(audit[0].record.evidence, vec![evidence(7)]);
    assert!(audit[3].allowed());
}

fn raw(journal: &mut Journal, key: &str, stream: &str, kind: &str, payload: Vec<u8>) {
    journal
        .append(Command {
            key: CommandKey::new(key).expect("key"),
            stream: StreamId::new(stream).expect("stream"),
            expected: ExpectedVersion::Any,
            events: vec![NewEvent {
                kind: EventKind::new(kind).expect("kind"),
                schema: 1,
                artifacts: vec![],
                payload,
            }],
        })
        .expect("raw append");
}

#[test]
fn state_survives_restart_and_skips_or_rejects_foreign_writes() {
    let mut f = Fixture::new();
    let bot = auth("bot", true);
    let request = f.request();
    let (allowed, _) = f
        .authority
        .authorize(&mut f.journal, &bot, request)
        .expect("authorize");
    assert!(allowed.allowed());

    // Another component's kind: skipped. A malformed authority event and a
    // well-formed one on a stream its command never uses: rejected, harmless.
    raw(
        &mut f.journal,
        "other/1",
        "other",
        "other.event",
        vec![1, 2, 3],
    );
    raw(
        &mut f.journal,
        "bad/1",
        "elsewhere",
        "authority.policy",
        vec![0],
    );
    let revocation = {
        let mut f2 = Fixture::new();
        f2.authority
            .revoke(&mut f2.journal, &auth("alice", false), &f2.grant)
            .expect("revoke");
        // The same grant id exists in both fixtures: identical contents.
        let mut payload = Vec::new();
        let _ = f2.journal.replay(continuum_journal::Cursor::START, |e| {
            if e.kind.as_str() == "authority.revocation" {
                payload = e.payload.clone();
            }
            Ok::<(), ()>(())
        });
        payload
    };
    raw(
        &mut f.journal,
        "forged/1",
        "elsewhere",
        "authority.revocation",
        revocation,
    );
    let journal_dir = f.dir.0.clone();
    drop(f.authority);
    drop(f.journal);

    let journal = Journal::open(journal_dir.join("j")).expect("reopen").0;
    let clock = TestClock::default();
    clock.set(1_000);
    let mut reloaded = Authority::load(&journal, Box::new(clock)).expect("reload");
    let state = reloaded.grant(&f.grant).expect("grant survives");
    assert!(
        !state.revoked,
        "a revocation off its stream confers nothing"
    );
    assert_eq!(state.approvals.len(), 1);
    assert_eq!(
        reloaded.policy(&repo("demo")).map(|p| p.version),
        Some(f.version)
    );
    assert_eq!(reloaded.rejected().len(), 2);
    let audit = reloaded.decisions(&journal).expect("decisions").to_vec();
    assert_eq!(audit, vec![allowed]);
}

/// The last `kind` event of `journal`: its stream and payload.
fn last_event(journal: &Journal, kind: &str) -> (String, Vec<u8>) {
    let mut last = None;
    journal
        .replay(continuum_journal::Cursor::START, |e| {
            if e.kind.as_str() == kind {
                last = Some((e.stream.as_str().to_owned(), e.payload.clone()));
            }
            Ok::<(), ()>(())
        })
        .expect("replay");
    last.expect("event present")
}

#[test]
fn a_direct_policy_write_that_skips_the_rules_confers_nothing() {
    // In `g`, bot is an admin and narrows the policy legitimately. The same
    // event written straight into `f`'s journal, where bot is no admin, is refused
    // on replay: the projection applies the command's rules, not the writer's say-so.
    let mut g = Fixture::new();
    let mut with_bot = policy();
    with_bot.admins.insert(who("bot"));
    g.change(&admin(), Some(&admin2()), with_bot.clone())
        .expect("add bot");
    let mut narrower = with_bot;
    narrower.approvers = set(&["bob"]);
    g.change(&auth("bot", false), None, narrower)
        .expect("bot narrows in g");
    let (stream, payload) = last_event(&g.journal, "authority.policy");

    let mut f = Fixture::new();
    let before = f.authority.policy(&repo("demo")).map(|p| p.policy.clone());
    raw(
        &mut f.journal,
        "forged/policy",
        &stream,
        "authority.policy",
        payload,
    );
    let mut eve = f.request();
    eve.grant = None;
    let _ = f.decide(&auth("eve", true), eve);
    let after = f.authority.policy(&repo("demo")).map(|p| p.policy.clone());
    assert_eq!(before, after);
    assert_eq!(f.authority.rejected().len(), 1);
    // The forged event took a stream position; the next real change still works.
    let mut narrower = policy();
    narrower.approvers = set(&["bob"]);
    f.change(&admin(), None, narrower)
        .expect("real change after a forged one");
}

#[test]
fn branch_names_follow_git_rules() {
    for ok in ["main", "release/1.0", "feature/a-b_c", "v1.2"] {
        assert!(Branch::new(ok).is_ok(), "{ok}");
    }
    for bad in [
        "",
        "-x",
        "/a",
        "a/",
        "a//b",
        "a..b",
        "a.",
        ".a",
        "a/.b",
        "main.lock",
        "a/b.lock/c",
        "x~1",
        "a^",
        "a:b",
        "a?",
        "a*",
        "a[b",
        "a\\b",
        "a@{1}",
        "@",
        "refs/heads/main",
        "a b",
    ] {
        assert!(Branch::new(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn a_written_in_decision_is_rejected_unless_the_state_would_produce_it() {
    // `g` has an allowed decision at 1500 and an expired one at 9000, made the
    // legitimate way. Written into a journal with the same policy but no grant,
    // neither is one that state could have produced.
    let mut g = Fixture::new();
    g.clock.set(1_500);
    let bot = auth("bot", true);
    let request = g.request();
    g.authority
        .authorize(&mut g.journal, &bot, request)
        .expect("allowed in g");
    let (stream, allowed) = last_event(&g.journal, "authority.decision");
    g.clock.set(9_000);
    let request = g.request();
    g.authority
        .authorize(&mut g.journal, &bot, request)
        .expect("expired in g");
    let (_, future) = last_event(&g.journal, "authority.decision");

    let dir = Dir::new();
    let mut journal = dir.journal();
    let clock = TestClock::default();
    clock.set(1_000);
    let mut f = Authority::load(&journal, Box::new(clock.clone())).expect("load");
    let demo = repo("demo");
    let v = f
        .install(&mut journal, &demo, set(&ADMINS))
        .expect("install");
    f.change_policy(&mut journal, &admin(), Some(&admin2()), &demo, v, policy())
        .expect("widen");
    raw(
        &mut journal,
        "forged/allowed",
        &stream,
        "authority.decision",
        allowed,
    );
    raw(
        &mut journal,
        "forged/future",
        &stream,
        "authority.decision",
        future,
    );
    assert!(f.decisions(&journal).expect("decisions").is_empty());
    assert_eq!(f.rejected().len(), 2);
    // The rejected future-dated record did not move the clock high-water mark.
    let request = Request {
        target: target(),
        evidence: vec![],
        grant: None,
    };
    let (d, _) = f
        .authorize(&mut journal, &bot, request)
        .expect("not ClockRegressed");
    assert_eq!(d.record.verdict, denied(Denial::NoAuthorization));
}

#[test]
fn history_dated_after_the_clock_fails_closed_after_restart() {
    // An expired decision at 2000; after restart the clock reads 1000, inside the
    // grant's window. Replay keeps the history, so the grant stays unusable.
    let mut f = Fixture::new();
    let bot = auth("bot", true);
    f.clock.set(2_000);
    assert_eq!(f.decide(&bot, f.request()), denied(Denial::Expired));
    let request = f.request();
    let journal_dir = f.dir.0.clone();
    drop(f.authority);
    drop(f.journal);

    let mut journal = Journal::open(journal_dir.join("j")).expect("reopen").0;
    let clock = TestClock::default();
    clock.set(1_000);
    let mut reloaded = Authority::load(&journal, Box::new(clock.clone())).expect("reload");
    assert!(reloaded.rejected().is_empty());
    let r = reloaded.authorize(&mut journal, &bot, request.clone());
    assert!(matches!(
        r,
        Err(AuthorityError::ClockRegressed {
            last: Millis(2_000),
            now: Millis(1_000)
        })
    ));
    clock.set(2_000);
    let (d, _) = reloaded
        .authorize(&mut journal, &bot, request)
        .expect("clock caught up");
    assert_eq!(d.record.verdict, denied(Denial::Expired));
}
