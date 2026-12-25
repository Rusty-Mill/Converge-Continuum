//! Planning over hand-built workspaces, attributed by `continuum-deps`.
use continuum_affected::{
    ChecksError, Fallback, Inert, Plan, Selection, Template, Why, checks, plan, plan_ignoring,
};
use continuum_deps::{
    Analyzer, Declared, DepKind, Metadata, Package, Side, Snapshot, Source, Status, Target,
    Workspace, attribute,
};
use continuum_kernel::{FileMode, FileState, GitObjectId, GitPath, Modification};
use continuum_validation::Scope;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

fn revision(byte: u8) -> GitObjectId {
    GitObjectId::Sha1([byte; 20])
}

fn observed(byte: u8, workspace: &Workspace) -> Snapshot {
    Snapshot {
        revision: revision(byte),
        metadata: Metadata::Observed {
            analyzer: Analyzer {
                tool: "cargo".into(),
                version: "cargo 1.99.1".into(),
                args: vec!["metadata".into()],
            },
            workspace: workspace.clone(),
        },
    }
}

fn absent(byte: u8) -> Snapshot {
    Snapshot {
        revision: revision(byte),
        metadata: Metadata::Absent {
            reason: "no Cargo.toml".into(),
            analyzer: None,
        },
    }
}

fn target(name: &str, kind: &str, src: &str) -> Target {
    Target {
        name: name.into(),
        kinds: vec![kind.into()],
        src: src.into(),
    }
}

fn dep(name: &str, kind: DepKind) -> Declared {
    Declared {
        name: name.into(),
        req: "*".into(),
        kind,
        optional: false,
        platform: None,
        features: Vec::new(),
        default_features: true,
        source: Source::Member(name.into()),
    }
}

fn package(name: &str, extra: &[Target], deps: Vec<Declared>) -> Package {
    let mut targets = vec![target(name, "lib", &format!("{name}/src/lib.rs"))];
    targets.extend_from_slice(extra);
    targets.sort_by(|a, b| (&a.src, &a.name).cmp(&(&b.src, &b.name)));
    Package {
        name: name.into(),
        version: "0.1.0".into(),
        dir: name.into(),
        targets,
        features: BTreeMap::new(),
        dependencies: deps,
    }
}

/// kernel <- api <- cli; kit <-(dev) tool <- app; codegen (build script) <- user.
fn workspace() -> Workspace {
    let mut members = vec![
        package("kernel", &[], vec![]),
        package("api", &[], vec![dep("kernel", DepKind::Normal)]),
        package(
            "cli",
            &[target("cli", "bin", "cli/src/main.rs")],
            vec![dep("api", DepKind::Normal)],
        ),
        package("kit", &[], vec![]),
        package("tool", &[], vec![dep("kit", DepKind::Dev)]),
        package("app", &[], vec![dep("tool", DepKind::Normal)]),
        package(
            "codegen",
            &[target(
                "build-script-build",
                "custom-build",
                "codegen/build.rs",
            )],
            vec![],
        ),
        package("user", &[], vec![dep("codegen", DepKind::Normal)]),
    ];
    members.sort_by(|a, b| a.name.cmp(&b.name));
    Workspace { members }
}

fn edit(path: &str) -> Modification {
    let state = |byte| {
        Some(FileState {
            mode: FileMode::Regular,
            object: GitObjectId::Sha1([byte; 20]),
        })
    };
    Modification {
        path: GitPath::new(path.as_bytes().to_vec()).expect("path"),
        before: state(1),
        after: state(2),
    }
}

fn planned(paths: &[&str]) -> Plan {
    let w = workspace();
    let mods: Vec<_> = paths.iter().map(|p| edit(p)).collect();
    plan(&attribute(observed(0xaa, &w), observed(0xbb, &w), &mods))
}

fn affected(plan: &Plan) -> BTreeMap<String, BTreeSet<Why>> {
    match plan.selection() {
        Selection::Affected(chosen) => chosen.clone(),
        Selection::Full(why) => panic!("expected affected, got full: {why:?}"),
    }
}

fn fallback(plan: &Plan) -> Fallback {
    match plan.selection() {
        Selection::Full(why) => why.clone(),
        Selection::Affected(chosen) => panic!("expected full, got {chosen:?}"),
    }
}

fn names(plan: &Plan) -> Vec<&str> {
    plan.selected()
}

fn path(text: &str) -> GitPath {
    GitPath::new(text.as_bytes().to_vec()).expect("path")
}

