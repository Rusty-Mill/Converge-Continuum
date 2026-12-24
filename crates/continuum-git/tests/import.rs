mod support;

use continuum_git::{
    Error, GitCli, ObjectFormat, ObjectKind, ObjectReader, diff_trees, hex, import_commit,
    read_file, reconstruct_tree, verify_result_tree,
};
use continuum_kernel::{FileMode, FileState, GitObjectId, GitPath, Modification};
use std::collections::BTreeSet;
use support::{Repo, leaf};

type Transition = (Vec<u8>, Option<(String, String)>, Option<(String, String)>);

const REPO_KEY: &str = "repo:rusty-mill-fixture";

fn mode_text(mode: FileMode) -> &'static str {
    match mode {
        FileMode::Regular => "100644",
        FileMode::Executable => "100755",
        FileMode::Symlink => "120000",
        FileMode::Gitlink => "160000",
    }
}

fn state_text(state: &Option<FileState>) -> Option<(String, String)> {
    state
        .as_ref()
        .map(|s| (mode_text(s.mode).to_owned(), hex(&s.object)))
}

fn ours(modifications: &[Modification]) -> BTreeSet<Transition> {
    modifications
        .iter()
        .map(|m| {
            (
                m.path.as_bytes().to_vec(),
                state_text(&m.before),
                state_text(&m.after),
            )
        })
        .collect()
}

/// Independent oracle: Git's own recursive raw diff, rename detection off.
fn gits(repo: &Repo, base: &str, result: &str) -> BTreeSet<Transition> {
    let args = [
        "diff-tree",
        "-r",
        "-z",
        "--raw",
        "--no-renames",
        base,
        result,
    ];
    let raw = repo.git_bytes(&args, b"");
    let fields: Vec<&[u8]> = raw.split(|b| *b == 0).filter(|f| !f.is_empty()).collect();
    let mut out = BTreeSet::new();
    for pair in fields.chunks(2) {
        let meta = String::from_utf8(pair[0].to_vec()).expect("raw diff metadata");
        let meta: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
        let side = |mode: &str, object: &str| {
            (mode != "000000").then(|| (mode.to_owned(), object.to_owned()))
        };
        out.insert((
            pair[1].to_vec(),
            side(meta[0], meta[2]),
            side(meta[1], meta[3]),
        ));
    }
    out
}

fn oid(repo: &GitCli, text: &str) -> GitObjectId {
    GitObjectId::from_hex(repo.format() as u8, text).expect("object id")
}

struct Scenario {
    repo: Repo,
    base_commit: String,
    base_tree: String,
    commit: String,
    tree: String,
}

