//! The worktree adapter against real Git repositories built with plumbing, so
//! modes, symlinks and path bytes do not depend on the host filesystem.
mod support;

use continuum_closure::{ClosureError, resolve};
use continuum_git::{GitCli, ObjectReader, hex, import_commit};
use continuum_kernel::{FileMode, FileState, GitPath, Modification};
use continuum_worktree::{
    BaseCheck, Error, Structural, check_expected_base, plan_candidate, prepare,
};
use support::{KEY, Memory, Repo, del, put, read, run};
#[test]
fn applies_to_a_newer_mainline_without_touching_authority() {
    let repo = Repo::new();
    let m0 = repo.commit(
        None,
        &[
            put("100644", "a.txt", b"a0\n"),
            put("100644", "b.txt", b"b0\n"),
        ],
    );
    let feature = repo.commit(Some(&m0), &[put("100644", "a.txt", b"a1\n")]);
    let m1 = repo.commit(Some(&m0), &[put("100644", "b.txt", b"b1\n")]);
    // Oracle: the same edit made directly on the newer mainline.
    let expected = repo.commit(Some(&m1), &[put("100644", "a.txt", b"a1\n")]);
    repo.set_main(&m1);
    let change = repo.change(&feature, &[]);
    let closure = resolve(
        &Memory::with(&[&change]),
        &repo.target(&m1),
        &[change.id().clone()],
    )
    .expect("closure");
    let before = repo.authority();

    let worktree = prepare(&repo.dir(), &repo.scratch(), &closure).expect("prepare");
    let candidate = worktree.candidate().clone();
    assert_eq!(hex(&candidate.tree), repo.tree(&expected));
    assert_eq!(hex(&candidate.base_revision), m1);
    assert_eq!(hex(&candidate.base_tree), repo.tree(&m1));
    assert_eq!(&candidate.closure, closure.id());
    assert_eq!(candidate.applied, vec![change.id().clone()]);
    assert_eq!(candidate.repository, KEY);
    assert!(candidate.git_version.starts_with("git version"));
    assert_eq!(read(&worktree.path().join("a.txt")), b"a1\n");
    assert_eq!(read(&worktree.path().join("b.txt")), b"b1\n");
    let head = run(worktree.path(), &["rev-parse", "HEAD"], b"", None).expect("head");
    assert_eq!(head, m1);
    assert!(
        run(worktree.path(), &["symbolic-ref", "-q", "HEAD"], b"", None).is_err(),
        "candidate worktree must be detached"
    );
    assert_eq!(
        repo.authority(),
        before,
        "prepare touched the authoritative repo"
    );

    assert_eq!(
        check_expected_base(&repo.dir(), "refs/heads/main", &candidate).expect("check"),
        BaseCheck::Current
    );
    let m2 = repo.commit(Some(&m1), &[put("100644", "c.txt", b"c\n")]);
    repo.set_main(&m2);
    assert_eq!(
        check_expected_base(&repo.dir(), "refs/heads/main", &candidate).expect("check"),
        BaseCheck::Moved {
            actual: repo.oid(&m2)
        }
    );
    worktree.remove().expect("remove");
}

#[test]
fn structural_conflict_creates_no_worktree() {
    let repo = Repo::new();
    let m0 = repo.commit(None, &[put("100644", "a.txt", b"a0\n")]);
    let feature = repo.commit(Some(&m0), &[put("100644", "a.txt", b"ours\n")]);
    let m1 = repo.commit(Some(&m0), &[put("100644", "a.txt", b"theirs\n")]);
    repo.set_main(&m1);
    let change = repo.change(&feature, &[]);
    let closure = resolve(
        &Memory::with(&[&change]),
        &repo.target(&m1),
        &[change.id().clone()],
    )
    .expect("closure");
    let worktrees = repo.worktrees();

    let error = prepare(&repo.dir(), &repo.scratch(), &closure).expect_err("conflict");
    match error {
        Error::Conflict {
            change: id,
            path,
            kind,
        } => {
            assert_eq!(&id, change.id());
            assert_eq!(path.as_bytes(), b"a.txt");
            assert_eq!(kind, Structural::BaseMismatch);
        }
        other => panic!("expected a conflict, got {other:?}"),
    }
    assert_eq!(repo.worktrees(), worktrees);
    assert_eq!(
        std::fs::read_dir(repo.scratch()).expect("scratch").count(),
        0
    );
}

