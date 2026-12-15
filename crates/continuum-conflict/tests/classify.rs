mod support;

use continuum_conflict::*;
use continuum_deps::{
    Analyzer, Declared, DepKind, Metadata, Package, Snapshot, Source, Status,
    Target as CargoTarget, Workspace,
};
use continuum_kernel::*;
use std::collections::{BTreeMap, BTreeSet};
use support::*;

const REPO: &str = "repo:example";

fn oid(byte: u8) -> GitObjectId {
    GitObjectId::Sha1([byte; 20])
}
fn path(text: &str) -> GitPath {
    GitPath::new(text.as_bytes().to_vec()).expect("path")
}
fn edit(text: &str, before: u8, after: u8) -> Modification {
    Modification {
        path: path(text),
        before: state(oid(before)),
        after: state(oid(after)),
    }
}
fn add(text: &str, after: u8) -> Modification {
    Modification {
        path: path(text),
        before: None,
        after: state(oid(after)),
    }
}
thread_local! {
    /// Git objects for every change built in this test thread.
    static GIT: std::cell::RefCell<MemoryGit> = std::cell::RefCell::new(MemoryGit::default());
}
/// The change's base tree holds exactly its `before` states.
fn change_in(
    repository: &str,
    mods: Vec<Modification>,
    deps: Vec<Dependency>,
    actor: &str,
) -> PublishedChange {
    let files: Vec<(Vec<u8>, FileState)> = mods
        .iter()
        .filter_map(|m| m.before.clone().map(|s| (m.path.as_bytes().to_vec(), s)))
        .collect();
    let view: Vec<(&[u8], &FileState)> = files.iter().map(|(p, s)| (p.as_slice(), s)).collect();
    let tree = GIT.with(|g| g.borrow_mut().tree(&view));
    publish(repository, (oid(0x11), tree), mods, deps, actor)
}
fn change(mods: Vec<Modification>, deps: Vec<Dependency>, actor: &str) -> PublishedChange {
    change_in(REPO, mods, deps, actor)
}
/// Commit the change's exact result and pin metadata at its base and that commit.
fn pin(change: &PublishedChange) -> Snapshots {
    let files: Vec<(Vec<u8>, FileState)> = change
        .manifest()
        .modifications()
        .iter()
        .filter_map(|m| m.after.clone().map(|s| (m.path.as_bytes().to_vec(), s)))
        .collect();
    let view: Vec<(&[u8], &FileState)> = files.iter().map(|(p, s)| (p.as_slice(), s)).collect();
    let commit = GIT.with(|g| {
        let mut g = g.borrow_mut();
        let tree = g.tree(&view);
        g.commit(&tree)
    });
    Snapshots {
        base: snapshot(change.manifest().base().revision.clone()),
        result: snapshot(commit),
    }
}
fn requires(change: &PublishedChange) -> Dependency {
    Dependency {
        change: change.id().clone(),
        kind: DependencyKind::Required,
    }
}
fn target() -> continuum_closure::Target {
    support::target(REPO, oid(0x33))
}