/// A representative crate edit plus every edge case the model must keep exact.
fn scenario(format: &str) -> Scenario {
    let repo = Repo::new(format);
    let lib = repo.blob(b"pub fn mill() -> u32 { 1 }\n");
    let lib2 = repo.blob(b"pub fn mill() -> u32 { 2 }\r\n");
    let binary = repo.blob(&[0x00, 0xff, 0x0a, 0x0d, 0x80, 0x00]);
    let binary2 = repo.blob(&[0x89, b'P', b'N', b'G', 0x00, 0x01]);
    let script = repo.blob(b"#!/bin/sh\necho mill\n");
    let target = repo.blob(b"crates/mill/src/lib.rs");
    let target2 = repo.blob(b"../outside");
    let doc = repo.blob(b"docs\n");
    let empty = repo.blob(b"");
    let hex_len = if format == "sha1" { 40 } else { 64 };
    let (sub1, sub2) = ("1".repeat(hex_len), "2".repeat(hex_len));
    let base = [
        leaf("100644", &lib, b"crates/mill/src/lib.rs"),
        leaf("100644", &doc, b"crates/mill/README"),
        leaf("100644", &doc, b"crates/mill/readme"),
        leaf("100644", &binary, b"assets/logo.bin"),
        leaf("100755", &script, b"tools/run.sh"),
        leaf("120000", &target, b"link"),
        leaf("120000", &target, b"link-becomes-file"),
        leaf("160000", &sub1, b"vendor/sub"),
        leaf("100644", &doc, b"docs"),
        leaf("100644", &doc, b"gone/a"),
        leaf("100644", &doc, b"gone/deep/b"),
        leaf("100644", &doc, b"old-name.txt"),
        leaf("100644", &empty, b"dir-becomes-file/x"),
        leaf("100644", &doc, "caf\u{e9}".as_bytes()),
        leaf("100644", &doc, b"a.b"),
        leaf("100644", &doc, b"a0"),
        leaf("100644", &doc, b"a/inner"),
    ];
    let result = [
        leaf("100644", &lib2, b"crates/mill/src/lib.rs"),
        leaf("100644", &doc, b"crates/mill/README"),
        leaf("100644", &doc, b"crates/mill/readme"),
        leaf("100644", &lib, b"crates/new/src/lib.rs"),
        leaf("100644", &binary2, b"assets/logo.bin"),
        leaf("100644", &script, b"tools/run.sh"),
        leaf("120000", &target2, b"link"),
        leaf("100644", &target, b"was-link"),
        leaf("100644", &target, b"link-becomes-file"),
        leaf("160000", &sub2, b"vendor/sub"),
        leaf("100644", &doc, b"docs/index.md"),
        leaf("100644", &doc, b"new-name.txt"),
        leaf("100644", &empty, b"dir-becomes-file"),
        leaf("100644", &doc, "caf\u{e9}".as_bytes()),
        leaf("100644", &doc, "cafe\u{301}".as_bytes()),
        leaf("100644", &doc, b"a.b"),
        leaf("100644", &doc, b"a0"),
        leaf("100644", &lib, b"a/inner"),
        leaf("100644", &binary, b"odd/back\\slash"),
        leaf("100644", &binary, b"odd/new\nline\ttab:colon"),
        leaf("100644", &binary, b"odd/\xff\xfe-not-utf8"),
        leaf("100644", &empty, b"odd/ .leading space"),
    ];
    let base_tree = repo.tree(&base);
    let tree = repo.tree(&result);
    let root = repo.commit(&base_tree, &[], "base");
    let base_commit = repo.commit(&base_tree, &[&root], "base 2");
    let commit = repo.commit(&tree, &[&base_commit], "edit mill");
    Scenario {
        repo,
        base_commit,
        base_tree,
        commit,
        tree,
    }
}

fn round_trip(format: &str) -> String {
    let s = scenario(format);
    let before = s.repo.snapshot();
    let mut git = GitCli::open(s.repo.path()).expect("open");
    let commit = oid(&git, &s.commit);
    let imported =
        import_commit(&mut git, REPO_KEY, &commit, &["mill:#897".into()]).expect("import");

    assert_eq!(
        ours(&imported.change.modifications),
        gits(&s.repo, &s.base_tree, &s.tree)
    );
    assert_eq!(imported.change.modifications.len(), 22);
    assert_eq!(imported.change.base.revision, oid(&git, &s.base_commit));
    assert_eq!(imported.change.base.tree, oid(&git, &s.base_tree));
    assert_eq!(imported.source.result_tree, oid(&git, &s.tree));
    assert_eq!(imported.source.parents, vec![oid(&git, &s.base_commit)]);
    assert_eq!(
        imported.change.provenance.actor,
        "Ada Agent <ada@example.invalid>"
    );
    assert_eq!(imported.change.provenance.work_items, ["mill:#897"]);
    assert_eq!(
        imported.source.author,
        b"Ada Agent <ada@example.invalid> 1700000000 +0000"
    );
    assert_eq!(
        imported.source.committer,
        b"Cy Committer <cy@example.invalid> 1700000100 +0100"
    );

    // Exact reconstruction, independent of the diff order.
    let mut reversed = imported.change.modifications.clone();
    reversed.reverse();
    let rebuilt =
        reconstruct_tree(&mut git, &imported.change.base.tree, &reversed).expect("rebuild");
    assert_eq!(hex(&rebuilt), s.tree);

    let published = imported.change.publish().expect("publish");
    let again = import_commit(&mut git, REPO_KEY, &commit, &["mill:#897".into()]).expect("import");
    assert_eq!(
        again.change.publish().expect("publish").id(),
        published.id()
    );
    drop(git);
    assert_eq!(
        s.repo.snapshot(),
        before,
        "import must not write objects or refs"
    );
    published.id().to_string()
}