#[test]
fn interface_change_selects_reverse_dependencies_and_build_scripts() {
    let plan = planned(&["kernel/src/lib.rs"]);
    assert_eq!(names(&plan), ["api", "cli", "codegen", "kernel", "user"]);
    let chosen = affected(&plan);
    assert!(chosen["kernel"].contains(&Why::Impacted(Side::Result, Status::Observed)));
    assert!(chosen["cli"].contains(&Why::Impacted(Side::Result, Status::Inferred)));
    assert_eq!(chosen["codegen"], BTreeSet::from([Why::BuildScript]));
    assert_eq!(
        chosen["user"],
        BTreeSet::from([Why::BuildScriptDependent("codegen".into())])
    );
    assert_eq!(plan.base(), &revision(0xaa));
    assert_eq!(plan.result(), &revision(0xbb));
    assert_eq!(plan.members().len(), 8);
}

#[test]
fn dev_edges_reach_only_the_dependent() {
    let plan = planned(&["kit/src/lib.rs"]);
    assert_eq!(names(&plan), ["codegen", "kit", "tool", "user"]);
}

#[test]
fn manifest_feature_and_target_edits_select_the_member_and_dependents() {
    assert_eq!(
        names(&planned(&["api/Cargo.toml"])),
        ["api", "cli", "codegen", "user"]
    );
    assert_eq!(
        names(&planned(&["cli/src/main.rs"])),
        ["cli", "codegen", "user"]
    );
    assert_eq!(
        names(&planned(&["tool/tests/it.rs", "tool/README.md"])),
        ["app", "codegen", "tool", "user"],
        "contained files over-approximate to their member"
    );
}

#[test]
fn build_script_edits_select_the_member_and_dependents() {
    let plan = planned(&["codegen/build.rs"]);
    assert_eq!(names(&plan), ["codegen", "user"]);
    assert!(affected(&plan)["codegen"].contains(&Why::Impacted(Side::Result, Status::Observed)));
}

#[test]
fn workspace_inputs_fall_back_to_full() {
    for input in [
        "Cargo.lock",
        "Cargo.toml",
        "rust-toolchain.toml",
        ".cargo/config.toml",
    ] {
        let plan = planned(&["kernel/src/lib.rs", input]);
        assert!(matches!(fallback(&plan), Fallback::WorkspaceInput(_, p) if p == path(input)));
        assert_eq!(plan.selected().len(), 8, "{input}: every member");
        assert_eq!(plan.scope(), Scope::Full);
    }
}

#[test]
fn unknown_paths_fall_back_to_full() {
    let plan = planned(&["kernel/src/lib.rs", "docs/guide.md"]);
    assert_eq!(
        fallback(&plan),
        Fallback::Unknown(Side::Base, path("docs/guide.md"))
    );
}

fn ignoring(folders: &[&str], paths: &[&str]) -> Plan {
    let w = workspace();
    let mods: Vec<_> = paths.iter().map(|p| edit(p)).collect();
    let evidence = attribute(observed(0xaa, &w), observed(0xbb, &w), &mods);
    plan_ignoring(
        &evidence,
        &Inert::new(folders.iter().copied()).expect("folders"),
    )
}

#[test]
fn declared_notes_do_not_widen_a_change() {
    let with = ignoring(&["changes"], &["api/src/lib.rs", "changes/a.md"]);
    let without = planned(&["api/src/lib.rs"]);
    assert_eq!(affected(&with), affected(&without));
    assert_eq!(with.ignored(), ["changes"]);
    assert!(without.ignored().is_empty());
    assert_ne!(with.scope(), without.scope(), "evidence is not shared");
    let unused = ignoring(&["changes"], &["api/src/lib.rs"]);
    assert_eq!(unused, without, "a declaration nothing relied on");
    assert!(with.widen(Fallback::Periodic).ignored().is_empty());
    let undeclared = planned(&["api/src/lib.rs", "changes/a.md"]);
    assert!(matches!(fallback(&undeclared), Fallback::Unknown(..)));
}

#[test]
fn only_markdown_directly_in_a_declared_folder_is_left_out() {
    for other in [
        "changes/a.rs",
        "changes/deep/a.md",
        "changes.md",
        "changes2/a.md",
        "docs/changes/a.md",
        "Changes/a.md",
        "changes",
        "README.md",
    ] {
        let plan = ignoring(&["changes"], &["api/src/lib.rs", "changes/a.md", other]);
        let Fallback::Unknown(_, path) = fallback(&plan) else {
            panic!("{other}: {:?}", plan.selection());
        };
        assert_eq!(path.as_bytes(), other.as_bytes());
    }
}

