//! Git import -> publication -> restart -> exact tree reconstruction, through every
//! publication route. Git stays the authority: the stored manifest must rebuild the
//! commit's own tree byte for byte, and damaged Git input must fail explicitly.

mod support;

// Reuse the Git adapter's plumbing-only fixture builder rather than copying it.
#[path = "../../continuum-git/tests/support/mod.rs"]
mod git_fixture;

use continuum_git::{
    Error, GitCli, ImportedChange, ObjectReader, hex, import_commit, reconstruct_tree,
};
use continuum_kernel::{ChangeId, GitObjectId, PublishedChange, WorkingChange};
use continuum_store::Publication;
use git_fixture::{Leaf, Repo, leaf};
use std::{
    fs,
    path::{Path, PathBuf},
};
use support::{Publisher, ROUTES, Route, Scratch, id_of};

const REPO_KEY: &str = "repo:conformance";
const FORMATS: [&str; 2] = ["sha1", "sha256"];

struct Fixture {
    repo: Repo,
    base_commit: String,
    commit: String,
    /// `<dir>/<name>` → hex of every tree object, for targeted damage.
    trees: Vec<(Vec<u8>, String)>,
    /// A blob that exists only as an after-state (`src/lib.rs` in the result).
    new_blob: String,
}

fn gitlink(format: &str, byte: char) -> String {
    let len = if format == "sha1" { 40 } else { 64 };
    std::iter::repeat_n(byte, len).collect()
}

/// A commit that exercises every path, mode and content edge the model keeps exact.
fn edge_case_fixture(format: &str) -> Fixture {
    let repo = Repo::new(format);
    let lib = repo.blob(b"pub fn mill() -> u32 { 1 }\n");
    let lib_crlf = repo.blob(b"pub fn mill() -> u32 { 2 }\r\n");
    let script = repo.blob(b"#!/bin/sh\necho mill\n");
    let target = repo.blob(b"src/lib.rs");
    let target2 = repo.blob(b"../elsewhere");
    let binary = repo.blob(&[0x00, 0xff, 0x0a, 0x0d, 0x80, 0x00]);
    let binary2 = repo.blob(&[0x89, b'P', b'N', b'G', 0x00, 0x01, 0x00]);
    let empty = repo.blob(b"");
    let text = repo.blob(b"text\n");
    let text2 = repo.blob(b"text, edited\n");
    let (sub, sub2) = (gitlink(format, '1'), gitlink(format, '2'));

    let base: Vec<Leaf> = vec![
        leaf("100644", &lib, b"src/lib.rs"),
        leaf("100644", &script, b"tool.sh"),
        leaf("120000", &target, b"link"),
        leaf("160000", &sub, b"vendor/sub"),
        leaf("100644", &binary, b"bin/data.bin"),
        leaf("100644", &text, b"old name.txt"),
        leaf("100644", &text, b"a"),
        leaf("100644", &text, b"dir/x"),
        leaf("100644", &text, b"caf\xe9/\xff.txt"),
        leaf("100644", &text, b"Readme"),
        leaf("100644", &text, b"README"),
        leaf("100644", &text, "\u{e9}".as_bytes()),
        leaf("100644", &text, b"-leading dash"),
        leaf("100644", &text, b"d1/d2/d3/d4/d5/leaf"),
        leaf("100644", &text, b"untouched/keep.txt"),
    ];
    let result: Vec<Leaf> = vec![
        leaf("100644", &lib_crlf, b"src/lib.rs"),
        leaf("100755", &script, b"tool.sh"),
        leaf("120000", &target2, b"link"),
        leaf("160000", &sub2, b"vendor/sub"),
        leaf("100644", &binary2, b"bin/data.bin"),
        leaf("100644", &text, b"new name.txt"),
        leaf("100644", &text, b"a/b"),
        leaf("100644", &text, b"dir"),
        leaf("100644", &text2, b"caf\xe9/\xff.txt"),
        leaf("100644", &text, b"README"),
        leaf("100644", &text, "\u{e9}".as_bytes()),
        leaf("100644", &text, "e\u{301}".as_bytes()),
        leaf("100644", &text2, b"-leading dash"),
        leaf("100644", &text2, b"d1/d2/d3/d4/d5/leaf"),
        leaf("100644", &text, b"untouched/keep.txt"),
        leaf("100644", &empty, b"empty"),
    ];
    let base_tree = repo.tree(&base);
    let base_commit = repo.commit(&base_tree, &[], "base");
    let tree = repo.tree(&result);
    let commit = repo.commit(&tree, &[&base_commit], "edge cases");
    let trees = tree_index(&repo, &base_tree);
    Fixture {
        repo,
        base_commit,
        commit,
        trees,
        new_blob: lib_crlf,
    }
}

