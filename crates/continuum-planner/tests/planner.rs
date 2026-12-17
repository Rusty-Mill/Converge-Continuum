//! The planner over real Git, a real change store and real transactions.

#[path = "../../continuum-worktree/tests/support/mod.rs"]
mod support;

use continuum_api::{ChangeApi, LocalCommandLog};
use continuum_git::hex;
use continuum_git::{GitCli, import_commit};
use continuum_graph::{Basis, Edge, EdgeKind, Fact, Graph, Key, NodeId, Observation, ObservedEdge};
use continuum_group::{Combination, GroupId};
use continuum_impact::{Relation, Unknown};
use continuum_kernel::{ChangeId, Dependency, DependencyKind, GitPath, PublishedChange};
use continuum_planner::{Block, Blocked, Contention, Plan, Proposal, plan};
use continuum_ports::{
    AuthContext, ExpectedVersion, IdempotencyKey, Permission, Principal, RepositoryId,
    TransactionId, Version,
};
use continuum_store::{ChangeStore, LocalChangeStore};
use continuum_transaction::{
    Branch, CheckName, Manifest, Membership, PolicyRef, Target, Transactions,
};
use support::{KEY, Repo, put};

type Api = ChangeApi<LocalChangeStore, LocalCommandLog>;

struct Fixture {
    repo: Repo,
    store: LocalChangeStore,
    txs: Transactions<Api>,
    base: String,
}

fn repository() -> RepositoryId {
    RepositoryId::new(KEY).expect("repository")
}

fn main_branch() -> Branch {
    Branch::new("refs/heads/main").expect("branch")
}