#[test]
fn a_declaration_never_hides_what_a_member_or_the_workspace_uses() {
    let owned = ignoring(&["api"], &["api/notes.md"]);
    assert_eq!(owned, planned(&["api/notes.md"]));
    assert!(names(&owned).contains(&"cli"));
    let input = ignoring(&["changes"], &["Cargo.lock", "changes/a.md"]);
    assert!(matches!(fallback(&input), Fallback::WorkspaceInput(..)));

    let evidence = attribute(
        absent(0xaa),
        observed(0xbb, &workspace()),
        &[edit("changes/a.md")],
    );
    let inert = Inert::new(["changes"]).expect("folder");
    let plan = plan_ignoring(&evidence, &inert);
    assert_eq!(fallback(&plan), Fallback::NoMetadata(Side::Base));

    // A target whose source is in the folder is that member's.
    let mut w = workspace();
    let api = w.members.iter_mut().find(|p| p.name == "api").expect("api");
    api.targets.push(target("odd", "test", "changes/odd.md"));
    let mods = [edit("changes/odd.md")];
    let evidence = attribute(observed(0xaa, &w), observed(0xbb, &w), &mods);
    assert!(names(&plan_ignoring(&evidence, &inert)).contains(&"api"));
    // Its folder is then no folder of notes.
    let mods = [edit("tool/src/lib.rs"), edit("changes/a.md")];
    let evidence = attribute(observed(0xaa, &w), observed(0xbb, &w), &mods);
    let plan = plan_ignoring(&evidence, &inert);
    assert!(matches!(fallback(&plan), Fallback::Unknown(..)));
}

#[test]
fn notes_alone_are_validated_in_full() {
    let plan = ignoring(&["changes"], &["changes/a.md", "changes/b.md"]);
    assert_eq!(fallback(&plan), Fallback::NoChange);
    assert!(plan.ignored().is_empty());
}

#[test]
fn only_plain_folders_can_be_declared() {
    for bad in [
        "", ".", "/", "/changes", "changes/", "a//b", "../a", "a/./b", "a\\b",
    ] {
        assert!(Inert::new([bad]).is_err(), "{bad:?}");
    }
    assert!(Inert::new(["a/b", "changes"]).is_ok());
}

#[test]
fn missing_metadata_falls_back_to_full() {
    let w = workspace();
    let mods = [edit("kernel/src/lib.rs")];
    let no_result = plan(&attribute(observed(0xaa, &w), absent(0xbb), &mods));
    assert_eq!(fallback(&no_result), Fallback::NoMetadata(Side::Result));
    assert!(no_result.members().is_empty());
    let no_base = plan(&attribute(absent(0xaa), observed(0xbb, &w), &mods));
    assert_eq!(fallback(&no_base), Fallback::NoMetadata(Side::Base));
    assert_eq!(no_base.selected().len(), 8);
}

#[test]
fn missing_result_metadata_is_refused_not_expanded_into_no_checks() {
    let w = workspace();
    let mods = [edit("kernel/src/lib.rs")];
    let template =
        [Template::new("check", &["cargo", "check"], Duration::from_secs(60)).expect("template")];
    let no_result = plan(&attribute(observed(0xaa, &w), absent(0xbb), &mods));
    assert!(matches!(
        checks(&no_result, &template),
        Err(ChecksError::ResultMetadataUnavailable)
    ));
    let periodic = no_result.widen(Fallback::Periodic);
    assert!(matches!(
        checks(&periodic, &template),
        Err(ChecksError::ResultMetadataUnavailable)
    ));
    // Absent base metadata with a known result roster keeps the full run.
    let no_base = plan(&attribute(absent(0xaa), observed(0xbb, &w), &mods));
    let full = checks(&no_base, &template).expect("result roster known");
    assert_eq!(full.len(), 8);
    assert!(full.iter().any(|c| c.name() == "check:kernel"));
}

#[test]
fn member_changes_fall_back_to_full() {
    let before = workspace();
    let mut after = before.clone();
    after.members.push(package("zeta", &[], vec![]));
    let mods = [edit("zeta/src/lib.rs")];
    let plan = plan(&attribute(observed(1, &before), observed(2, &after), &mods));
    assert_eq!(fallback(&plan), Fallback::MembersChanged);
    assert_eq!(plan.selected().len(), 9);

    let mut moved = before.clone();
    moved.members[0].dir = "crates/app".into();
    let plan = continuum_affected::plan(&attribute(observed(1, &before), observed(2, &moved), &[]));
    assert_eq!(fallback(&plan), Fallback::MembersChanged);
}