#[test]
fn binary_mode_and_path_cases_are_exact() {
    let repo = Repo::new();
    let binary: Vec<u8> = (0..=255u8).chain(*b"\r\n\0\r").collect();
    let m0 = repo.commit(
        None,
        &[
            put("100644", "swap", b"was a file\n"),
            put("100644", "keep/old.txt", b"old\n"),
        ],
    );
    let feature = repo.commit(
        Some(&m0),
        &[
            del("swap"),
            put("100644", "swap/inner.txt", b"now a directory\n"),
            del("keep/old.txt"),
            put("100644", "assets/blob.bin", &binary),
            put("100755", "scripts/run.sh", b"#!/bin/sh\necho ok\n"),
            put("120000", "link", b"assets/blob.bin"),
            (
                "100644",
                "dir with space/\u{fc}n\u{ef}.txt",
                Some(b"crlf\r\nline\r\n"),
            ),
        ],
    );
    repo.set_main(&m0);
    let change = repo.change(&feature, &[]);
    let closure = resolve(
        &Memory::with(&[&change]),
        &repo.target(&m0),
        &[change.id().clone()],
    )
    .expect("closure");

    let worktree = prepare(&repo.dir(), &repo.scratch(), &closure).expect("prepare");
    assert_eq!(hex(&worktree.candidate().tree), repo.tree(&feature));
    let path = worktree.path();
    assert_eq!(read(&path.join("assets/blob.bin")), binary);
    assert_eq!(read(&path.join("swap/inner.txt")), b"now a directory\n");
    assert_eq!(
        read(&path.join("dir with space/\u{fc}n\u{ef}.txt")),
        b"crlf\r\nline\r\n"
    );
    assert!(
        !path.join("keep").exists(),
        "emptied directory must be gone"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path.join("scripts/run.sh"))
            .expect("script")
            .permissions()
            .mode();
        assert_ne!(mode & 0o111, 0, "script must be executable");
        let link = std::fs::read_link(path.join("link")).expect("symlink");
        assert_eq!(link, std::path::Path::new("assets/blob.bin"));
    }
    // The files match the worktree's index (the candidate tree): nothing unstaged
    // and nothing untracked.
    let unstaged = run(path, &["diff", "--name-only"], b"", None).expect("diff");
    let untracked = run(path, &["ls-files", "--others"], b"", None).expect("ls-files");
    assert_eq!((unstaged.as_str(), untracked.as_str()), ("", ""));
    worktree.remove().expect("remove");
}

#[test]
fn dependency_chain_applies_in_closure_order() {
    let repo = Repo::new();
    let m0 = repo.commit(None, &[put("100644", "README", b"r\n")]);
    let c1 = repo.commit(Some(&m0), &[("100644", "lib.rs", Some(b"pub fn a() {}\n"))]);
    let c2 = repo.commit(
        Some(&c1),
        &[("100644", "lib.rs", Some(b"pub fn a() {}\npub fn b() {}\n"))],
    );
    repo.set_main(&m0);
    let first = repo.change(&c1, &[]);
    let second = repo.change(&c2, &[&first]);
    let store = Memory::with(&[&first, &second]);
    let closure = resolve(&store, &repo.target(&m0), &[second.id().clone()]).expect("closure");

    let worktree = prepare(&repo.dir(), &repo.scratch(), &closure).expect("prepare");
    assert_eq!(
        worktree.candidate().applied,
        vec![first.id().clone(), second.id().clone()]
    );
    assert_eq!(hex(&worktree.candidate().tree), repo.tree(&c2));
    worktree.remove().expect("remove");

    // Without its required dependency the closure does not resolve at all.
    let missing = resolve(
        &Memory::with(&[&second]),
        &repo.target(&m0),
        &[second.id().clone()],
    );
    assert!(matches!(missing, Err(ClosureError::MissingRequired { .. })));
}

#[test]
fn dependency_chain_applies_to_a_newer_mainline() {
    // Each member lands on a tree that exists only in memory: the first
    // member's result on the moved mainline was never stored in Git.
    let repo = Repo::new();
    let m0 = repo.commit(None, &[put("100644", "README", b"r\n")]);
    let a = b"pub fn a() {}\n";
    let ab = b"pub fn a() {}\npub fn b() {}\n";
    let c1 = repo.commit(Some(&m0), &[put("100644", "src/lib.rs", a)]);
    let c2 = repo.commit(Some(&c1), &[put("100644", "src/lib.rs", ab)]);
    let m1 = repo.commit(Some(&m0), &[put("100644", "src/other.rs", b"o\n")]);
    let expected = repo.commit(Some(&m1), &[put("100644", "src/lib.rs", ab)]);
    repo.set_main(&m1);
    let first = repo.change(&c1, &[]);
    let second = repo.change(&c2, &[&first]);
    let store = Memory::with(&[&first, &second]);
    let closure = resolve(&store, &repo.target(&m1), &[second.id().clone()]).expect("closure");

    let worktree = prepare(&repo.dir(), &repo.scratch(), &closure).expect("prepare");
    assert_eq!(hex(&worktree.candidate().tree), repo.tree(&expected));
    assert_eq!(read(&worktree.path().join("src/lib.rs")), ab);
    assert_eq!(read(&worktree.path().join("src/other.rs")), b"o\n");
    worktree.remove().expect("remove");
}