/// `app` depends on `core`; `docs/` belongs to no member.
fn workspace() -> Workspace {
    let package = |name: &str, deps: Vec<Declared>| Package {
        name: name.into(),
        version: "0.1.0".into(),
        dir: format!("crates/{name}"),
        targets: vec![CargoTarget {
            name: name.replace('-', "_"),
            kinds: vec!["lib".into()],
            src: format!("crates/{name}/src/lib.rs"),
        }],
        features: BTreeMap::new(),
        dependencies: deps,
    };
    let core = Declared {
        name: "core".into(),
        req: "*".into(),
        kind: DepKind::Normal,
        optional: false,
        platform: None,
        features: vec![],
        default_features: true,
        source: Source::Member("core".into()),
    };
    Workspace {
        members: vec![package("app", vec![core]), package("core", vec![])],
    }
}
fn snapshot(revision: GitObjectId) -> Snapshot {
    Snapshot {
        revision,
        metadata: Metadata::Observed {
            analyzer: Analyzer {
                tool: "cargo".into(),
                version: "cargo 1.99.1 (5f94df478 2026-08-27)".into(),
                args: vec!["metadata".into(), "--no-deps".into()],
            },
            workspace: workspace(),
        },
    }
}
fn with_evidence(changes: &[&PublishedChange]) -> BTreeMap<ChangeId, Snapshots> {
    changes.iter().map(|c| (c.id().clone(), pin(c))).collect()
}
fn assess(
    store: &Memory,
    target: &continuum_closure::Target,
    roots: &[ChangeId],
    snapshots: &BTreeMap<ChangeId, Snapshots>,
) -> Result<Assessment, AssessError> {
    GIT.with(|g| {
        let mut git = g.borrow_mut();
        continuum_conflict::assess(store, &mut *git, target, roots, snapshots)
    })
}
fn roots(changes: &[&PublishedChange]) -> Vec<ChangeId> {
    changes.iter().map(|c| c.id().clone()).collect()
}
fn only_pair(assessment: &Assessment) -> &Pair {
    match assessment.outcome() {
        Outcome::Resolved { pairs, .. } => {
            assert_eq!(pairs.len(), 1);
            &pairs[0]
        }
        other => panic!("expected a resolved assessment, got {other:?}"),
    }
}
fn kinds(list: &[Kind]) -> BTreeSet<Kind> {
    list.iter().copied().collect()
}

#[test]
fn disjoint_paths_in_one_component_are_a_semantic_risk() {
    let a = change(
        vec![edit("crates/app/src/main.rs", 5, 6)],
        vec![],
        "agent:a",
    );
    let b = change(vec![edit("crates/app/src/lib.rs", 1, 2)], vec![], "agent:b");
    let store = Memory::with(&[&a, &b]);
    let assessed = assess(
        &store,
        &target(),
        &roots(&[&a, &b]),
        &with_evidence(&[&a, &b]),
    )
    .expect("assess");
    let pair = only_pair(&assessed);
    assert_eq!(pair.relation, Relation::Concurrent);
    assert_eq!(pair.kinds, kinds(&[Kind::SemanticRisk]));
}

#[test]
fn no_detected_interaction_is_independent() {
    // Two workspaces' worth of evidence that never meet: give each change evidence
    // whose only impact is its own package by using two unrelated members.
    let unrelated = Workspace {
        members: workspace()
            .members
            .into_iter()
            .map(|mut p| {
                p.dependencies.clear();
                p
            })
            .collect(),
    };
    let a = change(vec![edit("crates/app/src/lib.rs", 1, 2)], vec![], "agent:a");
    let b = change(
        vec![edit("crates/core/src/lib.rs", 3, 4)],
        vec![],
        "agent:b",
    );
    let rewire = |mut snapshot: Snapshot| {
        if let Metadata::Observed { workspace, .. } = &mut snapshot.metadata {
            *workspace = unrelated.clone();
        }
        snapshot
    };
    let evidence: BTreeMap<_, _> = [&a, &b]
        .iter()
        .map(|c| {
            let pinned = pin(c);
            let pinned = Snapshots {
                base: rewire(pinned.base),
                result: rewire(pinned.result),
            };
            (c.id().clone(), pinned)
        })
        .collect();
    let store = Memory::with(&[&a, &b]);
    let assessed = assess(&store, &target(), &roots(&[&a, &b]), &evidence).expect("assess");
    let pair = only_pair(&assessed);
    assert!(pair.findings.is_empty());
    assert_eq!(pair.kinds, kinds(&[Kind::Independent]));
    assert_eq!(assessed.kinds(), kinds(&[Kind::Independent]));
}

