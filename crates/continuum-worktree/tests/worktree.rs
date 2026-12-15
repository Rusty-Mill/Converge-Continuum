//! The worktree adapter against real Git repositories built with plumbing, so
//! modes, symlinks and path bytes do not depend on the host filesystem.
use continuum_closure::{ClosureError, Target, resolve};
use continuum_git::{GitCli, ObjectReader, hex, import_commit};
use continuum_kernel::{
    ChangeId, Dependency, DependencyKind, FileMode, FileState, GitObjectId, GitPath, Modification,
    PublishedChange,
};
use continuum_store::{ChangeStore, Publication, StoreError};
use continuum_worktree::{BaseCheck, Error, Structural, check_expected_base, prepare};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

const KEY: &str = "repo:worktree-fixture";
static NEXT: AtomicUsize = AtomicUsize::new(0);

/// One fixture path: mode, path and bytes; `None` bytes deletes it.
type File<'a> = (&'static str, &'a str, Option<&'a [u8]>);

fn put<'a>(mode: &'static str, path: &'a str, bytes: &'a [u8]) -> File<'a> {
    (mode, path, Some(bytes))
}

fn del(path: &str) -> File<'_> {
    ("100644", path, None)
}

/// A non-bare repository whose `main` is built with plumbing through a private
/// index, plus a scratch directory for candidates. Both are removed on drop.
struct Repo {
    root: PathBuf,
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Repo {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "cc-worktree-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("repo")).expect("repo dir");
        std::fs::create_dir_all(root.join("scratch")).expect("scratch dir");
        let repo = Self { root };
        repo.git(
            &["init", "--quiet", "--object-format=sha1", "-b", "main", "."],
            b"",
        );
        repo
    }

    fn dir(&self) -> PathBuf {
        self.root.join("repo")
    }

    fn scratch(&self) -> PathBuf {
        self.root.join("scratch")
    }

    /// Git in the main repository, building commits through a private index.
    fn git(&self, args: &[&str], input: &[u8]) -> String {
        let index = self.root.join("fixture.index");
        run(&self.dir(), args, input, Some(&index)).unwrap_or_else(|e| panic!("git {args:?}: {e}"))
    }

    fn blob(&self, bytes: &[u8]) -> String {
        self.git(&["hash-object", "-w", "--no-filters", "--stdin"], bytes)
    }

    /// Commit `files` (mode, path, bytes; `None` bytes deletes) on `parent`.
    fn commit(&self, parent: Option<&str>, files: &[File]) -> String {
        match parent {
            Some(parent) => self.git(&["read-tree", parent], b""),
            None => self.git(&["read-tree", "--empty"], b""),
        };
        let mut info = Vec::new();
        for (_, path, _) in files.iter().filter(|f| f.2.is_none()) {
            info.extend_from_slice(b"0 0000000000000000000000000000000000000000\t");
            info.extend_from_slice(path.as_bytes());
            info.push(0);
        }
        for (mode, path, bytes) in files {
            if let Some(bytes) = bytes {
                let blob = self.blob(bytes);
                info.extend_from_slice(format!("{mode} {blob}\t{path}").as_bytes());
                info.push(0);
            }
        }
        self.git(&["update-index", "-z", "--index-info"], &info);
        let tree = self.git(&["write-tree"], b"");
        let mut args = vec!["commit-tree", tree.as_str(), "-m", "fixture"];
        if let Some(parent) = parent {
            args.extend(["-p", parent]);
        }
        self.git(&args, b"")
    }

    fn set_main(&self, commit: &str) {
        self.git(&["update-ref", "refs/heads/main", commit], b"");
    }

    fn tree(&self, commit: &str) -> String {
        self.git(&["rev-parse", &format!("{commit}^{{tree}}")], b"")
    }

    /// Refs, `HEAD`, the main index and work tree status: everything a
    /// candidate must leave alone.
    fn authority(&self) -> (String, String, String) {
        let status = run(
            &self.dir(),
            &["status", "--porcelain=v1", "--untracked-files=all"],
            b"",
            None,
        )
        .expect("status");
        (
            self.git(&["for-each-ref", "--format=%(refname) %(objectname)"], b""),
            self.git(&["symbolic-ref", "HEAD"], b""),
            status,
        )
    }

    fn worktrees(&self) -> usize {
        self.git(&["worktree", "list", "--porcelain"], b"")
            .lines()
            .filter(|line| line.starts_with("worktree "))
            .count()
    }

    fn oid(&self, hex: &str) -> GitObjectId {
        GitObjectId::from_hex(1, hex).expect("oid")
    }

    /// Import `commit` (against its first parent) as a published change.
    fn change(&self, commit: &str, deps: &[&PublishedChange]) -> PublishedChange {
        let mut reader = GitCli::open(&self.dir()).expect("open");
        let mut imported = import_commit(&mut reader, KEY, &self.oid(commit), &[]).expect("import");
        imported.change.dependencies = deps
            .iter()
            .map(|d| Dependency {
                change: d.id().clone(),
                kind: DependencyKind::Required,
            })
            .collect();
        imported.change.publish().expect("publish")
    }

    fn target(&self, revision: &str) -> Target {
        Target {
            repository: KEY.to_owned(),
            revision: self.oid(revision),
        }
    }
}

#[derive(Default)]
struct Memory(Mutex<BTreeMap<ChangeId, PublishedChange>>);

impl Memory {
    fn with(changes: &[&PublishedChange]) -> Self {
        let memory = Self::default();
        for change in changes {
            memory
                .0
                .lock()
                .expect("lock")
                .insert(change.id().clone(), (*change).clone());
        }
        memory
    }
}

impl ChangeStore for Memory {
    fn publish(&self, change: &PublishedChange) -> Result<Publication, StoreError> {
        self.0
            .lock()
            .expect("lock")
            .insert(change.id().clone(), change.clone());
        Ok(Publication::Created)
    }
    fn get(&self, id: &ChangeId) -> Result<Option<PublishedChange>, StoreError> {
        Ok(self.0.lock().expect("lock").get(id).cloned())
    }
}

/// `git` in `dir` with a cleared environment and fixed identity; `index` builds
/// commits without touching the repository's own index.
fn run(dir: &Path, args: &[&str], input: &[u8], index: Option<&Path>) -> Result<String, String> {
    let mut command = Command::new("git");
    continuum_git::clear_ambient_env(&mut command);
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    let mut child = command
        .current_dir(dir)
        .args(["-c", "core.autocrlf=false"])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", dir.join(".no-global-config"))
        .env("GIT_AUTHOR_NAME", "Ada Agent")
        .env("GIT_AUTHOR_EMAIL", "ada@example.invalid")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_NAME", "Ada Agent")
        .env("GIT_COMMITTER_EMAIL", "ada@example.invalid")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn git");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(input)
        .expect("stdin");
    let output = child.wait_with_output().expect("git output");
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned());
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_owned())
}

fn read(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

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
        assert_eq!(link, Path::new("assets/blob.bin"));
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