#[test]
fn sha1_round_trip_is_exact_and_deterministic() {
    let id = round_trip("sha1");
    // Pinned so a platform or ordering difference cannot drift the identity.
    assert_eq!(id, include_str!("fixtures/sha1-scenario.id").trim());
}

#[test]
fn sha256_round_trip_is_exact_and_deterministic() {
    let id = round_trip("sha256");
    assert_eq!(id, include_str!("fixtures/sha256-scenario.id").trim());
}

#[test]
fn merge_commit_imports_first_parent_and_keeps_all_parents() {
    let s = scenario("sha1");
    let side = s.repo.commit(&s.tree, &[&s.base_commit], "side");
    let merge = s.repo.commit(&s.tree, &[&s.base_commit, &side], "merge");
    let mut git = GitCli::open(s.repo.path()).expect("open");
    let merge = oid(&git, &merge);
    let imported = import_commit(&mut git, REPO_KEY, &merge, &[]).expect("import");
    assert_eq!(imported.change.base.revision, oid(&git, &s.base_commit));
    assert_eq!(
        imported.source.parents,
        vec![oid(&git, &s.base_commit), oid(&git, &side)]
    );
}

#[test]
fn resolves_refs_without_moving_them() {
    let s = scenario("sha1");
    s.repo
        .git(&["update-ref", "refs/heads/main", &s.commit], b"");
    let before = s.repo.snapshot();
    let git = GitCli::open(s.repo.path()).expect("open");
    assert_eq!(
        git.resolve_commit("main").map(|id| hex(&id)).ok(),
        Some(s.commit.clone())
    );
    assert!(matches!(
        git.resolve_commit("no-such-ref"),
        Err(Error::Git(_))
    ));
    assert_eq!(s.repo.snapshot(), before);
}

#[test]
fn rejects_commits_that_cannot_be_imported_exactly() {
    let s = scenario("sha1");
    let root = s.repo.commit(&s.base_tree, &[], "root");
    let empty = s.repo.commit(&s.base_tree, &[&s.base_commit], "no-op");
    let mut git = GitCli::open(s.repo.path()).expect("open");
    let import = |git: &mut GitCli, text: &str| {
        let id = oid(git, text);
        import_commit(git, REPO_KEY, &id, &[])
    };
    assert!(matches!(import(&mut git, &root), Err(Error::RootCommit(_))));
    assert!(matches!(import(&mut git, &empty), Err(Error::NoChanges(_))));
    assert!(matches!(
        import(&mut git, &s.tree),
        Err(Error::WrongKind {
            expected: ObjectKind::Commit,
            actual: ObjectKind::Tree,
            ..
        })
    ));
    let missing = "0123456789abcdef0123456789abcdef01234567";
    assert!(matches!(
        import(&mut git, missing),
        Err(Error::MissingObject(_))
    ));
    let sha256 = GitObjectId::Sha256([7; 32]);
    assert!(matches!(
        import_commit(&mut git, REPO_KEY, &sha256, &[]),
        Err(Error::FormatMismatch)
    ));
}