#[test]
fn same_path_is_structural_and_identical_edits_are_marked() {
    let a = change(vec![edit("crates/app/src/lib.rs", 1, 2)], vec![], "agent:a");
    let b = change(vec![edit("crates/app/src/lib.rs", 1, 3)], vec![], "agent:b");
    let same = change(
        vec![edit("crates/app/src/lib.rs", 1, 2)],
        vec![],
        "agent:same",
    );
    let store = Memory::with(&[&a, &b, &same]);
    let assessed = assess(
        &store,
        &target(),
        &roots(&[&a, &b]),
        &with_evidence(&[&a, &b]),
    )
    .expect("assess");
    let pair = only_pair(&assessed);
    assert!(pair.findings.contains(&Finding::OverlappingPath {
        path: path("crates/app/src/lib.rs"),
        identical: false,
    }));
    assert!(pair.kinds.contains(&Kind::Structural));
    let assessed =
        assess(&store, &target(), &roots(&[&a, &same]), &BTreeMap::new()).expect("assess");
    let pair = only_pair(&assessed);
    assert_eq!(
        pair.findings,
        vec![Finding::OverlappingPath {
            path: path("crates/app/src/lib.rs"),
            identical: true,
        }]
    );
}

#[test]
fn file_against_directory_is_structural() {
    let a = change(vec![edit("docs/guide", 1, 2)], vec![], "agent:a");
    let b = change(vec![add("docs/guide/intro.md", 3)], vec![], "agent:b");
    let store = Memory::with(&[&a, &b]);
    let assessed = assess(&store, &target(), &roots(&[&a, &b]), &BTreeMap::new()).expect("assess");
    let pair = only_pair(&assessed);
    assert_eq!(
        pair.findings,
        vec![Finding::NestedPath {
            file: path("docs/guide"),
            nested: path("docs/guide/intro.md"),
        }]
    );
    assert_eq!(pair.kinds, kinds(&[Kind::Structural, Kind::Unknown]));
}

#[test]
fn dependency_relation_is_structural_dependency_not_conflict() {
    let a = change(
        vec![edit("crates/core/src/lib.rs", 1, 2)],
        vec![],
        "agent:a",
    );
    let b = change(
        vec![edit("crates/core/src/lib.rs", 2, 3)],
        vec![requires(&a)],
        "agent:b",
    );
    let c = change(
        vec![add("crates/app/src/new.rs", 4)],
        vec![requires(&b)],
        "agent:c",
    );
    let store = Memory::with(&[&a, &b, &c]);
    let assessed = assess(
        &store,
        &target(),
        &roots(&[&c]),
        &with_evidence(&[&a, &b, &c]),
    )
    .expect("assess");
    let Outcome::Resolved { pairs, .. } = assessed.outcome() else {
        panic!("resolved");
    };
    assert_eq!(pairs.len(), 3);
    for pair in pairs {
        assert!(pair.findings.is_empty(), "ordered pairs carry no findings");
        assert_eq!(pair.kinds, kinds(&[Kind::StructuralDependency]));
        let Relation::Ordered {
            dependency,
            dependent,
        } = &pair.relation
        else {
            panic!("ordered");
        };
        let position = |id: &ChangeId| [&a, &b, &c].iter().position(|x| x.id() == id);
        assert!(
            position(dependency) < position(dependent),
            "transitive order"
        );
    }
}

#[test]
fn missing_evidence_and_unattributed_paths_are_unknown() {
    let a = change(vec![edit("crates/app/src/lib.rs", 1, 2)], vec![], "agent:a");
    let b = change(vec![edit("docs/notes.md", 3, 4)], vec![], "agent:b");
    let store = Memory::with(&[&a, &b]);
    let none = assess(&store, &target(), &roots(&[&a, &b]), &BTreeMap::new()).expect("none");
    assert_eq!(only_pair(&none).kinds, kinds(&[Kind::Unknown]));
    let full = assess(
        &store,
        &target(),
        &roots(&[&a, &b]),
        &with_evidence(&[&a, &b]),
    )
    .expect("full");
    let Outcome::Resolved { participants, .. } = full.outcome() else {
        panic!("resolved");
    };
    let gap = |id: &ChangeId| participants.iter().find(|p| &p.change == id).map(|p| p.gap);
    assert_eq!(gap(a.id()), Some(None));
    assert_eq!(gap(b.id()), Some(Some(Gap::UnattributedPaths)));
    // Disjoint paths with an unattributed path: never Independent.
    assert_eq!(only_pair(&full).kinds, kinds(&[Kind::Unknown]));
}

