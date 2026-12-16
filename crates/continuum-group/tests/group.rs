//! Integration groups over real transactions, a real change store and real Git.

#[path = "../../continuum-worktree/tests/support/mod.rs"]
mod support;

use continuum_api::{ChangeApi, LocalCommandLog};
use continuum_group::{Combination, Error, Group, GroupError, materialize, resolve};
use continuum_kernel::{ChangeId, PublishedChange};
use continuum_ports::{
    AuthContext, ExpectedVersion, IdempotencyKey, Permission, PortError, Principal, RepositoryId,
    TransactionId, Version,
};
use continuum_store::{ChangeStore, LocalChangeStore};
use continuum_transaction::{
    Branch, CheckName, Manifest, Membership, PolicyRef, Target, TransactionVersion, Transactions,
};
use std::path::Path;
use support::{KEY, Repo, put};

type Api = ChangeApi<LocalChangeStore, LocalCommandLog>;

/// A Git repository, its published changes and the transaction store.
struct Fixture {
    repo: Repo,
    store: LocalChangeStore,
    txs: Transactions<Api>,
    base: String,
    /// lib.txt: "old" -> "new".
    rename: PublishedChange,
    /// Adds caller.txt calling "old".
    caller: PublishedChange,
    /// lib.txt: "new" -> "newer", requiring `rename`.
    follow: PublishedChange,
    /// Adds other.txt, path-disjoint from everything else.
    other: PublishedChange,
}

fn repository() -> RepositoryId {
    RepositoryId::new(KEY).expect("repository")
}

fn auth() -> AuthContext {
    AuthContext::new(
        Principal::new("agent:group").expect("principal"),
        [
            (Permission::ReadChanges, repository()),
            (Permission::DefineTransactions, repository()),
            (Permission::AssessIntegration, repository()),
        ],
    )
}

fn tx(name: &str) -> TransactionId {
    TransactionId::new(name).expect("transaction")
}

impl Fixture {
    fn new() -> Self {
        let repo = Repo::new();
        let base = repo.commit(None, &[put("100644", "lib.txt", b"fn old\n")]);
        repo.set_main(&base);
        let renamed = repo.commit(Some(&base), &[put("100644", "lib.txt", b"fn new\n")]);
        let calling = repo.commit(Some(&base), &[put("100644", "caller.txt", b"old\n")]);
        let followed = repo.commit(Some(&renamed), &[put("100644", "lib.txt", b"fn newer\n")]);
        let othered = repo.commit(Some(&base), &[put("100644", "other.txt", b"x\n")]);
        let rename = repo.change(&renamed, &[]);
        let caller = repo.change(&calling, &[]);
        let follow = repo.change(&followed, &[&rename]);
        let other = repo.change(&othered, &[]);

        let store = LocalChangeStore::open(repo.root.join("store")).expect("store");
        for change in [&rename, &caller, &follow, &other] {
            store.publish(change).expect("publish");
        }
        let api = ChangeApi::new(
            LocalChangeStore::open(repo.root.join("store")).expect("store"),
            LocalCommandLog::open(repo.root.join("log")).expect("log"),
        );
        let txs = Transactions::open(repo.root.join("journal"), api)
            .expect("transactions")
            .0;
        Self {
            repo,
            store,
            txs,
            base,
            rename,
            caller,
            follow,
            other,
        }
    }

    fn manifest(&self, changes: &[&PublishedChange], requires: &[&PublishedChange]) -> Manifest {
        let target = Target {
            repository: repository(),
            branch: Branch::new("refs/heads/main").expect("branch"),
            base: self.repo.oid(&self.base),
        };
        let ids = |c: &[&PublishedChange]| c.iter().map(|c| c.id().clone()).collect::<Vec<_>>();
        Manifest::new(
            Membership::new(target, ids(changes), ids(requires)).expect("membership"),
            [CheckName::new("names-resolve").expect("check")],
            [PolicyRef::new("policy:default@1").expect("policy")],
        )
        .expect("manifest")
    }

    /// Define the next version of `name` and return its record.
    fn define(&self, name: &str, manifest: &Manifest) -> TransactionVersion {
        let id = tx(name);
        let expected = match self.txs.latest(&auth(), &repository(), &id) {
            Ok(v) => ExpectedVersion::Exactly(v.version),
            Err(_) => ExpectedVersion::Absent,
        };
        let key = IdempotencyKey::new(format!("{name}-{}", manifest.digest())).expect("key");
        let defined = self
            .txs
            .define(&auth(), &key, &id, manifest, expected)
            .expect("define");
        self.txs
            .version(&auth(), &repository(), &id, defined.version)
            .expect("read back")
    }

