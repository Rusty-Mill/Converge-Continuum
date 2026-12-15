//! Ambient repository-scoped variables (as a hook, linked worktree or `git -c`
//! caller exports them) must not redirect or reconfigure the reader or the
//! fixture. Its own test binary, holding one test, because it changes the
//! process environment: do not add a second `#[test]` here.
mod support;

use continuum_git::{GitCli, ObjectFormat, ObjectReader, hex, import_commit};
use continuum_kernel::GitObjectId;
use std::ffi::OsString;
use support::{Repo, leaf};

/// Graft and shallow file for the hostile environment; the test writes the tip
/// commit into it once that commit exists.
fn history_file(extra: &Repo) -> std::path::PathBuf {
    extra.path().join("history")
}

/// Point every location variable at `decoy`, except alternates, which point at
/// `extra` so an object only it holds would become readable if they leaked.
/// Each config variable adds a partial-clone marker, which `open` refuses.
/// The graft and shallow files both point at `history_file`, so either one,
/// if leaked, cuts the tip commit's parent.
/// `GIT_WORK_TREE`, `GIT_INDEX_FILE`, `GIT_IMPLICIT_WORK_TREE`, `GIT_PREFIX`,
/// the replace-ref base (replace refs are off) and the namespace (which scopes
/// only transport) cannot change these bare, plumbing-only reads; they are
/// set for completeness, not proven cleared.
fn point_git_env_at(decoy: &Repo, extra: &Repo) {
    let dir = decoy.path();
    let config = extra.path().join("hostile.config");
    std::fs::write(&config, "[extensions]\n\tpartialClone = origin\n").expect("config");
    let vars: [(&str, OsString); 17] = [
        ("GIT_DIR", dir.into()),
        ("GIT_WORK_TREE", dir.into()),
        ("GIT_IMPLICIT_WORK_TREE", "1".into()),
        ("GIT_PREFIX", "sub/".into()),
        ("GIT_COMMON_DIR", dir.into()),
        ("GIT_OBJECT_DIRECTORY", dir.join("objects").into()),
        (
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            extra.path().join("objects").into(),
        ),
        ("GIT_INDEX_FILE", dir.join("index").into()),
        ("GIT_CONFIG", config.into()),
        (
            "GIT_CONFIG_PARAMETERS",
            "'remote.origin.promisor'='true'".into(),
        ),
        ("GIT_CONFIG_COUNT", "1".into()),
        ("GIT_CONFIG_KEY_0", "remote.decoy.promisor".into()),
        ("GIT_CONFIG_VALUE_0", "true".into()),
        ("GIT_GRAFT_FILE", history_file(extra).into()),
        ("GIT_SHALLOW_FILE", history_file(extra).into()),
        ("GIT_REPLACE_REF_BASE", "refs/decoy/".into()),
        ("GIT_NAMESPACE", "decoy".into()),
    ];
    for (name, value) in vars {
        // SAFETY: this binary holds a single test, so no other thread reads
        // or writes the environment concurrently.
        unsafe { std::env::set_var(name, value) };
    }
}

#[test]
fn reader_and_fixture_ignore_ambient_git_environment() {
    // A SHA-1 decoy, so a leaked lookup would also report the wrong format.
    let decoy = Repo::new("sha1");
    decoy.blob(b"only in the decoy\n");
    let decoy_before = decoy.snapshot();
    let extra = Repo::new("sha256");
    let extra_only = extra.blob(b"only in the alternate\n");
    point_git_env_at(&decoy, &extra);

    let repo = Repo::new("sha256");
    let base = repo.blob(b"base\n");
    let next = repo.blob(b"named repository\n");
    let base_tree = repo.tree(&[leaf("100644", &base, b"README")]);
    let tree = repo.tree(&[leaf("100644", &next, b"README")]);
    let parent = repo.commit(&base_tree, &[], "base");
    let commit = repo.commit(&tree, &[&parent], "change");
    repo.git(&["update-ref", "refs/heads/main", &commit], b"");
    std::fs::write(history_file(&extra), format!("{commit}\n")).expect("history");
    assert_eq!(decoy.snapshot(), decoy_before, "fixture wrote to the decoy");

    let mut git = GitCli::open(repo.path()).expect("open");
    assert_eq!(git.format(), ObjectFormat::Sha256);
    let id = git.resolve_commit("refs/heads/main").expect("resolve");
    assert_eq!(hex(&id), commit);
    let first_parent = git.resolve_commit("refs/heads/main~1").expect("parent");
    assert_eq!(hex(&first_parent), parent, "grafts or shallow file leaked");
    let imported = import_commit(&mut git, "repo:named", &id, &[]).expect("import");
    assert_eq!(hex(&imported.source.result_tree), tree);
    assert_eq!(imported.change.modifications.len(), 1);
    let alternate = GitObjectId::from_hex(git.format() as u8, &extra_only).expect("id");
    assert_eq!(
        git.kind(&alternate).expect("kind"),
        None,
        "alternates leaked"
    );
    drop(git);
    assert_eq!(decoy.snapshot(), decoy_before, "reader wrote to the decoy");
}