#[test]
fn shared_component_records_both_statuses() {
    let a = change(
        vec![edit("crates/core/src/lib.rs", 1, 2)],
        vec![],
        "agent:a",
    );
    let b = change(vec![edit("crates/app/src/lib.rs", 3, 4)], vec![], "agent:b");
    let store = Memory::with(&[&a, &b]);
    let assessed = assess(
        &store,
        &target(),
        &roots(&[&a, &b]),
        &with_evidence(&[&a, &b]),
    )
    .expect("assess");
    let pair = only_pair(&assessed);
    let (first, second) = if pair.first == *a.id() {
        (Status::Inferred, Status::Observed)
    } else {
        (Status::Observed, Status::Inferred)
    };
    // core's edit reaches app through the reverse dependency (inferred); app's
    // edit is app's own target root (observed). Disjoint paths, shared component.
    assert_eq!(
        pair.findings,
        vec![Finding::SharedComponent {
            package: "app".into(),
            first,
            second,
        }]
    );
    assert_eq!(pair.kinds, kinds(&[Kind::SemanticRisk]));
}

#[test]
fn unresolved_closure_is_a_dependency_conflict() {
    let a = change(
        vec![edit("crates/core/src/lib.rs", 1, 2)],
        vec![],
        "agent:a",
    );
    let b = change(
        vec![edit("crates/app/src/lib.rs", 3, 4)],
        vec![requires(&a)],
        "agent:b",
    );
    let store = Memory::with(&[&b]);
    let assessed = assess(&store, &target(), &roots(&[&b]), &BTreeMap::new()).expect("assess");
    assert_eq!(
        assessed.outcome(),
        &Outcome::Unresolved(DependencyConflict::MissingRequired {
            change: b.id().clone(),
            missing: a.id().clone(),
        })
    );
    assert_eq!(assessed.kinds(), kinds(&[Kind::Dependency]));

    let other = change_in("repo:other", vec![edit("x", 1, 2)], vec![], "agent:o");
    let store = Memory::with(&[&other]);
    let assessed = assess(&store, &target(), &roots(&[&other]), &BTreeMap::new()).expect("assess");
    assert!(matches!(
        assessed.outcome(),
        Outcome::Unresolved(DependencyConflict::Incompatible { .. })
    ));
    let unknown = assess(
        &Memory::default(),
        &target(),
        &roots(&[&a]),
        &BTreeMap::new(),
    )
    .expect("unknown");
    assert_eq!(
        unknown.outcome(),
        &Outcome::Unresolved(DependencyConflict::UnknownRoot(a.id().clone()))
    );
}

#[test]
fn invalid_requests_and_evidence_fail() {
    let a = change(vec![edit("crates/app/src/lib.rs", 1, 2)], vec![], "agent:a");
    let b = change(
        vec![edit("crates/core/src/lib.rs", 3, 4)],
        vec![],
        "agent:b",
    );
    let store = Memory::with(&[&a, &b]);
    assert!(matches!(
        assess(&store, &target(), &[], &BTreeMap::new()),
        Err(AssessError::Closure(_))
    ));
    match assess(&store, &target(), &roots(&[&a]), &with_evidence(&[&a, &b])) {
        Err(AssessError::UnrelatedEvidence(id)) => assert_eq!(&id, b.id()),
        other => panic!("expected UnrelatedEvidence, got {other:?}"),
    }
    // Snapshots pinned to b's result, filed under a: a stale or foreign result.
    let wrong: BTreeMap<_, _> = [(a.id().clone(), pin(&b))].into();
    match assess(&store, &target(), &roots(&[&a]), &wrong) {
        Err(AssessError::EvidenceMismatch(id)) => assert_eq!(&id, a.id()),
        other => panic!("expected EvidenceMismatch, got {other:?}"),
    }
    // A base snapshot at another revision.
    let mut moved = pin(&a);
    moved.base.revision = oid(0x99);
    let moved: BTreeMap<_, _> = [(a.id().clone(), moved)].into();
    assert!(matches!(
        assess(&store, &target(), &roots(&[&a]), &moved),
        Err(AssessError::EvidenceMismatch(_))
    ));
    // A result commit Git does not hold.
    let mut absent = pin(&a);
    absent.result.revision = oid(0x98);
    let absent: BTreeMap<_, _> = [(a.id().clone(), absent)].into();
    match assess(&store, &target(), &roots(&[&a]), &absent) {
        Err(AssessError::Git { change, .. }) => assert_eq!(&change, a.id()),
        other => panic!("expected Git, got {other:?}"),
    }
}

