//! Attribution over real `cargo metadata` output for this repository at
//! 66575ba (main after M1), plus small hand-built workspaces for edge cases.
use continuum_deps::{
    Analyzer, Declared, DepKind, Edge, Evidence, Metadata, Package, PathClass, Reason, Side,
    Snapshot, Source, Status, Target, Workspace, attribute, parse_metadata,
};
use continuum_kernel::{FileMode, FileState, GitObjectId, GitPath, Modification};
use std::collections::BTreeMap;

const FIXTURE: &str = include_str!("fixtures/converge-continuum-66575ba.json");

fn revision(byte: u8) -> GitObjectId {
    GitObjectId::Sha1([byte; 20])
}

fn analyzer() -> Analyzer {
    Analyzer {
        tool: "cargo".to_owned(),
        version: "cargo 1.99.1 (5f94df478 2026-08-27)".to_owned(),
        args: vec!["metadata".to_owned(), "--no-deps".to_owned()],
    }
}

fn observed(byte: u8, workspace: &Workspace) -> Snapshot {
    Snapshot {
        revision: revision(byte),
        metadata: Metadata::Observed {
            analyzer: analyzer(),
            workspace: workspace.clone(),
        },
    }
}

fn state(byte: u8, mode: FileMode) -> Option<FileState> {
    Some(FileState {
        mode,
        object: GitObjectId::Sha1([byte; 20]),
    })
}

fn edit(path: &str) -> Modification {
    edit_bytes(path.as_bytes(), FileMode::Regular)
}

fn edit_bytes(path: &[u8], mode: FileMode) -> Modification {
    Modification {
        path: GitPath::new(path.to_vec()).expect("path"),
        before: state(1, mode),
        after: state(2, mode),
    }
}

fn add(path: &str) -> Modification {
    Modification {
        before: None,
        ..edit(path)
    }
}

fn delete(path: &str) -> Modification {
    Modification {
        after: None,
        ..edit(path)
    }
}

fn this_repo() -> Workspace {
    parse_metadata(FIXTURE).expect("fixture parses")
}

fn run(workspace: &Workspace, modifications: &[Modification]) -> Evidence {
    attribute(
        observed(0xaa, workspace),
        observed(0xbb, workspace),
        modifications,
    )
}

/// Impacted packages on one side, with their status.
fn impacted(evidence: &Evidence, side: Side) -> BTreeMap<String, Status> {
    evidence
        .impacts
        .iter()
        .filter(|impact| impact.side == side)
        .map(|impact| (impact.package.clone(), impact.status))
        .collect()
}

fn names(map: &BTreeMap<String, Status>) -> Vec<&str> {
    map.keys().map(String::as_str).collect()
}

#[test]
fn fixture_parses_members_targets_and_edges() {
    let workspace = this_repo();
    let members: Vec<&str> = workspace.members.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(
        members,
        [
            "continuum-api",
            "continuum-baseline",
            "continuum-conformance",
            "continuum-git",
            "continuum-kernel",
            "continuum-store"
        ]
    );
    let kernel = workspace.member("continuum-kernel").expect("kernel");
    assert_eq!(kernel.dir, "crates/continuum-kernel");
    assert_eq!(kernel.version, "0.1.0");
    let lib = kernel.targets.iter().find(|t| t.name == "continuum_kernel");
    assert_eq!(
        lib.map(|t| (t.src.as_str(), t.kinds.clone())),
        Some(("crates/continuum-kernel/src/lib.rs", vec!["lib".to_owned()]))
    );
    let sha2 = kernel.dependencies.iter().find(|d| d.name == "sha2");
    assert_eq!(sha2.map(|d| &d.source), Some(&Source::External));

    let edge = |dependent: &str, dependency: &str, kind| Edge {
        dependent: dependent.to_owned(),
        dependency: dependency.to_owned(),
        kind,
        status: Status::Observed,
    };
    let expected = vec![
        edge("continuum-api", "continuum-kernel", DepKind::Normal),
        edge("continuum-api", "continuum-store", DepKind::Normal),
        edge("continuum-conformance", "continuum-api", DepKind::Dev),
        edge("continuum-conformance", "continuum-git", DepKind::Dev),
        edge("continuum-conformance", "continuum-kernel", DepKind::Dev),
        edge("continuum-conformance", "continuum-store", DepKind::Dev),
        edge("continuum-git", "continuum-kernel", DepKind::Normal),
        edge("continuum-store", "continuum-kernel", DepKind::Normal),
    ];
    assert_eq!(workspace.edges(), expected);
}