    fn materialize(&self, group: &Group) -> Result<continuum_group::GroupCandidate, Error> {
        materialize(
            &auth(),
            &self.txs,
            &self.store,
            &self.repo.dir(),
            &self.repo.scratch(),
            group,
        )
    }
}

/// The combined check: every name `caller.txt` calls is defined in `lib.txt`.
fn names_resolve(dir: &Path) -> bool {
    let Ok(caller) = std::fs::read_to_string(dir.join("caller.txt")) else {
        return true;
    };
    let lib = std::fs::read_to_string(dir.join("lib.txt")).unwrap_or_default();
    caller
        .lines()
        .all(|name| lib.split_whitespace().any(|w| w == name))
}

fn group(combination: Combination, members: &[&TransactionVersion]) -> Group {
    let members: Vec<_> = members.iter().map(|m| (*m).clone()).collect();
    Group::assemble(combination, &members).expect("group")
}

fn validate(fixture: &Fixture, group: &Group) -> bool {
    let candidate = fixture.materialize(group).expect("materialize");
    let ok = names_resolve(candidate.path());
    candidate.remove().expect("remove");
    ok
}

#[test]
fn members_that_pass_alone_can_fail_combined() {
    let f = Fixture::new();
    let t1 = f.define("T-rename", &f.manifest(&[&f.rename], &[]));
    let t2 = f.define("T-caller", &f.manifest(&[&f.caller], &[]));

    assert!(validate(&f, &group(Combination::Ordered, &[&t1])));
    assert!(validate(&f, &group(Combination::Ordered, &[&t2])));
    let both = group(Combination::Compatible, &[&t1, &t2]);
    assert!(!validate(&f, &both), "only the combined candidate breaks");
    assert_eq!(
        both.checks().iter().map(|c| c.as_str()).collect::<Vec<_>>(),
        ["names-resolve"],
        "combined checks are the members' union"
    );
}

#[test]
fn candidates_are_deterministic() {
    let f = Fixture::new();
    let t1 = f.define("T-rename", &f.manifest(&[&f.rename], &[]));
    let t2 = f.define("T-other", &f.manifest(&[&f.other], &[]));
    let ab = group(Combination::Compatible, &[&t1, &t2]);
    let ba = group(Combination::Compatible, &[&t2, &t1]);
    assert_eq!(ab, ba, "compatible groups ignore input order");

    let first = f.materialize(&ab).expect("first");
    let second = f.materialize(&ba).expect("second");
    assert_eq!(first.candidate(), second.candidate());
    assert_eq!(first.provenance(), second.provenance());
    assert_ne!(
        first.path(),
        second.path(),
        "each candidate gets its own worktree"
    );
    first.remove().expect("remove");
    second.remove().expect("remove");
    assert_eq!(f.repo.worktrees(), 1);
}

#[test]
fn membership_version_and_order_change_the_identity() {
    let f = Fixture::new();
    let t1 = f.define("T-rename", &f.manifest(&[&f.rename], &[]));
    let t2 = f.define("T-other", &f.manifest(&[&f.other], &[]));
    let ordered = group(Combination::Ordered, &[&t1, &t2]);
    let reversed = group(Combination::Ordered, &[&t2, &t1]);
    let compatible = group(Combination::Compatible, &[&t1, &t2]);
    let smaller = group(Combination::Ordered, &[&t1]);
    assert_ne!(ordered.id(), reversed.id(), "order is identity for Ordered");
    assert_ne!(ordered.id(), compatible.id(), "combination is identity");
    assert_ne!(ordered.id(), smaller.id(), "membership is identity");

    let t1v2 = f.define("T-rename", &f.manifest(&[&f.rename, &f.follow], &[]));
    let newer = group(Combination::Ordered, &[&t1v2, &t2]);
    assert_ne!(ordered.id(), newer.id(), "a new version is a new group");
    assert_eq!(newer.pins()[0].version, Version::new(2).expect("v2"));
}

#[test]
fn a_superseded_transaction_version_is_refused() {
    let f = Fixture::new();
    let t1 = f.define("T-rename", &f.manifest(&[&f.rename], &[]));
    let old = group(Combination::Ordered, &[&t1]);
    f.define("T-rename", &f.manifest(&[&f.rename, &f.follow], &[]));
    match f.materialize(&old) {
        Err(Error::StaleTransaction { pinned, latest, .. }) => {
            assert_eq!((pinned.get(), latest.get()), (1, 2));
        }
        other => panic!("expected StaleTransaction, got {other:?}"),
    }
    assert_eq!(f.repo.worktrees(), 1, "nothing was materialized");
}