/// Absent metadata at a pinned revision leaves every path unattributed, so the
/// pair is Unknown and never Independent.
#[test]
fn absent_metadata_is_unknown() {
    let a = change(vec![edit("crates/app/src/lib.rs", 1, 2)], vec![], "agent:a");
    let b = change(
        vec![edit("crates/core/src/lib.rs", 3, 4)],
        vec![],
        "agent:b",
    );
    let store = Memory::with(&[&a, &b]);
    let mut pinned = with_evidence(&[&a, &b]);
    if let Some(s) = pinned.get_mut(a.id()) {
        s.result.metadata = Metadata::Absent {
            reason: "no Cargo.toml".into(),
            analyzer: None,
        };
    }
    let assessed = assess(&store, &target(), &roots(&[&a, &b]), &pinned).expect("assess");
    let pair = only_pair(&assessed);
    assert!(pair.kinds.contains(&Kind::Unknown));
    assert!(!pair.kinds.contains(&Kind::Independent));
}

#[test]
fn assessment_is_deterministic_and_binds_its_inputs() {
    let a = change(
        vec![edit("crates/core/src/lib.rs", 1, 2)],
        vec![],
        "agent:a",
    );
    let b = change(vec![edit("crates/app/src/lib.rs", 3, 4)], vec![], "agent:b");
    let store = Memory::with(&[&a, &b]);
    let ev = with_evidence(&[&a, &b]);
    let first = assess(&store, &target(), &roots(&[&a, &b]), &ev).expect("first");
    let again = assess(&store, &target(), &roots(&[&b, &a]), &ev).expect("again");
    assert_eq!(first, again);
    assert!(
        first
            .id()
            .to_string()
            .starts_with("cc-assessment:v1:sha256:")
    );
    assert_eq!(first.detector(), &DETECTOR);
    // Evidence provenance, the target and evidence presence are all bound.
    let mut other_analyzer = ev.clone();
    if let Some(e) = other_analyzer.get_mut(a.id())
        && let Metadata::Observed { analyzer, .. } = &mut e.result.metadata
    {
        analyzer.version = "cargo 2.0.0".into();
    }
    let reassessed = assess(&store, &target(), &roots(&[&a, &b]), &other_analyzer).expect("re");
    assert_ne!(first.id(), reassessed.id());
    let moved = support::target(REPO, oid(0x34));
    let moved = assess(&store, &moved, &roots(&[&a, &b]), &ev).expect("moved");
    assert_ne!(first.id(), moved.id());
    let bare = assess(&store, &target(), &roots(&[&a, &b]), &BTreeMap::new()).expect("bare");
    assert_ne!(first.id(), bare.id());
}

#[test]
fn published_changes_are_untouched() {
    let a = change(
        vec![edit("crates/core/src/lib.rs", 1, 2)],
        vec![],
        "agent:a",
    );
    let b = change(
        vec![edit("crates/core/src/lib.rs", 1, 3)],
        vec![],
        "agent:b",
    );
    let store = Memory::with(&[&a, &b]);
    let before = [a.canonical_bytes().to_vec(), b.canonical_bytes().to_vec()];
    assess(&store, &target(), &roots(&[&a, &b]), &BTreeMap::new()).expect("assess");
    use continuum_store::ChangeStore;
    for (change, bytes) in [&a, &b].iter().zip(before) {
        let stored = store.get(change.id()).expect("get").expect("stored");
        assert_eq!(stored.canonical_bytes(), bytes.as_slice());
    }
}