#[test]
fn kernel_source_edit_reaches_every_reverse_dependency_but_not_baseline() {
    let workspace = this_repo();
    let evidence = run(&workspace, &[edit("crates/continuum-kernel/src/wire.rs")]);
    for side in [Side::Base, Side::Result] {
        let found = impacted(&evidence, side);
        assert_eq!(
            names(&found),
            [
                "continuum-api",
                "continuum-conformance",
                "continuum-git",
                "continuum-kernel",
                "continuum-store"
            ]
        );
        assert!(found.values().all(|status| *status == Status::Inferred));
    }
    let path = &evidence.paths[0];
    assert_eq!(path.class, PathClass::Contained);
    assert_eq!(path.package.as_deref(), Some("continuum-kernel"));
    // Provenance stays attached to the evidence.
    assert_eq!(evidence.base.revision, revision(0xaa));
    assert_eq!(evidence.result.revision, revision(0xbb));
}

#[test]
fn target_roots_and_manifests_are_observed() {
    let workspace = this_repo();
    let evidence = run(
        &workspace,
        &[
            edit("crates/continuum-git/src/lib.rs"),
            edit("crates/continuum-store/Cargo.toml"),
            edit("crates/continuum-baseline/tests/cli.rs"),
        ],
    );
    let classes: Vec<(&[u8], &PathClass, Status)> = evidence
        .paths
        .iter()
        .filter(|p| p.side == Side::Result)
        .map(|p| (p.path.as_bytes(), &p.class, p.status))
        .collect();
    assert_eq!(
        classes,
        [
            (
                &b"crates/continuum-baseline/tests/cli.rs"[..],
                &PathClass::TargetRoot("cli".to_owned()),
                Status::Observed
            ),
            (
                &b"crates/continuum-git/src/lib.rs"[..],
                &PathClass::TargetRoot("continuum_git".to_owned()),
                Status::Observed
            ),
            (
                &b"crates/continuum-store/Cargo.toml"[..],
                &PathClass::Manifest,
                Status::Observed
            ),
        ]
    );
    let found = impacted(&evidence, Side::Result);
    assert_eq!(found.get("continuum-git"), Some(&Status::Observed));
    assert_eq!(found.get("continuum-store"), Some(&Status::Observed));
    assert_eq!(found.get("continuum-baseline"), Some(&Status::Observed));
    // Reached only through reverse dependencies.
    assert_eq!(found.get("continuum-api"), Some(&Status::Inferred));
    assert_eq!(found.get("continuum-kernel"), None);
}

#[test]
fn false_positives_docs_readme_and_baseline_fixture() {
    let workspace = this_repo();
    let evidence = run(
        &workspace,
        &[
            edit("README.md"),
            edit("docs/git-import-v1.md"),
            edit("crates/continuum-baseline/tests/fixtures/mixed.numstat"),
        ],
    );
    let found = impacted(&evidence, Side::Result);
    // Nothing depends on the baseline CLI, and docs belong to no package.
    assert_eq!(names(&found), ["continuum-baseline"]);
    let docs = evidence
        .paths
        .iter()
        .find(|p| p.path.as_bytes() == b"docs/git-import-v1.md")
        .expect("docs path");
    assert_eq!(
        (&docs.class, docs.status, &docs.package),
        (&PathClass::Unowned, Status::Unknown, &None)
    );
}

#[test]
fn dev_dependency_does_not_propagate_further() {
    let workspace = this_repo();
    // conformance dev-depends on api; nothing depends on conformance.
    let evidence = run(&workspace, &[edit("crates/continuum-api/src/log.rs")]);
    let found = impacted(&evidence, Side::Result);
    assert_eq!(names(&found), ["continuum-api", "continuum-conformance"]);
    let conformance = evidence
        .impacts
        .iter()
        .find(|i| i.side == Side::Result && i.package == "continuum-conformance")
        .expect("conformance");
    assert_eq!(
        conformance.reasons,
        [Reason::ReverseDependency {
            dependency: "continuum-api".to_owned(),
            kind: DepKind::Dev,
            edge: Status::Observed,
        }]
    );
}

#[test]
fn workspace_inputs_affect_every_member() {
    let workspace = this_repo();
    for path in [
        "Cargo.lock",
        "Cargo.toml",
        "rust-toolchain.toml",
        ".cargo/config.toml",
    ] {
        let evidence = run(&workspace, &[edit(path)]);
        assert_eq!(evidence.paths[0].class, PathClass::WorkspaceInput, "{path}");
        let found = impacted(&evidence, Side::Result);
        assert_eq!(found.len(), workspace.members.len(), "{path}");
        assert!(found.values().all(|s| *s == Status::Inferred), "{path}");
    }
}

