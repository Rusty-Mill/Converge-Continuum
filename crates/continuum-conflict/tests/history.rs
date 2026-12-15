//! Real-diff corpus: concurrent PR branches of this repository, each taken at its
//! first push before any sync with main, with real `cargo metadata` output for
//! every base and result revision (`tests/fixtures`).
mod support;

use continuum_conflict::*;
use continuum_deps::{Analyzer, Metadata, Snapshot, parse_metadata};
use continuum_kernel::*;
use std::collections::{BTreeMap, BTreeSet};
use support::*;

const REPO: &str = "repo:converge-continuum";
const HISTORY: &str = include_str!("fixtures/history.tsv");
const OBJECTS: &str = include_str!("fixtures/objects.txt");

fn metadata(short: &str) -> &'static str {
    match short {
        "dfefa90" => include_str!("fixtures/metadata-dfefa90.json"),
        "0ad809b" => include_str!("fixtures/metadata-0ad809b.json"),
        "fd226b4" => include_str!("fixtures/metadata-fd226b4.json"),
        "4f052d2" => include_str!("fixtures/metadata-4f052d2.json"),
        "f7b5a9b" => include_str!("fixtures/metadata-f7b5a9b.json"),
        "1f1ef37" => include_str!("fixtures/metadata-1f1ef37.json"),
        "357c353" => include_str!("fixtures/metadata-357c353.json"),
        "7433746" => include_str!("fixtures/metadata-7433746.json"),
        "dc3ad15" => include_str!("fixtures/metadata-dc3ad15.json"),
        "66575ba" => include_str!("fixtures/metadata-66575ba.json"),
        "bb6cb1c" => include_str!("fixtures/metadata-bb6cb1c.json"),
        "7667e0a" => include_str!("fixtures/metadata-7667e0a.json"),
        other => panic!("no metadata fixture for {other}"),
    }
}

fn sha1(hex: &str) -> GitObjectId {
    GitObjectId::from_hex(1, hex).expect("sha1 hex")
}

fn state(text: &str) -> Option<FileState> {
    let (mode, blob) = text.split_once(':')?;
    let mode = match mode {
        "100644" => FileMode::Regular,
        "100755" => FileMode::Executable,
        "120000" => FileMode::Symlink,
        "160000" => FileMode::Gitlink,
        other => panic!("mode {other}"),
    };
    Some(FileState {
        mode,
        object: sha1(blob),
    })
}

fn snapshot(commit: &str) -> Snapshot {
    Snapshot {
        revision: sha1(commit),
        metadata: Metadata::Observed {
            analyzer: Analyzer {
                tool: "cargo".into(),
                version: "cargo 1.99.1 (5f94df478 2026-08-27)".into(),
                args: [
                    "metadata",
                    "--format-version",
                    "1",
                    "--no-deps",
                    "--offline",
                    "--manifest-path",
                    "Cargo.toml",
                ]
                .map(String::from)
                .to_vec(),
            },
            workspace: parse_metadata(metadata(&commit[..7])).expect("real metadata"),
        },
    }
}

struct Real {
    change: PublishedChange,
    snapshots: Snapshots,
    base: String,
}

/// Every change of one pair, published from its exact Git transitions.
fn pair(name: &str) -> (Real, Real) {
    let mut rows: BTreeMap<&str, Vec<Vec<&str>>> = BTreeMap::new();
    for line in HISTORY.lines().filter(|l| !l.starts_with('#')) {
        let cols: Vec<&str> = line.split('\t').collect();
        assert_eq!(cols.len(), 8, "row: {line}");
        if cols[0] == name {
            rows.entry(cols[1]).or_default().push(cols);
        }
    }
    let mut changes = rows.into_values().map(|rows| {
        let first = &rows[0];
        let modifications: Vec<Modification> = rows
            .iter()
            .map(|r| Modification {
                path: GitPath::new(r[5].as_bytes().to_vec()).expect("path"),
                before: state(r[6]),
                after: state(r[7]),
            })
            .collect();
        let change = publish(
            REPO,
            (sha1(first[2]), sha1(first[3])),
            modifications,
            vec![],
            "agent:history",
        );
        let snapshots = Snapshots {
            base: snapshot(first[2]),
            result: snapshot(first[4]),
        };
        Real {
            change,
            snapshots,
            base: first[2].to_owned(),
        }
    });
    let pair = (
        changes.next().expect("first"),
        changes.next().expect("second"),
    );
    assert!(changes.next().is_none());
    assert_eq!(pair.0.base, pair.1.base, "concurrent on one base");
    pair
}

/// The pair, and how many of its two changes have an evidence gap.
fn assessed(name: &str) -> (Pair, usize) {
    let (x, y) = pair(name);
    let store = Memory::with(&[&x.change, &y.change]);
    let snapshots = [
        (x.change.id().clone(), x.snapshots.clone()),
        (y.change.id().clone(), y.snapshots.clone()),
    ]
    .into();
    let roots = [x.change.id().clone(), y.change.id().clone()];
    let mut git = MemoryGit::load(OBJECTS);
    let assessment = assess(
        &store,
        &mut git,
        &target(REPO, sha1(&x.base)),
        &roots,
        &snapshots,
    )
    .expect("assess");
    let Outcome::Resolved {
        mut pairs,
        participants,
        ..
    } = assessment.outcome().clone()
    else {
        panic!("resolved");
    };
    assert_eq!(pairs.len(), 1);
    assert!(participants.iter().all(|p| p.gap != Some(Gap::NoEvidence)));
    let gaps = participants.iter().filter(|p| p.gap.is_some()).count();
    (pairs.remove(0), gaps)
}