#[test]
fn missing_object_is_reported_before_any_worktree() {
    let repo = Repo::new();
    let m0 = repo.commit(None, &[put("100644", "README", b"r\n")]);
    let feature = repo.commit(Some(&m0), &[put("100644", "new.txt", b"present\n")]);
    repo.set_main(&m0);
    let mut reader = GitCli::open(&repo.dir()).expect("open");
    let mut working = import_commit(&mut reader, KEY, &repo.oid(&feature), &[])
        .expect("import")
        .change;
    drop(reader);
    // Never written: hashed only, as an object fetched from elsewhere would be.
    let absent = repo.git(&["hash-object", "--stdin"], b"only elsewhere\n");
    working.modifications.push(Modification {
        path: GitPath::new(b"absent.txt".to_vec()).expect("path"),
        before: None,
        after: Some(FileState {
            mode: FileMode::Regular,
            object: repo.oid(&absent),
        }),
    });
    let change = working.publish().expect("publish");
    let closure = resolve(
        &Memory::with(&[&change]),
        &repo.target(&m0),
        &[change.id().clone()],
    )
    .expect("closure");
    let worktrees = repo.worktrees();

    match prepare(&repo.dir(), &repo.scratch(), &closure) {
        Err(Error::MissingObject { change: id, object }) => {
            assert_eq!(&id, change.id());
            assert_eq!(hex(&object), absent);
        }
        other => panic!("expected a missing object, got {other:?}"),
    }
    assert_eq!(repo.worktrees(), worktrees);
}

#[test]
fn remove_and_drop_both_clean_up() {
    let repo = Repo::new();
    let m0 = repo.commit(None, &[put("100644", "README", b"r\n")]);
    let feature = repo.commit(Some(&m0), &[put("100644", "README", b"r2\n")]);
    repo.set_main(&m0);
    let change = repo.change(&feature, &[]);
    let closure = resolve(
        &Memory::with(&[&change]),
        &repo.target(&m0),
        &[change.id().clone()],
    )
    .expect("closure");
    let worktrees = repo.worktrees();

    let explicit = prepare(&repo.dir(), &repo.scratch(), &closure).expect("prepare");
    let explicit_path = explicit.path().to_path_buf();
    let dropped = prepare(&repo.dir(), &repo.scratch(), &closure).expect("prepare twice");
    let dropped_path = dropped.path().to_path_buf();
    assert_ne!(
        explicit_path, dropped_path,
        "each candidate gets a fresh worktree"
    );
    assert_eq!(
        explicit.candidate(),
        dropped.candidate(),
        "same inputs, same record"
    );
    assert_eq!(repo.worktrees(), worktrees + 2);

    explicit.remove().expect("remove");
    drop(dropped);
    assert!(!explicit_path.exists());
    assert!(!dropped_path.exists());
    assert_eq!(repo.worktrees(), worktrees);
}

#[test]
fn denied_scratch_leaves_no_trace() {
    let repo = Repo::new();
    let m0 = repo.commit(None, &[put("100644", "README", b"r\n")]);
    let feature = repo.commit(Some(&m0), &[put("100644", "README", b"r2\n")]);
    repo.set_main(&m0);
    let change = repo.change(&feature, &[]);
    let closure = resolve(
        &Memory::with(&[&change]),
        &repo.target(&m0),
        &[change.id().clone()],
    )
    .expect("closure");
    // A regular file where the scratch directory should be: nothing can be created under it.
    let blocked = repo.root.join("blocked");
    std::fs::write(&blocked, b"not a directory").expect("blocker");
    let before = repo.authority();
    let worktrees = repo.worktrees();

    let error = prepare(&repo.dir(), &blocked, &closure).expect_err("denied");
    assert!(matches!(error, Error::Command { .. }), "{error:?}");
    assert_eq!(repo.worktrees(), worktrees);
    assert_eq!(repo.authority(), before);
    assert_eq!(read(&blocked), b"not a directory");
}

#[test]
fn object_format_mismatch_is_refused() {
    let repo = Repo::new();
    let m0 = repo.commit(None, &[put("100644", "README", b"r\n")]);
    let feature = repo.commit(Some(&m0), &[put("100644", "README", b"r2\n")]);
    repo.set_main(&m0);
    let change = repo.change(&feature, &[]);
    let closure = resolve(
        &Memory::with(&[&change]),
        &repo.target(&m0),
        &[change.id().clone()],
    )
    .expect("closure");
    let sha256 = Repo::new();
    sha256.git(
        &[
            "init",
            "--quiet",
            "--object-format=sha256",
            "--bare",
            "../other",
        ],
        b"",
    );
    let other = sha256.root.join("other");
    let reader = GitCli::open(&other).expect("open sha256");
    assert_ne!(reader.format() as u8, 1);
    drop(reader);
    assert!(matches!(
        prepare(&other, &sha256.scratch(), &closure),
        Err(Error::FormatMismatch)
    ));
}