/// Every subtree of `root` by path, from Git's own listing.
fn tree_index(repo: &Repo, root: &str) -> Vec<(Vec<u8>, String)> {
    let raw = repo.git_bytes(&["ls-tree", "-r", "-t", "-z", root], b"");
    raw.split(|b| *b == 0)
        .filter_map(|entry| {
            let tab = entry.iter().position(|b| *b == b'\t')?;
            let meta = std::str::from_utf8(&entry[..tab]).ok()?;
            let fields: Vec<&str> = meta.split(' ').collect();
            (fields.get(1) == Some(&"tree")).then(|| (entry[tab + 1..].to_vec(), fields[2].into()))
        })
        .collect()
}

fn oid(git: &GitCli, text: &str) -> GitObjectId {
    GitObjectId::from_hex(git.format() as u8, text).expect("object id")
}

fn import(repo: &Repo, commit: &str) -> ImportedChange {
    let mut git = GitCli::open(repo.path()).expect("open git");
    let commit = oid(&git, commit);
    import_commit(&mut git, REPO_KEY, &commit, &["mill:#898".into()]).expect("import")
}

/// Publish `change` through `route`, restart, and read it back by the ID the
/// route reported: the returned change carries only what the store kept.
fn stored(route: Route, change: &WorkingChange) -> PublishedChange {
    let scratch = Scratch::new(&format!("git-{}", route.name()));
    let publisher = Publisher::open(route, scratch.path());
    let (id, publication) = publisher.publish_receipt(change).expect("publish");
    assert_eq!(publication, Publication::Created, "{route:?}");
    drop(publisher);
    Publisher::open(route, scratch.path())
        .get(&id)
        .expect("get")
        .expect("present")
}

/// Rebuild the result tree from a stored manifest alone.
fn rebuild(repo: &Repo, stored: &PublishedChange) -> Result<GitObjectId, Error> {
    let manifest = stored.manifest();
    let mut git = GitCli::open(repo.path()).expect("open git");
    reconstruct_tree(&mut git, &manifest.base().tree, manifest.modifications())
}

/// Publish, restart, read back, then rebuild the exact result tree.
fn publish_and_rebuild(route: Route, repo: &Repo, imported: &ImportedChange) -> ChangeId {
    let change = stored(route, &imported.change);
    let rebuilt = rebuild(repo, &change).expect("rebuild");
    assert_eq!(rebuilt, imported.source.result_tree, "{route:?}");
    change.id().clone()
}

#[test]
fn stored_changes_rebuild_the_exact_git_tree_after_restart() {
    for format in FORMATS {
        let f = edge_case_fixture(format);
        let before = f.repo.snapshot();
        let imported = import(&f.repo, &f.commit);
        let git = GitCli::open(f.repo.path()).expect("open git");
        assert_eq!(imported.change.base.revision, oid(&git, &f.base_commit));
        let tree = f
            .repo
            .git(&["rev-parse", &format!("{}^{{tree}}", f.commit)], b"");
        assert_eq!(hex(&imported.source.result_tree), tree, "{format}");
        drop(git);

        let ids: Vec<ChangeId> = ROUTES
            .into_iter()
            .map(|route| publish_and_rebuild(route, &f.repo, &imported))
            .collect();
        // Each ID is the one its route reported and then served after restart.
        assert!(
            ids.windows(2).all(|w| w[0] == w[1]),
            "routes agree on identity"
        );
        assert_eq!(ids[0], id_of(&imported.change));
        assert_eq!(
            import(&f.repo, &f.commit)
                .change
                .publish()
                .expect("publish")
                .id(),
            &ids[0]
        );
        assert_eq!(
            f.repo.snapshot(),
            before,
            "{format}: no Git writes or ref moves"
        );
    }
}