#[test]
fn an_empty_change_is_never_validated_by_nothing() {
    assert_eq!(fallback(&planned(&[])), Fallback::NoChange);
}

#[test]
fn without_build_scripts_only_impacted_members_are_selected() {
    let mut w = workspace();
    w.members
        .retain(|p| p.name != "codegen" && p.name != "user");
    let plan = plan(&attribute(
        observed(1, &w),
        observed(2, &w),
        &[edit("tool/src/lib.rs")],
    ));
    assert_eq!(names(&plan), ["app", "tool"]);
}

#[test]
fn unanalyzed_path_dependencies_select_their_consumers_for_every_change() {
    let mut w = workspace();
    w.members
        .retain(|p| p.name != "codegen" && p.name != "user");
    let vendored = |source| Declared {
        source,
        ..dep("gen", DepKind::Build)
    };
    let api = w.members.iter_mut().find(|p| p.name == "api").expect("api");
    api.dependencies
        .push(vendored(Source::Path("vendor/gen".into())));
    let mods = [edit("tool/data.txt")];
    let plan = plan(&attribute(observed(1, &w), observed(2, &w), &mods));
    assert_eq!(names(&plan), ["api", "app", "cli", "tool"]);
    let chosen = affected(&plan);
    assert_eq!(
        chosen["api"],
        BTreeSet::from([Why::UnanalyzedPath(Some("vendor/gen".into()))])
    );
    assert_eq!(
        chosen["cli"],
        BTreeSet::from([Why::UnanalyzedPathDependent("api".into())])
    );

    let kit = w.members.iter_mut().find(|p| p.name == "kit").expect("kit");
    kit.dependencies.push(vendored(Source::OutsideRepository));
    let plan = continuum_affected::plan(&attribute(observed(1, &w), observed(2, &w), &mods));
    assert_eq!(
        affected(&plan)["kit"],
        BTreeSet::from([Why::UnanalyzedPath(None)])
    );
    assert!(affected(&plan)["tool"].contains(&Why::UnanalyzedPathDependent("kit".into())));
}

#[test]
fn digest_binds_revisions_and_selection_and_scope_follows_it() {
    let a = planned(&["kernel/src/lib.rs"]);
    assert_eq!(a.digest(), planned(&["kernel/src/lib.rs"]).digest());
    assert_eq!(
        a.digest(),
        planned(&["kernel/src/lib.rs", "kernel/src/lib.rs"]).digest()
    );
    let b = planned(&["kit/src/lib.rs"]);
    assert_ne!(a.digest(), b.digest());
    assert_eq!(a.scope(), Scope::Affected { plan: a.digest() });
    assert_ne!(a.scope(), b.scope());

    let w = workspace();
    let elsewhere = plan(&attribute(
        observed(0xaa, &w),
        observed(0xcc, &w),
        &[edit("kernel/src/lib.rs")],
    ));
    assert_eq!(elsewhere.selected(), a.selected());
    assert_ne!(elsewhere.digest(), a.digest(), "result revision is bound");

    let periodic = a.clone().widen(Fallback::Periodic);
    assert_eq!(fallback(&periodic), Fallback::Periodic);
    assert_eq!(periodic.scope(), Scope::Full);
    assert_eq!(periodic.selected().len(), 8);
    assert_ne!(periodic.digest(), a.digest());
}

#[test]
fn checks_are_one_per_member_and_template_and_a_subset_of_full() {
    let templates = [
        Template::new(
            "check",
            &["cargo", "check", "--locked"],
            Duration::from_secs(60),
        )
        .expect("template"),
        Template::new(
            "features",
            &["cargo", "check", "--locked", "--all-features"],
            Duration::from_secs(60),
        )
        .expect("template"),
    ];
    let plan = planned(&["codegen/build.rs"]);
    let affected = checks(&plan, &templates).expect("checks");
    let named: Vec<_> = affected.iter().map(|c| c.name()).collect();
    assert_eq!(
        named,
        [
            "check:codegen",
            "features:codegen",
            "check:user",
            "features:user"
        ]
    );
    assert_eq!(
        affected[1].argv(),
        [
            "cargo",
            "check",
            "--locked",
            "--all-features",
            "-p",
            "codegen"
        ]
    );
    let full = checks(&plan.clone().widen(Fallback::Periodic), &templates).expect("checks");
    assert_eq!(full.len(), 16);
    assert!(affected.iter().all(|c| full.contains(c)));
    assert!(Template::new("x", &[], Duration::from_secs(1)).is_err());
    assert!(Template::new("x", &["cargo"], Duration::ZERO).is_err());
}
