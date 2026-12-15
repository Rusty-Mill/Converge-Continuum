//! Joining a #902 conflict assessment: binding, pairs, scope, pages and order.

use continuum_closure::{Closure, Target, resolve};
use continuum_conflict::{Assessment, Gap, Kind, Pair, Relation, assess};
use continuum_git::{Error as GitError, ObjectFormat, ObjectKind, ObjectReader};
use continuum_graph::{Fact, Graph};
use continuum_impact::{QueryError, Unknown};
use continuum_intel::*;
use continuum_kernel::{
    Annotations, ChangeId, Dependency, DependencyKind, FileMode, FileState, GitBase, GitObjectId,
    GitPath, Modification, Provenance, PublishedChange, WorkingChange,
};
use continuum_store::{ChangeStore, Publication, StoreError};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

const MILL: &str = "repo:mill";

#[derive(Default)]
struct Memory(Mutex<BTreeMap<ChangeId, PublishedChange>>);
impl ChangeStore for Memory {
    fn publish(&self, change: &PublishedChange) -> Result<Publication, StoreError> {
        let mut map = self.0.lock().expect("lock");
        map.insert(change.id().clone(), change.clone());
        Ok(Publication::Created)
    }
    fn get(&self, id: &ChangeId) -> Result<Option<PublishedChange>, StoreError> {
        Ok(self.0.lock().expect("lock").get(id).cloned())
    }
}

/// No snapshots are supplied, so assessment never reads Git.
struct NoGit;
impl ObjectReader for NoGit {
    fn format(&self) -> ObjectFormat {
        ObjectFormat::Sha1
    }
    fn read(&mut self, id: &GitObjectId) -> Result<Option<(ObjectKind, Vec<u8>)>, GitError> {
        Err(GitError::MissingObject(id.clone()))
    }
    fn kind(&mut self, id: &GitObjectId) -> Result<Option<ObjectKind>, GitError> {
        Err(GitError::MissingObject(id.clone()))
    }
}

fn commit(byte: u8) -> GitObjectId {
    GitObjectId::Sha1([byte; 20])
}
fn path(text: &str) -> GitPath {
    GitPath::new(text.as_bytes().to_vec()).expect("path")
}

fn change(blob: u8, paths: &[&str], dependencies: Vec<Dependency>) -> PublishedChange {
    WorkingChange {
        base: GitBase {
            repository: MILL.into(),
            revision: commit(0x11),
            tree: commit(0x22),
        },
        modifications: paths
            .iter()
            .map(|p| Modification {
                path: path(p),
                before: None,
                after: Some(FileState {
                    mode: FileMode::Regular,
                    object: commit(blob),
                }),
            })
            .collect(),
        parents: vec![],
        dependencies,
        provenance: Provenance {
            actor: "agent:intel-conflict-test".into(),
            work_items: vec!["mill:1827".into()],
        },
        annotations: Annotations::default(),
    }
    .publish()
    .expect("publish")
}

/// `b` requires `a`; `c` is concurrent and also writes `src/a.rs`.
struct Fixture {
    a: PublishedChange,
    b: PublishedChange,
    c: PublishedChange,
    store: Memory,
    target: Target,
    closure: Closure,
    graph: Graph,
}

fn fixture() -> Fixture {
    let a = change(1, &["src/a.rs"], vec![]);
    let required = Dependency {
        change: a.id().clone(),
        kind: DependencyKind::Required,
    };
    let b = change(2, &["src/b.rs"], vec![required]);
    let c = change(3, &["src/a.rs", "src/c.rs"], vec![]);
    let store = Memory::default();
    for published in [&a, &b, &c] {
        store.publish(published).expect("store");
    }
    let target = Target {
        repository: MILL.into(),
        revision: commit(0x11),
    };
    let closure = resolve(&store, &target, &roots(&b, &c)).expect("closure");
    let graph = Graph::rebuild([a.clone(), b.clone(), c.clone()].map(Fact::Change));
    Fixture {
        a,
        b,
        c,
        store,
        target,
        closure,
        graph,
    }
}