fn auth() -> AuthContext {
    AuthContext::new(
        Principal::new("agent:planner").expect("principal"),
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

fn v(n: u64) -> Version {
    Version::new(n).expect("version")
}

fn path(text: &str) -> GitPath {
    GitPath::new(text.as_bytes().to_vec()).expect("path")
}

impl Fixture {
    fn new() -> Self {
        let repo = Repo::new();
        let base = repo.commit(None, &[put("100644", "lib.txt", b"fn old\n")]);
        repo.set_main(&base);
        let store = LocalChangeStore::open(repo.root.join("store")).expect("store");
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
        }
    }

    /// Publish the change `files` make on `parent`, requiring `deps`.
    fn change(
        &self,
        parent: &str,
        files: &[support::File],
        deps: &[&PublishedChange],
    ) -> (String, PublishedChange) {
        let commit = self.repo.commit(Some(parent), files);
        let change = self.repo.change(&commit, deps);
        self.store.publish(&change).expect("publish");
        (commit, change)
    }

    /// Like `change`, with dependencies of the given kinds.
    fn change_with(
        &self,
        parent: &str,
        files: &[support::File],
        deps: &[(&PublishedChange, DependencyKind)],
    ) -> PublishedChange {
        let commit = self.repo.commit(Some(parent), files);
        let mut reader = GitCli::open(&self.repo.dir()).expect("open");
        let mut imported =
            import_commit(&mut reader, KEY, &self.repo.oid(&commit), &[]).expect("import");
        imported.change.dependencies = deps
            .iter()
            .map(|(d, kind)| Dependency {
                change: d.id().clone(),
                kind: *kind,
            })
            .collect();
        let change = imported.change.publish().expect("publish");
        self.store.publish(&change).expect("store");
        change
    }

    fn define_at(
        &self,
        name: &str,
        base: &str,
        changes: &[&PublishedChange],
        requires: &[&PublishedChange],
    ) -> Version {
        let target = Target {
            repository: repository(),
            branch: main_branch(),
            base: self.repo.oid(base),
        };
        let ids = |c: &[&PublishedChange]| c.iter().map(|c| c.id().clone()).collect::<Vec<_>>();
        let manifest = Manifest::new(
            Membership::new(target, ids(changes), ids(requires)).expect("membership"),
            [CheckName::new(format!("check-{name}")).expect("check")],
            [PolicyRef::new("policy:default@1").expect("policy")],
        )
        .expect("manifest");
        let id = tx(name);
        let expected = match self.txs.latest(&auth(), &repository(), &id) {
            Ok(r) => ExpectedVersion::Exactly(r.version),
            Err(_) => ExpectedVersion::Absent,
        };
        let key = IdempotencyKey::new(format!("{name}-{}", manifest.digest())).expect("key");
        self.txs
            .define(&auth(), &key, &id, &manifest, expected)
            .expect("define")
            .version
    }

    fn define(
        &self,
        name: &str,
        changes: &[&PublishedChange],
        requires: &[&PublishedChange],
    ) -> Version {
        self.define_at(name, &self.base, changes, requires)
    }

    fn plan(&self, eligible: &[(TransactionId, Version)], graph: Option<&Graph>) -> Plan {
        plan(
            &auth(),
            &self.txs,
            &self.store,
            &self.repo.dir(),
            &repository(),
            &main_branch(),
            eligible,
            graph,
        )
        .expect("plan")
    }
}

/// The main scenario: a dependent pair on one path, a compatible dependent pair,
/// an independent change, a rival edit of the same path, a declared requirement
/// nobody carries, and a transaction that needs the one it blocks.
struct Scenario {
    f: Fixture,
    eligible: Vec<(TransactionId, Version)>,
    rename: PublishedChange,
    follow: PublishedChange,
    caller: PublishedChange,
    uses: PublishedChange,
    other: PublishedChange,
    rival: PublishedChange,
    absent: PublishedChange,
}

fn scenario() -> Scenario {
    let f = Fixture::new();
    let base = f.base.clone();
    let (renamed, rename) = f.change(&base, &[put("100644", "lib.txt", b"fn new\n")], &[]);
    let (_, follow) = f.change(
        &renamed,
        &[put("100644", "lib.txt", b"fn newer\n")],
        &[&rename],
    );
    let (calling, caller) = f.change(&base, &[put("100644", "caller.txt", b"old\n")], &[]);
    let (_, uses) = f.change(&calling, &[put("100644", "uses.txt", b"u\n")], &[&caller]);
    let (_, other) = f.change(&base, &[put("100644", "other.txt", b"x\n")], &[]);
    let (_, rival) = f.change(&base, &[put("100644", "lib.txt", b"fn alt\n")], &[]);
    let (_, absent) = f.change(&base, &[put("100644", "f.txt", b"f\n")], &[]);
    // Declares `absent` in its manifest only; the change itself does not need it.
    let (needing, needs_absent) = f.change(&base, &[put("100644", "g.txt", b"g\n")], &[]);
    let (_, needs_blocked) = f.change(
        &needing,
        &[put("100644", "h.txt", b"h\n")],
        &[&needs_absent],
    );

    let eligible = vec![
        (tx("T-a"), f.define("T-a", &[&rename], &[])),
        (tx("T-b"), f.define("T-b", &[&follow], &[&rename])),
        (tx("T-c"), f.define("T-c", &[&caller], &[])),
        (tx("T-i"), f.define("T-i", &[&uses], &[&caller])),
        (tx("T-d"), f.define("T-d", &[&other], &[])),
        (tx("T-e"), f.define("T-e", &[&rival], &[])),
        (tx("T-g"), f.define("T-g", &[&needs_absent], &[&absent])),
        (
            tx("T-h"),
            f.define("T-h", &[&needs_blocked], &[&needs_absent]),
        ),
    ];
    Scenario {
        f,
        eligible,
        rename,
        follow,
        caller,
        uses,
        other,
        rival,
        absent,
    }
}

fn members(proposal: &Proposal) -> Vec<&str> {
    proposal
        .group
        .pins()
        .iter()
        .map(|p| p.transaction.as_str())
        .collect()
}

fn order(proposal: &Proposal) -> Vec<ChangeId> {
    proposal
        .order
        .steps
        .iter()
        .map(|s| s.change.clone())
        .collect()
}

#[test]
fn plans_groups_blocks_and_contention() {
    let s = scenario();
    let before = (s.f.repo.authority(), s.f.repo.worktrees());
    let plan = s.f.plan(&s.eligible, None);
    assert_eq!(
        (s.f.repo.authority(), s.f.repo.worktrees()),
        before,
        "planning writes nothing and creates no worktree"
    );
    assert_eq!(plan.base, s.f.repo.oid(&s.f.base));

    let groups: Vec<_> = plan
        .proposals
        .iter()
        .map(|p| (members(p), p.group.combination()))
        .collect();
    assert_eq!(
        groups,
        [
            (vec!["T-a", "T-b"], Combination::Ordered),
            (vec!["T-c", "T-i"], Combination::Compatible),
            (vec!["T-d"], Combination::Compatible),
            (vec!["T-e"], Combination::Compatible),
        ]
    );

    let dependent = &plan.proposals[0];
    assert_eq!(
        order(dependent),
        [s.rename.id().clone(), s.follow.id().clone()]
    );
    assert_eq!(
        dependent.order.steps[1]
            .after
            .iter()
            .map(|(c, _)| c.clone())
            .collect::<Vec<_>>(),
        [s.rename.id().clone()],
        "each position is explained by its dependencies"
    );
    assert_eq!(dependent.candidate.applied, order(dependent));
    assert_eq!(dependent.candidate.base_revision, plan.base);
    assert_eq!(&dependent.candidate.closure, &dependent.closure);
    assert_eq!(
        dependent
            .group
            .checks()
            .iter()
            .map(|c| c.as_str())
            .collect::<Vec<_>>(),
        ["check-T-a", "check-T-b"],
        "combined checks are pinned"
    );
    assert_eq!(
        dependent.group.pins()[1].version,
        v(1),
        "exact versions, not a change list"
    );
    let compatible = &plan.proposals[1];
    assert_eq!(
        order(compatible),
        [s.caller.id().clone(), s.uses.id().clone()]
    );
    assert_eq!(order(&plan.proposals[2]), [s.other.id().clone()]);
    assert_eq!(order(&plan.proposals[3]), [s.rival.id().clone()]);

    assert_eq!(
        plan.blocked,
        [
            Blocked {
                transaction: tx("T-g"),
                version: v(1),
                block: Block::Missing(s.absent.id().clone()),
            },
            Blocked {
                transaction: tx("T-h"),
                version: v(1),
                block: Block::Upstream(tx("T-g")),
            },
        ]
    );
    assert_eq!(
        plan.contention,
        [Contention::Paths {
            first: dependent.group.id(),
            second: plan.proposals[3].group.id(),
            paths: vec![path("lib.txt")],
        }]
    );
    assert_eq!(plan.unknowns, [Unknown::InteractionUnassessed]);
}

#[test]
fn plans_are_reproducible() {
    let s = scenario();
    let first = s.f.plan(&s.eligible, None);
    let mut reversed = s.eligible.clone();
    reversed.reverse();
    assert_eq!(
        first,
        s.f.plan(&reversed, None),
        "input order does not matter"
    );
    assert_eq!(
        first,
        s.f.plan(&s.eligible, None),
        "repeat planning is identical"
    );
    let trees: Vec<String> = first
        .proposals
        .iter()
        .map(|p| hex(&p.candidate.tree))
        .collect();
    let ids: Vec<GroupId> = first.proposals.iter().map(|p| p.group.id()).collect();
    assert_eq!(trees.len(), 4);
    assert_eq!(ids.len(), 4);
}

#[test]
fn stale_versions_bases_and_targets_are_blocked() {
    let f = Fixture::new();
    let base = f.base.clone();
    let (_, one) = f.change(&base, &[put("100644", "one.txt", b"1\n")], &[]);
    let (_, two) = f.change(&base, &[put("100644", "two.txt", b"2\n")], &[]);
    let (_, three) = f.change(&base, &[put("100644", "three.txt", b"3\n")], &[]);
    let old = f.define("T-old", &[&one], &[]);
    f.define("T-old", &[&one, &two], &[]);
    let earlier = f
        .repo
        .commit(None, &[put("100644", "lib.txt", b"earlier\n")]);
    let stale = f.define_at("T-stale", &earlier, &[&three], &[]);

    let plan = f.plan(&[(tx("T-old"), old), (tx("T-stale"), stale)], None);
    assert!(plan.proposals.is_empty());
    assert_eq!(
        plan.blocked,
        [
            Blocked {
                transaction: tx("T-old"),
                version: v(1),
                block: Block::Superseded { latest: v(2) },
            },
            Blocked {
                transaction: tx("T-stale"),
                version: v(1),
                block: Block::StaleBase {
                    defined: f.repo.oid(&earlier)
                },
            },
        ]
    );
    assert!(plan.unknowns.is_empty(), "nothing left to assess");
}

#[test]
fn a_change_carried_twice_blocks_the_later_transaction() {
    let f = Fixture::new();
    let base = f.base.clone();
    let (_, one) = f.change(&base, &[put("100644", "one.txt", b"1\n")], &[]);
    let first = f.define("T-1", &[&one], &[]);
    let second = f.define("T-2", &[&one], &[]);
    let plan = f.plan(&[(tx("T-2"), second), (tx("T-1"), first)], None);
    assert_eq!(plan.proposals.len(), 1);
    assert_eq!(members(&plan.proposals[0]), ["T-1"]);
    assert_eq!(
        plan.blocked[0].block,
        Block::SharedChange {
            change: one.id().clone(),
            with: tx("T-1"),
        }
    );
}

#[test]
fn a_candidate_that_does_not_apply_is_blocked() {
    let f = Fixture::new();
    let elsewhere = f.repo.commit(None, &[put("100644", "lib.txt", b"zzz\n")]);
    let (_, edit) = f.change(&elsewhere, &[put("100644", "lib.txt", b"q\n")], &[]);
    let version = f.define("T-x", &[&edit], &[]);
    let plan = f.plan(&[(tx("T-x"), version)], None);
    assert!(plan.proposals.is_empty());
    assert_eq!(
        plan.blocked[0].block,
        Block::Conflict {
            change: edit.id().clone(),
            path: path("lib.txt"),
        }
    );
    assert_eq!(f.repo.worktrees(), 1);
}

#[test]
fn transactions_that_need_each_other_on_one_path_are_blocked() {
    let f = Fixture::new();
    let base = f.base.clone();
    let (added, a) = f.change(&base, &[put("100644", "a.txt", b"a\n")], &[]);
    let (created, b) = f.change(&added, &[put("100644", "p.txt", b"1\n")], &[&a]);
    let (_, d) = f.change(&created, &[put("100644", "p.txt", b"2\n")], &[&b]);
    let first = f.define("T-1", &[&a, &d], &[&b]);
    let second = f.define("T-2", &[&b], &[&a]);
    let plan = f.plan(&[(tx("T-1"), first), (tx("T-2"), second)], None);
    assert!(plan.proposals.is_empty());
    assert!(
        plan.blocked
            .iter()
            .all(|b| b.block == Block::TransactionCycle),
        "{:?}",
        plan.blocked
    );
    assert_eq!(plan.blocked.len(), 2);
}

#[test]
fn optional_dependencies_inside_a_group_order_its_members() {
    let f = Fixture::new();
    let base = f.base.clone();
    let (shared_at, shared) = f.change(&base, &[put("100644", "c.txt", b"c\n")], &[]);
    let (created, first) = f.change(&shared_at, &[put("100644", "p.txt", b"1\n")], &[&shared]);
    // Optional on `first`: it does not pull it in, but orders it first.
    let second = f.change_with(
        &created,
        &[put("100644", "p.txt", b"2\n")],
        &[
            (&shared, DependencyKind::Required),
            (&first, DependencyKind::Optional),
        ],
    );
    let eligible = [
        (tx("T-a"), f.define("T-a", &[&second], &[&shared])),
        (tx("T-b"), f.define("T-b", &[&first], &[&shared])),
        (tx("T-c"), f.define("T-c", &[&shared], &[])),
    ];
    let plan = f.plan(&eligible, None);
    assert!(plan.blocked.is_empty(), "{:?}", plan.blocked);
    assert_eq!(plan.proposals.len(), 1);
    let proposal = &plan.proposals[0];
    assert_eq!(proposal.group.combination(), Combination::Ordered);
    assert_eq!(members(proposal), ["T-c", "T-b", "T-a"]);
    assert_eq!(
        order(proposal),
        [shared.id().clone(), first.id().clone(), second.id().clone()]
    );
}

#[test]
fn graph_evidence_explains_interaction_between_proposals() {
    let s = scenario();
    let key = |t: &str| Key::new(t).expect("key");
    let file = |p: &str| NodeId::File {
        repository: key(KEY),
        path: path(p),
    };
    let component = NodeId::Component {
        repository: key(KEY),
        name: key("core"),
    };
    let owns = |p: &str| ObservedEdge {
        edge: Edge::new(component.clone(), EdgeKind::Owns, file(p)).expect("edge"),
        basis: Basis::Observed,
    };
    let mut facts: Vec<Fact> = [&s.rename, &s.follow, &s.caller, &s.uses, &s.other, &s.rival]
        .into_iter()
        .map(|c| Fact::Change(c.clone()))
        .collect();
    facts.push(Fact::Observation(
        Observation::new(
            key("cargo"),
            component.clone(),
            key(KEY),
            s.f.repo.oid(&s.f.base),
            vec![owns("caller.txt"), owns("other.txt")],
        )
        .expect("observation"),
    ));
    let graph = Graph::rebuild(facts);
    let plan = s.f.plan(&s.eligible, Some(&graph));

    let related: Vec<_> = plan
        .contention
        .iter()
        .filter_map(|c| match c {
            Contention::Related {
                change,
                other,
                reasons,
                ..
            } => Some((
                change.clone(),
                other.clone(),
                reasons.iter().map(|r| r.relation).collect::<Vec<_>>(),
            )),
            Contention::Paths { .. } => None,
        })
        .collect();
    assert!(
        related.contains(&(
            s.caller.id().clone(),
            s.other.id().clone(),
            vec![Relation::SharedComponent]
        )),
        "{related:?}"
    );
    assert!(
        related.contains(&(
            s.rename.id().clone(),
            s.rival.id().clone(),
            vec![Relation::SharedPath]
        )),
        "{related:?}"
    );
    assert!(!plan.unknowns.contains(&Unknown::InteractionUnassessed));
}

#[test]
fn planning_needs_assess_integration() {
    let f = Fixture::new();
    let reader = AuthContext::new(
        Principal::new("agent:reader").expect("principal"),
        [(Permission::ReadChanges, repository())],
    );
    let refused = plan(
        &reader,
        &f.txs,
        &f.store,
        &f.repo.dir(),
        &repository(),
        &main_branch(),
        &[],
        None,
    );
    assert!(matches!(
        refused,
        Err(continuum_planner::Error::Port(
            continuum_ports::PortError::Forbidden { .. }
        ))
    ));
    let twice = plan(
        &auth(),
        &f.txs,
        &f.store,
        &f.repo.dir(),
        &repository(),
        &main_branch(),
        &[(tx("T"), v(1)), (tx("T"), v(2))],
        None,
    );
    assert!(matches!(
        twice,
        Err(continuum_planner::Error::DuplicateTransaction(_))
    ));
}
