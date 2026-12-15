//! Ambient repository-scoped Git variables (as a hook, linked worktree or
//! `git -c` caller exports them) must not change what `CargoMetadata::observe`
//! reads from a checkout. Its own test binary, holding one test, because it
//! changes the process environment: do not add a second `#[test]` here.
use continuum_deps::CargoMetadata;
use continuum_kernel::GitObjectId;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Repo {
    dir: PathBuf,
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Repo {
    /// A one-package Cargo workspace, committed, built with a cleared
    /// environment, so `observe` runs the real `cargo metadata`.
    fn new(name: &str, readme: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("continuum-deps-env-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("repo dir");
        let repo = Self { dir };
        repo.git(&["init", "--quiet", "--object-format=sha1", "."]);
        let manifest =
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n");
        std::fs::write(repo.dir.join("Cargo.toml"), manifest).expect("manifest");
        std::fs::create_dir_all(repo.dir.join("src")).expect("src");
        std::fs::write(repo.dir.join("src/lib.rs"), "").expect("lib");
        std::fs::write(repo.dir.join("README"), readme).expect("write");
        repo.git(&["add", "--all"]);
        repo.git(&["commit", "--quiet", "-m", name]);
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

    fn head(&self) -> GitObjectId {
        GitObjectId::from_hex(1, &self.git(&["rev-parse", "HEAD"])).expect("head")
    }
}

/// Location variables point at `decoy`, whose `HEAD` differs; alternates point
/// at its object store, which only adds objects (set for completeness). The `-c` and
/// `GIT_CONFIG_COUNT` variables each set `core.fileMode=false`, which would hide
/// an exec-bit change from `git status`. `GIT_CONFIG` only affects the
/// `git config` command, which `observe` never runs: set for completeness.
fn point_git_env_at(decoy: &Path) {
    let git_dir = decoy.join(".git");
    let config = decoy.join("hostile.config");
    std::fs::write(&config, "[core]\n\tfileMode = false\n").expect("config");
    let vars: [(&str, OsString); 11] = [
        ("GIT_DIR", git_dir.clone().into()),
        ("GIT_WORK_TREE", decoy.into()),
        ("GIT_COMMON_DIR", git_dir.clone().into()),
        ("GIT_OBJECT_DIRECTORY", git_dir.join("objects").into()),
        (
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            git_dir.join("objects").into(),
        ),
        ("GIT_INDEX_FILE", git_dir.join("index").into()),
        ("GIT_CONFIG", config.into()),
        ("GIT_CONFIG_PARAMETERS", "'core.fileMode'='false'".into()),
        ("GIT_CONFIG_COUNT", "1".into()),
        ("GIT_CONFIG_KEY_0", "core.fileMode".into()),
        ("GIT_CONFIG_VALUE_0", "false".into()),
    ];
    for (name, value) in vars {
        // SAFETY: this binary holds a single test, so no other thread reads
        // or writes the environment concurrently.
        unsafe { std::env::set_var(name, value) };
    }
}

#[test]
fn observe_ignores_ambient_git_environment() {
    let cargo = CargoMetadata::new(option_env!("CARGO").unwrap_or("cargo"));
    let repo = Repo::new("named", "named checkout\n");
    let head = repo.head();
    let clean = cargo.observe(&repo.dir, &head).expect("clean observe");
    assert!(
        matches!(clean.metadata, continuum_deps::Metadata::Observed { .. }),
        "fixture must run cargo metadata: {clean:?}"
    );

    let decoy = Repo::new("decoy", "decoy checkout\n");
    point_git_env_at(&decoy.dir);
    let hostile = cargo.observe(&repo.dir, &head).expect("hostile observe");
    assert_eq!(hostile, clean);
    assert_dirty_mode_is_seen(&cargo, &repo, &head);
}

/// An exec-bit change must still make the checkout dirty. Unix only: Git on
/// Windows already sets `core.fileMode=false`, so modes never count there.
#[cfg(unix)]
fn assert_dirty_mode_is_seen(cargo: &CargoMetadata, repo: &Repo, head: &GitObjectId) {
    use std::os::unix::fs::PermissionsExt;
    let readme = repo.dir.join("README");
    std::fs::set_permissions(&readme, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let result = cargo.observe(&repo.dir, head);
    assert!(
        matches!(result, Err(continuum_deps::Error::DirtyCheckout(_))),
        "ambient config hid a mode change: {result:?}"
    );
}

#[cfg(not(unix))]
fn assert_dirty_mode_is_seen(_: &CargoMetadata, _: &Repo, _: &GitObjectId) {}