#[test]
fn planning_alone_gives_the_same_candidate_and_no_worktree() {
    let repo = Repo::new();
    let m0 = repo.commit(None, &[put("100644", "a.txt", b"a0\n")]);
    let first = repo.commit(Some(&m0), &[put("100644", "a.txt", b"a1\n")]);
    let second = repo.commit(Some(&first), &[put("100644", "b.txt", b"b1\n")]);
    repo.set_main(&m0);
    let a = repo.change(&first, &[]);
    let b = repo.change(&second, &[&a]);
    let closure = resolve(
        &Memory::with(&[&a, &b]),
        &repo.target(&m0),
        &[b.id().clone()],
    )
    .expect("closure");
    let before = (repo.authority(), repo.git(&["count-objects"], b""));

    let planned = plan_candidate(&repo.dir(), &closure).expect("plan");
    assert_eq!(
        (repo.authority(), repo.git(&["count-objects"], b"")),
        before,
        "planning wrote nothing"
    );
    assert_eq!(repo.worktrees(), 1);
    assert_eq!(hex(&planned.tree), repo.tree(&second));

    let worktree = prepare(&repo.dir(), &repo.scratch(), &closure).expect("prepare");
    assert_eq!(worktree.candidate(), &planned);
    worktree.remove().expect("remove");
}

/// Removal waits for a registration in progress, held open here at the point
/// where Git has created another worktree's `commondir` but not written it.
#[test]
fn removal_waits_for_a_half_written_registration() {
    let repo = Repo::new();
    let m0 = repo.commit(None, &[put("100644", "a.txt", b"a0\n")]);
    let feature = repo.commit(Some(&m0), &[put("100644", "a.txt", b"a1\n")]);
    repo.set_main(&m0);
    let change = repo.change(&feature, &[]);
    let closure = resolve(
        &Memory::with(&[&change]),
        &repo.target(&m0),
        &[change.id().clone()],
    )
    .expect("closure");
    let worktree = prepare(&repo.dir(), &repo.scratch(), &closure).expect("prepare");

    let git_dir = repo.dir().join(".git");
    let lock = std::fs::File::options()
        .append(true)
        .open(git_dir.join("continuum-worktree.lock"))
        .expect("lock file");
    lock.lock().expect("lock");
    let other = git_dir.join("worktrees").join("other");
    std::fs::create_dir(&other).expect("registration");
    let gitdir = repo.scratch().join("other").join(".git");
    std::fs::write(
        other.join("gitdir"),
        gitdir.to_str().expect("UTF-8").replace('\\', "/"),
    )
    .expect("gitdir");
    std::fs::write(other.join("HEAD"), &m0).expect("HEAD");
    std::fs::write(other.join("commondir"), b"").expect("commondir");

    let removal = std::thread::spawn(move || worktree.remove());
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(!removal.is_finished(), "removal must wait for the lock");
    std::fs::write(other.join("commondir"), b"../..\n").expect("commondir");
    lock.unlock().expect("unlock");
    removal.join().expect("join").expect("remove");
}

/// `git worktree add` and `remove` read every registered worktree's files, so
/// unserialized ones fail on each other's half-written registrations.
#[test]
fn concurrent_candidates_in_one_repository_do_not_race() {
    const THREADS: usize = 8;
    const ROUNDS: usize = 25;
    let repo = Repo::new();
    let m0 = repo.commit(None, &[put("100644", "a.txt", b"a0\n")]);
    let feature = repo.commit(Some(&m0), &[put("100644", "a.txt", b"a1\n")]);
    repo.set_main(&m0);
    let change = repo.change(&feature, &[]);
    let closure = resolve(
        &Memory::with(&[&change]),
        &repo.target(&m0),
        &[change.id().clone()],
    )
    .expect("closure");

    std::thread::scope(|scope| {
        for _ in 0..THREADS {
            scope.spawn(|| {
                for round in 0..ROUNDS {
                    let worktree = prepare(&repo.dir(), &repo.scratch(), &closure)
                        .unwrap_or_else(|e| panic!("prepare, round {round}: {e}"));
                    worktree
                        .remove()
                        .unwrap_or_else(|e| panic!("remove, round {round}: {e}"));
                }
            });
        }
    });
    assert_eq!(repo.worktrees(), 1, "only the main worktree is left");
}
