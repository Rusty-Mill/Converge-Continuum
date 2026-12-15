//! Relative `repo` and `scratch` paths resolve against the caller's directory,
//! not the repository Git runs in. Its own test binary, holding one test,
//! because it changes the process's current directory: do not add a second
//! `#[test]` here.
mod support;

use continuum_closure::resolve;
use continuum_worktree::prepare;
use std::path::Path;
use support::{Memory, Repo, put, read};

#[test]
fn relative_paths_resolve_against_the_caller() {
    let repo = Repo::new();
    let m0 = repo.commit(None, &[put("100644", "README", b"r\n")]);
    let feature = repo.commit(Some(&m0), &[put("100644", "new.txt", b"n\n")]);
    repo.set_main(&m0);
    let change = repo.change(&feature, &[]);
    let store = Memory::with(&[&change]);
    let closure = resolve(&store, &repo.target(&m0), &[change.id().clone()]).expect("closure");

    std::env::set_current_dir(&repo.root).expect("chdir");
    let worktree = prepare(Path::new("repo"), Path::new("scratch"), &closure).expect("prepare");
    let scratch = std::path::absolute("scratch").expect("absolute");
    assert!(worktree.path().is_absolute());
    assert!(worktree.path().starts_with(&scratch));
    assert_eq!(read(&worktree.path().join("new.txt")), b"n\n");
    // Nothing was created under the repository's own work tree.
    assert!(!repo.dir().join("scratch").exists());
    worktree.remove().expect("remove");
    assert_eq!(std::fs::read_dir(&scratch).expect("scratch").count(), 0);
}