#[test]
fn a_moved_base_is_refused() {
    let f = Fixture::new();
    let t1 = f.define("T-rename", &f.manifest(&[&f.rename], &[]));
    let g = group(Combination::Ordered, &[&t1]);
    let moved = f
        .repo
        .commit(Some(&f.base), &[put("100644", "late.txt", b"late\n")]);
    f.repo.set_main(&moved);
    match f.materialize(&g) {
        Err(Error::StaleBase { actual }) => assert_eq!(actual, f.repo.oid(&moved)),
        other => panic!("expected StaleBase, got {other:?}"),
    }
    assert_eq!(f.repo.worktrees(), 1);
}

#[test]
fn provenance_names_each_change_and_its_exact_pin() {
    let f = Fixture::new();
    let t1 = f.define("T-rename", &f.manifest(&[&f.rename], &[]));
    let t2 = f.define("T-follow", &f.manifest(&[&f.follow], &[&f.rename]));
    let g = group(Combination::Ordered, &[&t1, &t2]);
    let candidate = f.materialize(&g).expect("materialize");
    let provenance = candidate.provenance();
    assert_eq!(provenance.group, g.id());
    assert_eq!(&provenance.closure, &candidate.candidate().closure);
    let applied: Vec<_> = provenance
        .applied
        .iter()
        .map(|(c, pin)| (c.clone(), pin.transaction.clone(), pin.manifest))
        .collect();
    assert_eq!(
        applied,
        [
            (f.rename.id().clone(), tx("T-rename"), t1.digest),
            (f.follow.id().clone(), tx("T-follow"), t2.digest),
        ]
    );
    assert_eq!(
        candidate.candidate().applied,
        [f.rename.id().clone(), f.follow.id().clone()]
    );
    assert_eq!(candidate.candidate().base_revision, f.repo.oid(&f.base));
    let lib = std::fs::read(candidate.path().join("lib.txt")).expect("lib");
    assert_eq!(lib, b"fn newer\n");
    candidate.remove().expect("remove");
}

#[test]
fn a_group_never_rewrites_sources() {
    let f = Fixture::new();
    let t1 = f.define("T-rename", &f.manifest(&[&f.rename], &[]));
    let t2 = f.define("T-caller", &f.manifest(&[&f.caller], &[]));
    let bytes = |c: &PublishedChange| {
        f.store
            .get(c.id())
            .expect("get")
            .expect("stored")
            .canonical_bytes()
            .to_vec()
    };
    let before = (bytes(&f.rename), bytes(&f.caller), f.repo.authority());
    let histories = |name| {
        f.txs
            .history(&auth(), &repository(), &tx(name))
            .expect("history")
    };
    let tx_before = (histories("T-rename"), histories("T-caller"));

    let candidate = f
        .materialize(&group(Combination::Compatible, &[&t1, &t2]))
        .expect("materialize");
    candidate.remove().expect("remove");

    assert_eq!(
        before,
        (bytes(&f.rename), bytes(&f.caller), f.repo.authority())
    );
    assert_eq!(tx_before, (histories("T-rename"), histories("T-caller")));
}

#[test]
fn needed_changes_must_be_carried() {
    let f = Fixture::new();
    let declared = f.define("T-follow", &f.manifest(&[&f.follow], &[&f.rename]));
    assert_eq!(
        Group::assemble(Combination::Ordered, &[declared]),
        Err(GroupError::Uncarried(f.rename.id().clone())),
        "a declared requirement must be carried"
    );

    let undeclared = f.define("T-bare", &f.manifest(&[&f.follow], &[]));
    let g = group(Combination::Ordered, &[&undeclared]);
    match f.materialize(&g) {
        Err(Error::Group(GroupError::Uncarried(c))) => assert_eq!(&c, f.rename.id()),
        other => panic!("expected Uncarried, got {other:?}"),
    }
    assert_eq!(f.repo.worktrees(), 1);
}

#[test]
fn declared_order_must_agree_with_dependencies_and_paths() {
    let f = Fixture::new();
    let t1 = f.define("T-rename", &f.manifest(&[&f.rename], &[]));
    let t2 = f.define("T-follow", &f.manifest(&[&f.follow], &[&f.rename]));

    let backwards = group(Combination::Ordered, &[&t2, &t1]);
    let expected = GroupError::OrderViolation {
        earlier: f.rename.id().clone(),
        later: f.follow.id().clone(),
    };
    match f.materialize(&backwards) {
        Err(Error::Group(e)) => assert_eq!(e, expected),
        other => panic!("expected OrderViolation, got {other:?}"),
    }

    let overlapping = group(Combination::Compatible, &[&t1, &t2]);
    match f.materialize(&overlapping) {
        Err(Error::Group(GroupError::NotCompatible { path, .. })) => {
            assert_eq!(path.as_bytes(), b"lib.txt")
        }
        other => panic!("expected NotCompatible, got {other:?}"),
    }
    assert_eq!(f.repo.worktrees(), 1);
}