fn roots(b: &PublishedChange, c: &PublishedChange) -> Vec<ChangeId> {
    vec![b.id().clone(), c.id().clone()]
}

fn assessment(f: &Fixture, roots: &[ChangeId]) -> Assessment {
    assess(&f.store, &mut NoGit, &f.target, roots, &BTreeMap::new()).expect("assess")
}

fn scope() -> Scope {
    Scope::new([MILL.to_owned()])
}
fn budget(page: usize) -> Budget {
    Budget::new(8, 256, page).expect("budget")
}

fn pairs(answer: &Answer) -> Vec<Pair> {
    answer
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Pair(p) => Some(p.clone()),
            _ => None,
        })
        .collect()
}

fn ordered(x: &ChangeId, y: &ChangeId) -> (ChangeId, ChangeId) {
    match x < y {
        true => (x.clone(), y.clone()),
        false => (y.clone(), x.clone()),
    }
}

#[test]
fn without_an_assessment_interaction_is_unassessed() {
    let f = fixture();
    let intel = Intelligence::new(&f.graph, &f.closure, Snapshot(1));
    let answer = intel
        .query(&scope(), Request::Conflicts(None), budget(8))
        .expect("conflicts");
    assert!(answer.items.is_empty());
    assert_eq!(answer.assessment, None);
    assert_eq!(answer.unknowns, vec![Unknown::InteractionUnassessed]);
}

#[test]
fn an_assessment_of_another_closure_is_refused() {
    let f = fixture();
    let narrower = assessment(&f, &[f.b.id().clone()]);
    let intel = Intelligence::new(&f.graph, &f.closure, Snapshot(1));
    let refused = intel.with_assessment(&narrower).err();
    assert_eq!(refused, Some(IntelError::AssessmentMismatch));
}

#[test]
fn an_unresolved_assessment_is_refused() {
    let f = fixture();
    let stray = change(9, &["src/z.rs"], vec![]);
    let unresolved = assessment(&f, &[stray.id().clone()]);
    let intel = Intelligence::new(&f.graph, &f.closure, Snapshot(1));
    let refused = intel.with_assessment(&unresolved).err();
    assert_eq!(refused, Some(IntelError::AssessmentMismatch));
}

#[test]
fn every_member_pair_is_explained() {
    let f = fixture();
    let bound = assessment(&f, &roots(&f.b, &f.c));
    let intel = Intelligence::new(&f.graph, &f.closure, Snapshot(1))
        .with_assessment(&bound)
        .expect("bind");
    let answer = intel
        .query(&scope(), Request::Conflicts(None), budget(8))
        .expect("conflicts");
    assert_eq!(answer.assessment.as_ref(), Some(bound.id()));
    assert!(answer.unknowns.is_empty());
    let by_pair: BTreeMap<(ChangeId, ChangeId), Pair> = pairs(&answer)
        .into_iter()
        .map(|p| ((p.first.clone(), p.second.clone()), p))
        .collect();
    assert_eq!(by_pair.len(), 3);

    let ab = &by_pair[&ordered(f.a.id(), f.b.id())];
    let expected = Relation::Ordered {
        dependency: f.a.id().clone(),
        dependent: f.b.id().clone(),
    };
    assert_eq!(ab.relation, expected);
    assert_eq!(ab.kinds, BTreeSet::from([Kind::StructuralDependency]));

    let ac = &by_pair[&ordered(f.a.id(), f.c.id())];
    assert_eq!(ac.relation, Relation::Concurrent);
    assert_eq!(ac.kinds, BTreeSet::from([Kind::Structural, Kind::Unknown]));
    assert!(!ac.findings.is_empty());

    let bc = &by_pair[&ordered(f.b.id(), f.c.id())];
    assert_eq!(bc.kinds, BTreeSet::from([Kind::Unknown]));
    assert!(bc.findings.is_empty());

    for member in [&f.a, &f.b, &f.c] {
        let participant = intel.participant(member.id()).expect("participant");
        assert_eq!(participant.gap, Some(Gap::NoEvidence));
        assert_eq!(participant.evidence, None);
    }
}