fn overlaps(pair: &Pair) -> BTreeSet<String> {
    pair.findings
        .iter()
        .filter_map(|f| match f {
            Finding::OverlappingPath { path, identical } => {
                assert!(!identical);
                Some(String::from_utf8_lossy(path.as_bytes()).into_owned())
            }
            _ => None,
        })
        .collect()
}

fn shared(pair: &Pair) -> BTreeSet<String> {
    pair.findings
        .iter()
        .filter_map(|f| match f {
            Finding::SharedComponent { package, .. } => Some(package.clone()),
            _ => None,
        })
        .collect()
}

fn kinds(list: &[Kind]) -> BTreeSet<Kind> {
    list.iter().copied().collect()
}

fn names(list: &[&str]) -> BTreeSet<String> {
    list.iter().map(|s| s.to_string()).collect()
}

/// #4 (continuum-store) and #5 (continuum-git) both added a workspace member
/// against dfefa90: the real members-line conflict the second merge rebased.
#[test]
fn store_and_git_crates_conflict_on_workspace_files() {
    let (pair, _) = assessed("4-5");
    assert_eq!(overlaps(&pair), names(&["Cargo.lock", "Cargo.toml"]));
    // Root manifests are workspace inputs, so every member at either revision is shared.
    assert!(shared(&pair).is_superset(&names(&["continuum-baseline", "continuum-kernel"])));
    // Each added a doc outside every member: unattributed, so also Unknown.
    assert_eq!(
        pair.kinds,
        kinds(&[Kind::Structural, Kind::SemanticRisk, Kind::Unknown])
    );
}

/// #6 (Change API) and #7 (kernel lineage) touched disjoint paths, but the new API
/// crate depends on the kernel #7 changed. Evidence is per change, so #7's result
/// has no API crate to reach; the kernel is shared through #6's root manifest
/// edits instead. Disjoint paths do not rule out the risk either way.
#[test]
fn api_and_kernel_lineage_are_disjoint_but_share_components() {
    let (pair, _) = assessed("6-7");
    assert!(overlaps(&pair).is_empty(), "disjoint paths");
    assert!(shared(&pair).contains("continuum-kernel"));
    assert!(
        !shared(&pair).contains("continuum-api"),
        "absent at #7's revisions"
    );
    assert_eq!(pair.kinds, kinds(&[Kind::SemanticRisk, Kind::Unknown]));
}

/// #8 (conformance suite) and #9 (durable helpers moved into the store) touched
/// disjoint paths; the suite dev-depends on the store and API it exercises.
#[test]
fn conformance_and_durable_refactor_share_the_tested_crates() {
    let (pair, _) = assessed("8-9");
    assert!(overlaps(&pair).is_empty(), "disjoint paths");
    assert!(shared(&pair).is_superset(&names(&["continuum-api", "continuum-store"])));
    assert!(pair.kinds.contains(&Kind::SemanticRisk));
    assert!(!pair.kinds.contains(&Kind::Independent));
}

/// #11 (Git env hardening) and #12 (closure crate) were concurrent on 66575ba.
/// #12's root manifest edits reach every member, including continuum-git.
#[test]
fn git_hardening_and_closure_crate_are_flagged_through_workspace_inputs() {
    let (pair, gaps) = assessed("11-12");
    assert!(overlaps(&pair).is_empty(), "disjoint paths");
    assert!(shared(&pair).contains("continuum-git"));
    assert_eq!(gaps, 1, "only #12 adds a doc");
    assert_eq!(pair.kinds, kinds(&[Kind::SemanticRisk, Kind::Unknown]));
}

/// Without evidence the same real pairs keep their structural findings and
/// become Unknown, never Independent.
#[test]
fn without_evidence_real_pairs_are_never_independent() {
    for name in ["4-5", "6-7", "8-9", "11-12"] {
        let (x, y) = pair(name);
        let store = Memory::with(&[&x.change, &y.change]);
        let roots = [x.change.id().clone(), y.change.id().clone()];
        let mut git = MemoryGit::default();
        let assessment = assess(
            &store,
            &mut git,
            &target(REPO, sha1(&x.base)),
            &roots,
            &BTreeMap::new(),
        )
        .expect("assess");
        let kinds = assessment.kinds();
        assert!(kinds.contains(&Kind::Unknown), "{name}");
        assert!(!kinds.contains(&Kind::Independent), "{name}");
        assert_eq!(kinds.contains(&Kind::Structural), name == "4-5", "{name}");
    }
}

/// Snapshots pinned to the other PR's real result commit are rejected: the
/// commit's tree is not this change's exact result.
#[test]
fn stale_result_snapshot_is_rejected_against_real_git() {
    let (x, y) = pair("4-5");
    let store = Memory::with(&[&x.change, &y.change]);
    let swapped = Snapshots {
        base: x.snapshots.base.clone(),
        result: y.snapshots.result.clone(),
    };
    let snapshots = [(x.change.id().clone(), swapped)].into();
    let mut git = MemoryGit::load(OBJECTS);
    let roots = [x.change.id().clone(), y.change.id().clone()];
    match assess(
        &store,
        &mut git,
        &target(REPO, sha1(&x.base)),
        &roots,
        &snapshots,
    ) {
        Err(AssessError::EvidenceMismatch(id)) => assert_eq!(&id, x.change.id()),
        other => panic!("expected EvidenceMismatch, got {other:?}"),
    }
}