#[test]
fn rename_is_attributed_at_both_paths_on_their_own_sides() {
    let workspace = this_repo();
    let evidence = run(
        &workspace,
        &[
            delete("crates/continuum-store/src/local.rs"),
            add("crates/continuum-git/src/local.rs"),
        ],
    );
    let base = impacted(&evidence, Side::Base);
    assert_eq!(
        names(&base),
        ["continuum-api", "continuum-conformance", "continuum-store"]
    );
    let result = impacted(&evidence, Side::Result);
    assert_eq!(names(&result), ["continuum-conformance", "continuum-git"]);
}

#[test]
fn binary_symlink_gitlink_and_non_utf8_paths_attribute_by_path_only() {
    let workspace = this_repo();
    let evidence = run(
        &workspace,
        &[
            edit_bytes(
                b"crates/continuum-git/tests/fixtures/blob.bin",
                FileMode::Regular,
            ),
            edit_bytes(b"crates/continuum-git/link", FileMode::Symlink),
            edit_bytes(b"crates/continuum-git/vendor/sub", FileMode::Gitlink),
            edit_bytes(b"crates/continuum-git/\xff.rs", FileMode::Executable),
            edit_bytes(b"crates/continuum-gitx/src/lib.rs", FileMode::Regular),
        ],
    );
    for path in evidence.paths.iter().filter(|p| p.side == Side::Result) {
        let expected = if path.path.as_bytes().starts_with(b"crates/continuum-gitx/") {
            (PathClass::Unowned, None)
        } else {
            (PathClass::Contained, Some("continuum-git".to_owned()))
        };
        assert_eq!((path.class.clone(), path.package.clone()), expected);
    }
}

#[test]
fn absent_metadata_makes_every_path_unknown_without_impact() {
    let workspace = this_repo();
    let absent = Snapshot {
        revision: revision(0xaa),
        metadata: Metadata::Absent {
            reason: "no Cargo.toml at the repository root".to_owned(),
            analyzer: None,
        },
    };
    let evidence = attribute(
        absent,
        observed(0xbb, &workspace),
        &[edit("crates/continuum-kernel/src/lib.rs")],
    );
    let base: Vec<_> = evidence
        .paths
        .iter()
        .filter(|p| p.side == Side::Base)
        .collect();
    assert_eq!(base.len(), 1);
    assert_eq!(
        (&base[0].class, base[0].status),
        (&PathClass::NoMetadata, Status::Unknown)
    );
    assert!(impacted(&evidence, Side::Base).is_empty());
    assert!(impacted(&evidence, Side::Result).contains_key("continuum-kernel"));
    assert!(evidence.has_unknown());
}

#[test]
fn has_unknown_flags_unowned_paths_only() {
    let workspace = this_repo();
    assert!(!run(&workspace, &[edit("crates/continuum-git/src/lib.rs")]).has_unknown());
    assert!(run(&workspace, &[edit("docs/x.md")]).has_unknown());
}

#[test]
fn test_target_edits_propagate_like_library_edits() {
    // Deliberate over-approximation: a test-only edit is not told apart from a
    // library edit, so it reaches every reverse dependency.
    let workspace = this_repo();
    let evidence = run(
        &workspace,
        &[edit("crates/continuum-kernel/tests/canonical.rs")],
    );
    assert_eq!(
        evidence.paths[0].class,
        PathClass::TargetRoot("canonical".to_owned())
    );
    assert_eq!(impacted(&evidence, Side::Result).len(), 5);
}

fn package(name: &str, dir: &str, dependencies: Vec<Declared>) -> Package {
    Package {
        name: name.to_owned(),
        version: "0.1.0".to_owned(),
        dir: dir.to_owned(),
        targets: vec![Target {
            name: "build-script-build".to_owned(),
            kinds: vec!["custom-build".to_owned()],
            src: format!("{dir}/build.rs").trim_start_matches('/').to_owned(),
        }],
        features: BTreeMap::new(),
        dependencies,
    }
}

fn on(name: &str, kind: DepKind, optional: bool, platform: Option<&str>) -> Declared {
    Declared {
        name: name.to_owned(),
        req: "*".to_owned(),
        kind,
        optional,
        platform: platform.map(str::to_owned),
        features: Vec::new(),
        default_features: true,
        source: Source::Member(name.to_owned()),
    }
}