#[test]
fn reconstruction_rejects_changes_that_do_not_fit_the_base() {
    let s = scenario("sha1");
    let mut git = GitCli::open(s.repo.path()).expect("open");
    let base = oid(&git, &s.base_tree);
    let doc = oid(&git, &s.repo.blob(b"docs\n"));
    let other = oid(&git, &s.repo.blob(b"other\n"));
    let state = |object: &GitObjectId| {
        Some(FileState {
            mode: FileMode::Regular,
            object: object.clone(),
        })
    };
    let change = |path: &[u8], before, after| Modification {
        path: GitPath::new(path).expect("path"),
        before,
        after,
    };
    let cases = [
        // Wrong before content, wrong before mode and a missing path.
        (change(b"docs", state(&other), None), "base"),
        (change(b"tools/run.sh", state(&doc), None), "base"),
        (change(b"nope/x", state(&doc), None), "base"),
        // Adding over an existing file, or under a file that stays.
        (change(b"docs", None, state(&other)), "base"),
        (change(b"docs/x", None, state(&other)), "conflict"),
        // Adding a file where a directory remains.
        (change(b"gone", None, state(&other)), "conflict"),
    ];
    for (modification, expected) in cases {
        let error = reconstruct_tree(&mut git, &base, &[modification]).err();
        let matched = match expected {
            "base" => matches!(error, Some(Error::BaseMismatch(_))),
            _ => matches!(error, Some(Error::PathConflict(_))),
        };
        assert!(matched, "{error:?}");
    }
    let absent = GitObjectId::Sha1([3; 20]);
    assert!(matches!(
        reconstruct_tree(&mut git, &base, &[change(b"new", None, state(&absent))]),
        Err(Error::MissingObject(_))
    ));
    assert!(matches!(
        reconstruct_tree(&mut git, &base, &[change(b"new", None, state(&base))]),
        Err(Error::WrongKind {
            expected: ObjectKind::Blob,
            actual: ObjectKind::Tree,
            ..
        })
    ));
    let result = oid(&git, &s.tree);
    let mods = diff_trees(&mut git, &base, &result).expect("diff");
    assert!(matches!(
        verify_result_tree(&mut git, &base, &mods, &base),
        Err(Error::ResultMismatch { .. })
    ));
}

/// Serves real objects but corrupts the bytes of one, as a damaged or replaced
/// object database would.
struct Tampered<'a> {
    inner: &'a mut GitCli,
    target: GitObjectId,
}

impl ObjectReader for Tampered<'_> {
    fn format(&self) -> ObjectFormat {
        self.inner.format()
    }
    fn read(&mut self, id: &GitObjectId) -> Result<Option<(ObjectKind, Vec<u8>)>, Error> {
        let object = self.inner.read(id)?;
        Ok(object.map(|(kind, mut bytes)| {
            if *id == self.target {
                bytes.push(b'\n');
            }
            (kind, bytes)
        }))
    }
    fn kind(&mut self, id: &GitObjectId) -> Result<Option<ObjectKind>, Error> {
        self.inner.kind(id)
    }
}

#[test]
fn corrupt_objects_are_detected() {
    let s = scenario("sha1");
    let mut git = GitCli::open(s.repo.path()).expect("open");
    let commit = oid(&git, &s.commit);
    for target in [&s.commit, &s.base_commit, &s.base_tree, &s.tree] {
        let target = oid(&git, target);
        let mut tampered = Tampered {
            inner: &mut git,
            target,
        };
        assert!(matches!(
            import_commit(&mut tampered, REPO_KEY, &commit, &[]),
            Err(Error::CorruptObject(_))
        ));
    }
}

#[test]
fn refuses_partial_clones_that_could_fetch_on_read() {
    for key in ["extensions.partialClone", "remote.origin.promisor"] {
        let s = scenario("sha1");
        let value = if key.ends_with("promisor") {
            "true"
        } else {
            "origin"
        };
        s.repo.git(&["config", key, value], b"");
        assert!(
            matches!(GitCli::open(s.repo.path()), Err(Error::Git(_))),
            "{key}"
        );
    }
}

#[test]
fn read_file_returns_only_regular_file_bytes_at_the_exact_path() {
    for format in ["sha1", "sha256"] {
        let s = scenario(format);
        let mut git = GitCli::open(s.repo.path()).expect("open");
        let tree = oid(&git, &s.tree);
        let mut read = |path: &str| {
            let path = GitPath::new(path.as_bytes()).expect("path");
            read_file(&mut git, &tree, &path).expect("read")
        };
        let lib2 = b"pub fn mill() -> u32 { 2 }\r\n";
        assert_eq!(read("crates/mill/src/lib.rs").as_deref(), Some(&lib2[..]));
        assert_eq!(read("dir-becomes-file").as_deref(), Some(&b""[..]));
        for absent in [
            "crates/mill",            // a directory
            "link",                   // a symlink
            "vendor/sub",             // a gitlink
            "vendor/sub/file",        // below a gitlink
            "dir-becomes-file/x",     // below a file
            "crates/mill/src/LIB.rs", // compared exactly
            "missing/file",
        ] {
            assert_eq!(read(absent), None, "{absent}");
        }
    }
}
