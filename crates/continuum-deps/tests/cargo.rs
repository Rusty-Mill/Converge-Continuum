//! End to end: a Rusty Mill-shaped workspace in a real Git repository, one
//! commit imported with `continuum-git`, Cargo metadata observed with the real
//! `cargo` at both pinned revisions, and every changed path traced to members.
use continuum_deps::{
    CargoMetadata, DepKind, Error, Evidence, Metadata, PathClass, Reason, Side, Snapshot, Source,
    Status, attribute,
};
use continuum_git::{GitCli, import_commit};
use continuum_kernel::GitObjectId;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Repo {
    dir: PathBuf,
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Repo {
    fn new() -> Self {
        let name = format!(
            "continuum-deps-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        );
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("repo dir");
        let repo = Self { dir };
        repo.git(&["init", "--quiet", "--object-format=sha1", "."]);
        repo
    }

    fn git(&self, args: &[&str]) -> String {
        let mut command = Command::new("git");
        continuum_git::clear_ambient_env(&mut command);
        let output = command
            .current_dir(&self.dir)
            .args(["-c", "commit.gpgSign=false", "-c", "core.autocrlf=false"])
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", self.dir.join(".git/no-global-config"))
            .env("GIT_AUTHOR_NAME", "Ada Agent")
            .env("GIT_AUTHOR_EMAIL", "ada@example.invalid")
            .env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .env("GIT_COMMITTER_NAME", "Ada Agent")
            .env("GIT_COMMITTER_EMAIL", "ada@example.invalid")
            .env("GIT_COMMITTER_DATE", "1700000000 +0000")
            .output()
            .expect("spawn git");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .expect("utf-8")
            .trim_end()
            .to_owned()
    }

    fn write(&self, path: &str, bytes: &[u8]) {
        let path = self.dir.join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        std::fs::write(path, bytes).expect("write");
    }

    fn remove(&self, path: &str) {
        std::fs::remove_file(self.dir.join(path)).expect("remove");
    }

    fn commit(&self, message: &str) -> GitObjectId {
        self.git(&["add", "--all"]);
        self.git(&["commit", "--quiet", "--allow-empty", "-m", message]);
        self.head()
    }

    fn head(&self) -> GitObjectId {
        GitObjectId::from_hex(1, &self.git(&["rev-parse", "HEAD"])).expect("head")
    }

    fn checkout(&self, revision: &GitObjectId) {
        self.git(&["checkout", "--quiet", "--detach", &hex(revision)]);
    }
}

fn hex(id: &GitObjectId) -> String {
    id.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

fn cargo() -> CargoMetadata {
    CargoMetadata::new(option_env!("CARGO").unwrap_or("cargo"))
}

fn manifest(name: &str, extra: &str) -> Vec<u8> {
    format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n{extra}")
        .into_bytes()
}

/// Virtual workspace with a glob member list, a build script, a feature-gated
/// optional dependency, a platform-gated dependency and a dev-only test kit.
fn rusty_mill_shaped(repo: &Repo) {
    repo.write(
        "Cargo.toml",
        b"[workspace]\nmembers = [\"crates/*\"]\nresolver = \"3\"\n",
    );
    repo.write("docs/architecture.md", b"# Mill\n");
    repo.write(
        "crates/mill-core/Cargo.toml",
        &manifest(
            "mill-core",
            "build = \"build.rs\"\n\n[features]\nsimd = [\"dep:mill-simd\"]\n\n\
             [dependencies]\nmill-simd = { path = \"../mill-simd\", optional = true }\n\n\
             [target.'cfg(windows)'.dependencies]\nmill-sys = { path = \"../mill-sys\" }\n\n\
             [dev-dependencies]\nmill-kit = { path = \"../mill-kit\" }\n",
        ),
    );
    repo.write("crates/mill-core/build.rs", b"fn main() {}\n");
    repo.write("crates/mill-core/src/lib.rs", b"pub fn core() {}\n");
    repo.write("crates/mill-simd/Cargo.toml", &manifest("mill-simd", ""));
    repo.write("crates/mill-simd/src/lib.rs", b"");
    repo.write("crates/mill-sys/Cargo.toml", &manifest("mill-sys", ""));
    repo.write("crates/mill-sys/src/lib.rs", b"");
    repo.write(
        "crates/mill-cli/Cargo.toml",
        &manifest(
            "mill-cli",
            "\n[dependencies]\nmill-core = { path = \"../mill-core\" }\n",
        ),
    );
    repo.write("crates/mill-cli/src/main.rs", b"fn main() {}\n");
    repo.write("crates/mill-kit/Cargo.toml", &manifest("mill-kit", ""));
    repo.write("crates/mill-kit/src/lib.rs", b"mod util;\n");
    repo.write("crates/mill-kit/src/util.rs", b"\n");
}

struct Traced {
    evidence: Evidence,
    base: GitObjectId,
    result: GitObjectId,
}

fn trace(repo: &Repo, base: &GitObjectId, result: &GitObjectId) -> Traced {
    let mut reader = GitCli::open(&repo.dir).expect("open");
    let imported =
        import_commit(&mut reader, "repo:rusty-mill-fixture", result, &[]).expect("import");
    assert_eq!(&imported.change.base.revision, base);
    repo.checkout(base);
    let base_snapshot = cargo().observe(&repo.dir, base).expect("observe base");
    repo.checkout(result);
    let result_snapshot = cargo().observe(&repo.dir, result).expect("observe result");
    let evidence = attribute(
        base_snapshot,
        result_snapshot,
        &imported.change.modifications,
    );
    Traced {
        evidence,
        base: base.clone(),
        result: result.clone(),
    }
}

fn impacted(evidence: &Evidence, side: Side) -> BTreeMap<&str, Status> {
    evidence
        .impacts
        .iter()
        .filter(|impact| impact.side == side)
        .map(|impact| (impact.package.as_str(), impact.status))
        .collect()
}

fn classes(evidence: &Evidence, side: Side) -> Vec<(String, PathClass, Option<String>)> {
    evidence
        .paths
        .iter()
        .filter(|p| p.side == side)
        .map(|p| {
            (
                String::from_utf8_lossy(p.path.as_bytes()).into_owned(),
                p.class.clone(),
                p.package.clone(),
            )
        })
        .collect()
}

#[test]
fn rusty_mill_shaped_change_is_traced_end_to_end() {
    let repo = Repo::new();
    rusty_mill_shaped(&repo);
    let base = repo.commit("base");
    repo.write("crates/mill-core/build.rs", b"fn main() { println!(); }\n");
    repo.write("crates/mill-simd/src/lib.rs", b"pub fn fast() {}\n");
    repo.remove("crates/mill-kit/src/util.rs");
    repo.write("crates/mill-kit/src/helpers.rs", b"\n");
    repo.write("crates/mill-cli/assets/logo.png", b"\x89PNG\r\n\x1a\n\0\0");
    repo.write("docs/architecture.md", b"# Mill v2\n");
    let result = repo.commit("change");
    let Traced {
        evidence,
        base,
        result,
    } = trace(&repo, &base, &result);

    assert_eq!(evidence.base.revision, base);
    assert_eq!(evidence.result.revision, result);
    let Metadata::Observed {
        analyzer,
        workspace,
    } = &evidence.result.metadata
    else {
        panic!("metadata observed");
    };
    assert_eq!(analyzer.tool, "cargo");
    assert!(
        analyzer.version.starts_with("cargo "),
        "{}",
        analyzer.version
    );
    assert!(analyzer.args.iter().any(|a| a == "--no-deps"));
    let core = workspace.member("mill-core").expect("core");
    assert_eq!(
        core.features.get("simd"),
        Some(&vec!["dep:mill-simd".to_owned()])
    );
    let sys = core
        .dependencies
        .iter()
        .find(|d| d.name == "mill-sys")
        .expect("sys");
    assert_eq!(sys.platform.as_deref(), Some("cfg(windows)"));
    assert_eq!(sys.source, Source::Member("mill-sys".to_owned()));

    let owned = |p: &str| Some(p.to_owned());
    assert_eq!(
        classes(&evidence, Side::Result),
        [
            (
                "crates/mill-cli/assets/logo.png".to_owned(),
                PathClass::Contained,
                owned("mill-cli")
            ),
            (
                "crates/mill-core/build.rs".to_owned(),
                PathClass::BuildScript,
                owned("mill-core")
            ),
            (
                "crates/mill-kit/src/helpers.rs".to_owned(),
                PathClass::Contained,
                owned("mill-kit")
            ),
            (
                "crates/mill-simd/src/lib.rs".to_owned(),
                PathClass::TargetRoot("mill_simd".to_owned()),
                owned("mill-simd")
            ),
            ("docs/architecture.md".to_owned(), PathClass::Unowned, None),
        ]
    );
    let deleted: Vec<_> = classes(&evidence, Side::Base)
        .into_iter()
        .filter(|(path, ..)| path.ends_with("util.rs"))
        .collect();
    assert_eq!(
        deleted,
        [(
            "crates/mill-kit/src/util.rs".to_owned(),
            PathClass::Contained,
            owned("mill-kit")
        )]
    );

    let found = impacted(&evidence, Side::Result);
    assert_eq!(
        found,
        BTreeMap::from([
            ("mill-cli", Status::Inferred),
            ("mill-core", Status::Observed),
            ("mill-kit", Status::Inferred),
            ("mill-simd", Status::Observed),
        ])
    );
    // mill-core is reached by its build script and, as a hint, by the
    // feature-gated optional edge and the dev-only test kit.
    let core = evidence
        .impacts
        .iter()
        .find(|i| i.side == Side::Result && i.package == "mill-core")
        .expect("core impact");
    let gated = Reason::ReverseDependency {
        dependency: "mill-simd".to_owned(),
        kind: DepKind::Normal,
        edge: Status::Inferred,
    };
    assert!(core.reasons.contains(&gated), "{:?}", core.reasons);
    assert!(!found.contains_key("mill-sys"));

    // Observation reads only: the checkout is clean and Cargo wrote no lockfile.
    assert_eq!(
        repo.git(&["status", "--porcelain", "--untracked-files=all"]),
        ""
    );
    assert!(!repo.dir.join("Cargo.lock").exists());
}

#[test]
fn checkout_must_be_the_pinned_revision_and_clean() {
    let repo = Repo::new();
    rusty_mill_shaped(&repo);
    let first = repo.commit("first");
    repo.write("docs/architecture.md", b"# Next\n");
    let second = repo.commit("second");

    match cargo().observe(&repo.dir, &first) {
        Err(Error::RevisionMismatch { expected, actual }) => {
            assert_eq!((expected, actual), (hex(&first), hex(&second)));
        }
        other => panic!("expected a revision mismatch, got {other:?}"),
    }
    repo.write("crates/mill-cli/src/bin/extra.rs", b"fn main() {}\n");
    assert!(matches!(
        cargo().observe(&repo.dir, &second),
        Err(Error::DirtyCheckout(status)) if status.contains("extra.rs")
    ));
    repo.remove("crates/mill-cli/src/bin/extra.rs");
    repo.write("crates/mill-core/src/lib.rs", b"// edited\n");
    assert!(matches!(
        cargo().observe(&repo.dir, &second),
        Err(Error::DirtyCheckout(_))
    ));
}

fn absent_reason(snapshot: Snapshot) -> String {
    match snapshot.metadata {
        Metadata::Absent { reason, .. } => reason,
        Metadata::Observed { .. } => panic!("expected absent metadata"),
    }
}

#[test]
fn missing_or_rejected_manifests_are_absent_metadata() {
    let repo = Repo::new();
    repo.write("README.md", b"no cargo here\n");
    let bare = repo.commit("no manifest");
    let snapshot = cargo().observe(&repo.dir, &bare).expect("observe");
    assert!(absent_reason(snapshot).contains("no Cargo.toml"));

    repo.write("Cargo.toml", b"[package\nname = ");
    let broken = repo.commit("broken manifest");
    let snapshot = cargo().observe(&repo.dir, &broken).expect("observe");
    let Metadata::Absent { analyzer, .. } = &snapshot.metadata else {
        panic!("expected absent metadata");
    };
    // Cargo ran, so its version and arguments stay with the absent snapshot.
    assert!(
        analyzer
            .as_ref()
            .is_some_and(|a| a.version.starts_with("cargo "))
    );
    assert!(absent_reason(snapshot).starts_with("cargo metadata failed"));
}

#[test]
fn ignored_files_and_hidden_index_entries_are_not_clean() {
    let repo = Repo::new();
    rusty_mill_shaped(&repo);
    repo.write(".gitignore", b"/target/\n");
    let head = repo.commit("base");
    repo.write("target/debug/junk", b"x");
    cargo()
        .observe(&repo.dir, &head)
        .expect("top-level target/ is allowed");

    repo.write(".git/info/exclude", b"secret.rs\n");
    repo.write("crates/mill-cli/src/bin/secret.rs", b"fn main() {}\n");
    assert!(matches!(
        cargo().observe(&repo.dir, &head),
        Err(Error::DirtyCheckout(status)) if status.contains("secret.rs")
    ));
    repo.remove("crates/mill-cli/src/bin/secret.rs");

    repo.git(&[
        "update-index",
        "--skip-worktree",
        "crates/mill-core/src/lib.rs",
    ]);
    repo.write("crates/mill-core/src/lib.rs", b"// hidden edit\n");
    assert!(matches!(
        cargo().observe(&repo.dir, &head),
        Err(Error::DirtyCheckout(status)) if status.contains("mill-core/src/lib.rs")
    ));
}

#[test]
fn targets_outside_members_vendored_and_patched_crates_are_traced() {
    let repo = Repo::new();
    repo.write(
        "Cargo.toml",
        b"[workspace]\nmembers = [\"a\", \"b\", \"p\"]\nexclude = [\"vendor/c\"]\n\
          resolver = \"3\"\n\n[patch.crates-io]\np = { path = \"p\" }\n",
    );
    repo.write(
        "a/Cargo.toml",
        &manifest(
            "a",
            "\n[[bin]]\nname = \"tool\"\npath = \"../shared/tool.rs\"\n\n\
             [dependencies]\nc = { path = \"../vendor/c\" }\n",
        ),
    );
    repo.write("a/src/lib.rs", b"");
    repo.write("shared/tool.rs", b"fn main() {}\n");
    repo.write("vendor/c/Cargo.toml", &manifest("c", ""));
    repo.write("vendor/c/src/lib.rs", b"");
    repo.write(
        "b/Cargo.toml",
        &manifest("b", "\n[dependencies]\np = \"0.1\"\n"),
    );
    repo.write("b/src/lib.rs", b"");
    repo.write("p/Cargo.toml", &manifest("p", ""));
    repo.write("p/src/lib.rs", b"");
    let base = repo.commit("base");
    repo.write("shared/tool.rs", b"fn main() { println!(); }\n");
    repo.write("vendor/c/src/lib.rs", b"pub fn c() {}\n");
    repo.write("p/src/lib.rs", b"pub fn p() {}\n");
    let result = repo.commit("change");
    let Traced { evidence, .. } = trace(&repo, &base, &result);

    let owned = |p: &str| Some(p.to_owned());
    assert_eq!(
        classes(&evidence, Side::Result),
        [
            (
                "p/src/lib.rs".to_owned(),
                PathClass::TargetRoot("p".to_owned()),
                owned("p")
            ),
            (
                "shared/tool.rs".to_owned(),
                PathClass::TargetRoot("tool".to_owned()),
                owned("a")
            ),
            (
                "vendor/c/src/lib.rs".to_owned(),
                PathClass::PathDependency("vendor/c".to_owned()),
                None
            ),
        ]
    );
    let found = impacted(&evidence, Side::Result);
    assert_eq!(
        found,
        BTreeMap::from([
            ("a", Status::Observed),
            // `[patch]` may redirect b's registry `p` to the member: a hint.
            ("b", Status::Inferred),
            ("p", Status::Observed),
        ])
    );
    assert!(!evidence.has_unknown());
}

#[test]
fn observing_a_subdirectory_uses_the_repository_root() {
    let repo = Repo::new();
    rusty_mill_shaped(&repo);
    let head = repo.commit("base");
    let from_root = cargo().observe(&repo.dir, &head).expect("root");
    let nested: &Path = &repo.dir.join("crates/mill-core");
    let from_nested = cargo().observe(nested, &head).expect("nested");
    assert_eq!(from_root, from_nested);
}

/// Cargo can run code from the checkout, and that code can leave a repository
/// whose configuration names a program for Git to start.
#[cfg(unix)]
#[test]
fn a_filled_submodule_is_refused_without_running_its_programs() {
    use std::os::unix::fs::PermissionsExt;
    let repo = Repo::new();
    rusty_mill_shaped(&repo);
    let pinned = repo.commit("base");
    let link = format!("160000,{},vendor", hex(&pinned));
    repo.git(&["update-index", "--add", "--cacheinfo", &link]);
    repo.git(&["commit", "--quiet", "-m", "link"]);
    let head = repo.head();
    std::fs::create_dir(repo.dir.join("vendor")).expect("vendor");
    cargo().observe(&repo.dir, &head).expect("an empty one");

    let ran = repo.dir.join(".git/ran");
    let program = repo.dir.join(".git/program");
    let script = format!("#!/bin/sh\necho ran >> '{}'\ncat\n", ran.display());
    std::fs::write(&program, script).expect("program");
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).expect("mode");
    let program = program.to_str().expect("utf-8");
    repo.git(&["clone", "--quiet", ".", "vendor"]);
    repo.git(&["-C", "vendor", "checkout", "--quiet", &hex(&pinned)]);
    repo.git(&["-C", "vendor", "config", "core.fsmonitor", program]);
    let refused = cargo().observe(&repo.dir, &head);
    assert!(matches!(refused, Err(Error::DirtyCheckout(why)) if why.contains("vendor")));
    assert!(!ran.exists(), "the submodule's program ran");
}