#[test]
fn nested_root_package_build_scripts_and_gated_edges() {
    let workspace = Workspace {
        members: vec![
            package("app", "", vec![on("core", DepKind::Normal, true, None)]),
            package("core", "crates/core", vec![]),
            package(
                "plugin",
                "crates/core/plugin",
                vec![
                    on("core", DepKind::Build, false, Some("cfg(windows)")),
                    on("core", DepKind::Build, false, None),
                ],
            ),
        ],
    };
    let edges = workspace.edges();
    assert_eq!(
        edges
            .iter()
            .map(|e| (e.dependent.as_str(), e.status))
            .collect::<Vec<_>>(),
        // The optional edge is a hint; the duplicate build edge keeps the
        // stronger, unconditional declaration.
        [("app", Status::Inferred), ("plugin", Status::Observed)]
    );
    let evidence = run(
        &workspace,
        &[
            edit("crates/core/plugin/build.rs"),
            edit("crates/core/src/x.rs"),
            edit("tools/gen.rs"),
        ],
    );
    let classes: Vec<_> = evidence
        .paths
        .iter()
        .filter(|p| p.side == Side::Result)
        .map(|p| (p.class.clone(), p.package.clone().unwrap_or_default()))
        .collect();
    assert_eq!(
        classes,
        [
            (PathClass::BuildScript, "plugin".to_owned()),
            (PathClass::Contained, "core".to_owned()),
            // The root package owns everything no nested member claims.
            (PathClass::Contained, "app".to_owned()),
        ]
    );
    let found = impacted(&evidence, Side::Result);
    assert_eq!(found.get("plugin"), Some(&Status::Observed));
    assert_eq!(found.get("core"), Some(&Status::Inferred));
    let app = evidence
        .impacts
        .iter()
        .find(|i| i.side == Side::Result && i.package == "app")
        .expect("app");
    assert!(app.reasons.contains(&Reason::ReverseDependency {
        dependency: "core".to_owned(),
        kind: DepKind::Normal,
        edge: Status::Inferred,
    }));
}

#[test]
fn attribution_is_deterministic_under_input_order() {
    let workspace = this_repo();
    let mut modifications = vec![
        edit("crates/continuum-kernel/src/wire.rs"),
        add("docs/new.md"),
        delete("crates/continuum-api/src/log.rs"),
        edit("Cargo.lock"),
    ];
    let forward = run(&workspace, &modifications);
    modifications.reverse();
    assert_eq!(run(&workspace, &modifications), forward);
}

#[test]
fn malformed_metadata_is_rejected() {
    let cases = [
        "not json",
        "[]",
        r#"{"version": 2, "packages": [], "workspace_members": [], "workspace_root": "/r"}"#,
        r#"{"version": 1, "packages": [], "workspace_members": ["x"], "workspace_root": "/r"}"#,
        &FIXTURE.replacen(r#""kind": "dev""#, r#""kind": "weird""#, 1),
        &FIXTURE.replacen(r#""optional": false"#, r#""optional": "no""#, 1),
    ];
    for case in cases {
        assert!(parse_metadata(case).is_err(), "{case:.60}");
    }
}

#[test]
fn path_dependencies_outside_the_repository_are_marked() {
    let json = FIXTURE.replacen(
        r#""path": "/fixture/converge-continuum/crates/continuum-kernel""#,
        r#""path": "/elsewhere/continuum-kernel""#,
        1,
    );
    assert_ne!(json, FIXTURE);
    let workspace = parse_metadata(&json).expect("parses");
    let outside = workspace
        .members
        .iter()
        .flat_map(|p| &p.dependencies)
        .filter(|d| d.source == Source::OutsideRepository)
        .count();
    assert_eq!(outside, 1);
}

#[test]
fn a_shared_target_source_impacts_every_member_using_it() {
    let mut a = package("a", "a", vec![]);
    a.targets.push(Target {
        name: "shared".to_owned(),
        kinds: vec!["bin".to_owned()],
        src: "b/src/lib.rs".to_owned(),
    });
    let mut b = package("b", "b", vec![]);
    b.targets.push(Target {
        name: "b".to_owned(),
        kinds: vec!["lib".to_owned()],
        src: "b/src/lib.rs".to_owned(),
    });
    let c = package("c", "c", vec![on("b", DepKind::Normal, false, None)]);
    let workspace = Workspace {
        members: vec![a, b, c],
    };
    let evidence = run(&workspace, &[edit("b/src/lib.rs"), edit("b/src/util.rs")]);
    let classes: Vec<_> = evidence
        .paths
        .iter()
        .filter(|p| p.side == Side::Result)
        .map(|p| {
            (
                p.path.as_bytes(),
                p.class.clone(),
                p.package.clone().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        classes,
        [
            (
                &b"b/src/lib.rs"[..],
                PathClass::TargetRoot("shared".to_owned()),
                "a".to_owned()
            ),
            (
                &b"b/src/lib.rs"[..],
                PathClass::TargetRoot("b".to_owned()),
                "b".to_owned()
            ),
            (&b"b/src/util.rs"[..], PathClass::Contained, "b".to_owned()),
        ]
    );
    let found = impacted(&evidence, Side::Result);
    assert_eq!(names(&found), ["a", "b", "c"]);
}