#[test]
fn members_must_share_one_target_and_carry_disjoint_changes() {
    let f = Fixture::new();
    let t1 = f.define("T-rename", &f.manifest(&[&f.rename], &[]));
    let twice = f.define("T-again", &f.manifest(&[&f.rename], &[]));
    assert_eq!(
        Group::assemble(Combination::Ordered, &[t1.clone(), twice]),
        Err(GroupError::DuplicateChange(f.rename.id().clone()))
    );
    assert_eq!(
        Group::assemble(Combination::Ordered, &[t1.clone(), t1.clone()]),
        Err(GroupError::DuplicateTransaction(tx("T-rename")))
    );
    assert_eq!(
        Group::assemble(Combination::Ordered, &[]),
        Err(GroupError::MemberCount(0))
    );

    let mut elsewhere = f.define("T-other", &f.manifest(&[&f.other], &[]));
    let membership = elsewhere.manifest.membership().clone();
    let mut target = membership.target().clone();
    target.branch = Branch::new("refs/heads/release").expect("branch");
    elsewhere.manifest = elsewhere.manifest.clone().with_membership(
        Membership::new(target, membership.changes().to_vec(), []).expect("membership"),
    );
    elsewhere.digest = elsewhere.manifest.digest();
    assert_eq!(
        Group::assemble(Combination::Ordered, &[t1, elsewhere]),
        Err(GroupError::MixedTarget(tx("T-other")))
    );
}

#[test]
fn hand_built_records_do_not_pass_as_recorded_versions() {
    let f = Fixture::new();
    let mut forged = f.define("T-rename", &f.manifest(&[&f.rename], &[]));
    forged.manifest = f.manifest(&[&f.rename, &f.follow], &[]);
    forged.digest = forged.manifest.digest();
    let g = group(Combination::Ordered, &[&forged]);
    assert!(matches!(f.materialize(&g), Err(Error::PinMismatch)));
}

#[test]
fn a_manifest_that_does_not_match_its_digest_is_refused() {
    let f = Fixture::new();
    let recorded = f.define("T-rename", &f.manifest(&[&f.rename], &[]));
    let mut altered = recorded.clone();
    altered.manifest = f.manifest(&[&f.other], &[]);
    assert_eq!(
        Group::assemble(Combination::Ordered, &[altered]),
        Err(GroupError::DigestMismatch(tx("T-rename")))
    );
    let mut unchecked = recorded;
    unchecked.manifest = unchecked
        .manifest
        .clone()
        .with_checks([])
        .expect("no checks");
    assert_eq!(
        Group::assemble(Combination::Ordered, &[unchecked]),
        Err(GroupError::DigestMismatch(tx("T-rename"))),
        "dropping checks changes the manifest too"
    );
}

#[test]
fn resolving_needs_assess_integration() {
    let f = Fixture::new();
    let t1 = f.define("T-rename", &f.manifest(&[&f.rename], &[]));
    let g = group(Combination::Ordered, &[&t1]);
    let reader = AuthContext::new(
        Principal::new("agent:reader").expect("principal"),
        [(Permission::ReadChanges, repository())],
    );
    let refused = resolve(&reader, &f.txs, &f.store, &f.repo.dir(), &g);
    assert!(matches!(
        refused,
        Err(Error::Port(PortError::Forbidden {
            permission: Permission::AssessIntegration,
            ..
        }))
    ));
    let closure = resolve(&auth(), &f.txs, &f.store, &f.repo.dir(), &g).expect("resolve");
    let members: Vec<&ChangeId> = closure.members().iter().map(|m| m.id()).collect();
    assert_eq!(members, [f.rename.id()]);
}

#[test]
fn the_port_view_keeps_exact_versions_in_order() {
    let f = Fixture::new();
    let t1 = f.define("T-rename", &f.manifest(&[&f.rename], &[]));
    let t2 = f.define("T-other", &f.manifest(&[&f.other], &[]));
    let g = group(Combination::Ordered, &[&t2, &t1]);
    let expected = continuum_ports::GroupDefinition::new(vec![
        (tx("T-other"), t2.version),
        (tx("T-rename"), t1.version),
    ])
    .expect("definition");
    assert_eq!(g.definition().expect("definition"), expected);
    assert!(g.id().to_string().starts_with("cc-group:v1:sha256:"));
}
