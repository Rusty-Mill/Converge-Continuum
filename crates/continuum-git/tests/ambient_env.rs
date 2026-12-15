//! Ambient repository-location variables (as a hook or linked worktree exports
//! them) must not redirect the reader or the fixture. Its own test binary,
//! holding one test, because it changes the process environment.
mod support;

use continuum_git::{GitCli, ObjectFormat, ObjectReader, hex, import_commit};
use support::{Repo, leaf};

fn point_git_env_at(decoy: &Repo) {
    let dir = decoy.path();
    let objects = dir.join("objects");
    let vars = [
        ("GIT_DIR", dir.to_path_buf()),
        ("GIT_WORK_TREE", dir.to_path_buf()),
        ("GIT_COMMON_DIR", dir.to_path_buf()),
        ("GIT_OBJECT_DIRECTORY", objects.clone()),
        ("GIT_ALTERNATE_OBJECT_DIRECTORIES", objects),
        ("GIT_INDEX_FILE", dir.join("index")),
    ];
    for (name, value) in vars {
        // SAFETY: this binary holds a single test, so no other thread reads
        // or writes the environment concurrently.
        unsafe { std::env::set_var(name, value) };
    }
}

#[test]
fn reader_and_fixture_ignore_ambient_git_location() {
    // A SHA-1 decoy, so a leaked lookup would also report the wrong format.
    let decoy = Repo::new("sha1");
    decoy.blob(b"only in the decoy\n");
    let decoy_before = decoy.snapshot();
    point_git_env_at(&decoy);

    let repo = Repo::new("sha256");
    let base = repo.blob(b"base\n");
    let next = repo.blob(b"named repository\n");
    let base_tree = repo.tree(&[leaf("100644", &base, b"README")]);
    let tree = repo.tree(&[leaf("100644", &next, b"README")]);
    let parent = repo.commit(&base_tree, &[], "base");
    let commit = repo.commit(&tree, &[&parent], "change");
    repo.git(&["update-ref", "refs/heads/main", &commit], b"");
    assert_eq!(decoy.snapshot(), decoy_before, "fixture wrote to the decoy");

    let mut git = GitCli::open(repo.path()).expect("open");
    assert_eq!(git.format(), ObjectFormat::Sha256);
    let id = git.resolve_commit("refs/heads/main").expect("resolve");
    assert_eq!(hex(&id), commit);
    let imported = import_commit(&mut git, "repo:named", &id, &[]).expect("import");
    assert_eq!(hex(&imported.source.result_tree), tree);
    assert_eq!(imported.change.modifications.len(), 1);
    drop(git);
    assert_eq!(decoy.snapshot(), decoy_before, "reader wrote to the decoy");
}