/// Deterministic bytes covering every byte value, NULs included.
fn noise(len: usize) -> Vec<u8> {
    let mut state: u32 = 0x9e37_79b9;
    (0..len)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        })
        .collect()
}

#[test]
fn binary_change_with_thousands_of_paths_round_trips() {
    const DIRS: usize = 64;
    const FILES: usize = 64;
    for format in FORMATS {
        let repo = Repo::new(format);
        let (old, new) = (repo.blob(&noise(4096)), repo.blob(&noise(4097)));
        let paths: Vec<Vec<u8>> = (0..DIRS)
            .flat_map(|d| (0..FILES).map(move |f| format!("d{d:02}/f{f:02}.bin").into_bytes()))
            .collect();
        let base: Vec<Leaf> = paths.iter().map(|p| leaf("100644", &old, p)).collect();
        let result: Vec<Leaf> = paths.iter().map(|p| leaf("100644", &new, p)).collect();
        let base_commit = repo.commit(&repo.tree(&base), &[], "base");
        let commit = repo.commit(&repo.tree(&result), &[&base_commit], "large");

        let imported = import(&repo, &commit);
        assert_eq!(imported.change.modifications.len(), DIRS * FILES);
        let bytes = imported
            .change
            .publish()
            .expect("publish")
            .canonical_bytes()
            .len();
        assert!(bytes > 128 * 1024, "{format}: manifest is {bytes} bytes");
        for route in ROUTES {
            publish_and_rebuild(route, &repo, &imported);
        }
    }
}

/// Loose object file for `hex` in a bare fixture repository.
fn loose_path(repo: &Repo, hex: &str) -> PathBuf {
    repo.path().join("objects").join(&hex[..2]).join(&hex[2..])
}

/// Delete a loose object. Git writes them read-only, which blocks removal on Windows.
fn remove_loose(path: &Path) {
    let mut permissions = fs::metadata(path).expect("object").permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    fs::set_permissions(path, permissions).expect("make writable");
    fs::remove_file(path).expect("remove tree object");
}

fn tree_hex(f: &Fixture, path: &[u8]) -> String {
    f.trees
        .iter()
        .find(|(p, _)| p == path)
        .map(|(_, hex)| hex.clone())
        .expect("subtree")
}