#[test]
fn pairs_can_be_narrowed_to_one_member() {
    let f = fixture();
    let bound = assessment(&f, &roots(&f.b, &f.c));
    let intel = Intelligence::new(&f.graph, &f.closure, Snapshot(1))
        .with_assessment(&bound)
        .expect("bind");
    let request = Request::Conflicts(Some(f.c.id().clone()));
    let answer = intel
        .query(&scope(), request, budget(8))
        .expect("conflicts");
    let found = pairs(&answer);
    assert_eq!(found.len(), 2);
    assert!(
        found
            .iter()
            .all(|p| &p.first == f.c.id() || &p.second == f.c.id())
    );

    let stray = change(9, &["src/z.rs"], vec![]);
    let refused = intel.query(
        &scope(),
        Request::Conflicts(Some(stray.id().clone())),
        budget(8),
    );
    assert_eq!(
        refused,
        Err(IntelError::Query(QueryError::NotAMember(
            stray.id().clone()
        )))
    );
}

#[test]
fn pair_pages_concatenate_and_scope_still_applies() {
    let f = fixture();
    let bound = assessment(&f, &roots(&f.b, &f.c));
    let intel = Intelligence::new(&f.graph, &f.closure, Snapshot(4))
        .with_assessment(&bound)
        .expect("bind");
    let whole = intel
        .query(&scope(), Request::Conflicts(None), budget(8))
        .expect("whole");
    let mut paged = vec![];
    let mut answer = intel
        .query(&scope(), Request::Conflicts(None), budget(1))
        .expect("first");
    loop {
        paged.extend(answer.items.clone());
        let Some(next) = answer.next.clone() else {
            break;
        };
        answer = intel.resume(&scope(), &next).expect("page");
    }
    assert_eq!(paged, whole.items);
    assert_eq!(whole.total, 3);

    let outsider = Scope::new(["repo:other".to_owned()]);
    let refused = intel.query(&outsider, Request::Conflicts(None), budget(8));
    assert_eq!(refused, Err(IntelError::Unauthorized));
}

#[test]
fn a_bound_assessment_answers_order_interaction() {
    let f = fixture();
    let unbound = Intelligence::new(&f.graph, &f.closure, Snapshot(1));
    let before = unbound
        .query(&scope(), Request::Order, budget(8))
        .expect("order");
    assert!(before.unknowns.contains(&Unknown::InteractionUnassessed));

    let bound = assessment(&f, &roots(&f.b, &f.c));
    let intel = unbound.with_assessment(&bound).expect("bind");
    let after = intel
        .query(&scope(), Request::Order, budget(8))
        .expect("order");
    assert!(!after.unknowns.contains(&Unknown::InteractionUnassessed));
    assert_eq!(after.items, before.items);
}

#[test]
fn port_pages_with_unknown_pairs_are_incomplete() {
    use continuum_ports::{
        AuthContext, ConflictClass, Finding, IntelQuery, IntelligencePort, Permission, Principal,
        RepositoryId,
    };
    let f = fixture();
    let all = assessment(&f, &roots(&f.b, &f.c));
    let intel = Intelligence::new(&f.graph, &f.closure, Snapshot(1))
        .with_assessment(&all)
        .expect("bind");
    let repo = RepositoryId::new(MILL).expect("repository");
    let auth = AuthContext::new(
        Principal::new("agent:reader").expect("principal"),
        [(Permission::ReadIntelligence, repo.clone())],
    );
    let answer = IntelligencePort::query(
        &intel,
        &auth,
        &repo,
        &IntelQuery::Conflicts(f.c.id().clone()),
    )
    .expect("conflicts");
    let unknown = Finding::Conflict {
        with: f.b.id().clone(),
        class: ConflictClass::Unknown,
    };
    assert!(answer.value.findings.contains(&unknown));
    assert!(
        !answer.value.complete,
        "an Unknown classification is not a complete answer"
    );
}