#[test]
fn missing_or_substituted_git_objects_fail_explicitly() {
    for (format, route) in FORMATS.into_iter().flat_map(|f| ROUTES.map(|r| (f, r))) {
        // A touched subtree whose object is gone cannot be rebuilt.
        let f = edge_case_fixture(format);
        let change = stored(route, &import(&f.repo, &f.commit).change);
        let src = tree_hex(&f, b"src");
        remove_loose(&loose_path(&f.repo, &src));
        let missing = rebuild(&f.repo, &change);
        assert!(
            matches!(&missing, Err(Error::MissingObject(id)) if hex(id) == src),
            "{format} {route:?}: {missing:?}"
        );

        // A touched subtree whose bytes were replaced by another tree's is caught
        // by hash verification, never silently used.
        let f = edge_case_fixture(format);
        let change = stored(route, &import(&f.repo, &f.commit).change);
        let (src, other) = (tree_hex(&f, b"src"), tree_hex(&f, b"d1/d2/d3/d4/d5"));
        let target = loose_path(&f.repo, &src);
        remove_loose(&target);
        fs::copy(loose_path(&f.repo, &other), &target).expect("substitute");
        let substituted = rebuild(&f.repo, &change);
        assert!(
            matches!(&substituted, Err(Error::CorruptObject(id)) if hex(id) == src),
            "{format} {route:?}: {substituted:?}"
        );

        // An after-state blob that is gone cannot be placed in the result.
        let f = edge_case_fixture(format);
        let change = stored(route, &import(&f.repo, &f.commit).change);
        remove_loose(&loose_path(&f.repo, &f.new_blob));
        let missing = rebuild(&f.repo, &change);
        assert!(
            matches!(&missing, Err(Error::MissingObject(id)) if hex(id) == f.new_blob),
            "{format} {route:?}: {missing:?}"
        );

        // An after-state naming a tree where its mode says blob is refused.
        let f = edge_case_fixture(format);
        let mut draft = import(&f.repo, &f.commit).change;
        let git = GitCli::open(f.repo.path()).expect("open git");
        let tree = oid(&git, &tree_hex(&f, b"d1"));
        drop(git);
        let after = draft
            .modifications
            .iter_mut()
            .find(|m| m.path.as_bytes() == b"src/lib.rs")
            .and_then(|m| m.after.as_mut())
            .expect("src/lib.rs after-state");
        after.object = tree;
        let wrong = rebuild(&f.repo, &stored(route, &draft));
        assert!(
            matches!(&wrong, Err(Error::WrongKind { .. })),
            "{format} {route:?}: {wrong:?}"
        );
    }
}

/// Write a raw commit object so author/committer times and names are exact.
fn raw_commit(
    repo: &Repo,
    tree: &str,
    parent: &str,
    author: &str,
    committer: &str,
    msg: &str,
) -> String {
    let body =
        format!("tree {tree}\nparent {parent}\nauthor {author}\ncommitter {committer}\n\n{msg}\n");
    repo.git(
        &["hash-object", "-t", "commit", "-w", "--stdin"],
        body.as_bytes(),
    )
}

#[test]
fn commit_metadata_outside_identity_never_splits_a_change() {
    for format in FORMATS {
        let f = edge_case_fixture(format);
        let tree = f
            .repo
            .git(&["rev-parse", &format!("{}^{{tree}}", f.commit)], b"");
        let ada = "Ada Agent <ada@example.invalid>";
        let first = raw_commit(
            &f.repo,
            &tree,
            &f.base_commit,
            &format!("{ada} 1 +0000"),
            &format!("{ada} 2 +0000"),
            "one",
        );
        // Same origin actor; different times, time zone, committer and message.
        let restamped = raw_commit(
            &f.repo,
            &tree,
            &f.base_commit,
            &format!("{ada} 1999999999 -0700"),
            "Zed Rebaser <zed@example.invalid> 2000000000 +0530",
            "two, amended",
        );
        let other_actor = raw_commit(
            &f.repo,
            &tree,
            &f.base_commit,
            "Bob Agent <bob@example.invalid> 1 +0000",
            &format!("{ada} 2 +0000"),
            "one",
        );
        let (a, b, c) = (
            import(&f.repo, &first),
            import(&f.repo, &restamped),
            import(&f.repo, &other_actor),
        );
        assert_ne!(a.source, b.source, "source facts are preserved separately");
        assert_eq!(id_of(&a.change), id_of(&b.change), "{format}");
        assert_ne!(
            id_of(&a.change),
            id_of(&c.change),
            "actor is identity-bound"
        );

        for route in ROUTES {
            let scratch = Scratch::new("metadata");
            let publisher = Publisher::open(route, scratch.path());
            assert_eq!(publisher.publish(&a.change), Ok(Publication::Created));
            drop(publisher);
            // After a restart, the restamped commit still names the stored change.
            let publisher = Publisher::open(route, scratch.path());
            assert_eq!(
                publisher.publish(&b.change),
                Ok(Publication::AlreadyPresent),
                "{route:?}"
            );
            assert_eq!(publisher.publish(&c.change), Ok(Publication::Created));
        }
    }
}
