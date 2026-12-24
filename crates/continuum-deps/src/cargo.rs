//! Adapter: observe Cargo metadata in a clean checkout pinned to a revision.
//!
//! Git stays the source authority, so the checkout is verified before and after
//! Cargo runs: `HEAD` must be the pinned revision and `git status` must report
//! nothing, untracked files included, since an untracked `src/bin/*.rs` would
//! change Cargo's target discovery. Cargo runs offline with `--no-deps`, so it
//! reads only manifests in the checkout and resolves no registry versions.
use crate::Error;
use crate::metadata::parse_with_root;
use crate::model::{Analyzer, Metadata, Snapshot};
use continuum_kernel::GitObjectId;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const ARGS: [&str; 5] = [
    "metadata",
    "--format-version",
    "1",
    "--no-deps",
    "--offline",
];

pub struct CargoMetadata {
    cargo: PathBuf,
}

impl CargoMetadata {
    /// `cargo` is the Cargo executable to run, for example from `$CARGO`.
    pub fn new(cargo: impl Into<PathBuf>) -> Self {
        Self {
            cargo: cargo.into(),
        }
    }

    /// Observe the workspace at the repository root of `checkout`, which must
    /// be a clean checkout of `revision`. Metadata Cargo cannot produce for that
    /// revision (no root manifest, or a manifest Cargo rejects) is recorded as
    /// [`Metadata::Absent`]; a checkout that is not exactly `revision` is an error.
    pub fn observe(&self, checkout: &Path, revision: &GitObjectId) -> Result<Snapshot, Error> {
        let top = PathBuf::from(git(checkout, &["rev-parse", "--show-toplevel"])?);
        ensure_head(&top, revision)?;
        ensure_clean(&top)?;
        let metadata = self.metadata(&top)?;
        // A switch to another clean commit while Cargo ran would pass the
        // cleanliness check, so the revision is checked again too.
        ensure_head(&top, revision).map_err(|_| Error::CheckoutModified)?;
        ensure_clean(&top).map_err(|_| Error::CheckoutModified)?;
        Ok(Snapshot {
            revision: revision.clone(),
            metadata,
        })
    }

    fn metadata(&self, top: &Path) -> Result<Metadata, Error> {
        let manifest = top.join("Cargo.toml");
        if !manifest.is_file() {
            return Ok(Metadata::Absent {
                reason: "no Cargo.toml at the repository root".to_owned(),
                analyzer: None,
            });
        }
        let version = text(
            self.cargo(top).arg("--version").output()?,
            "cargo --version",
        )?;
        let mut args: Vec<String> = ARGS.iter().map(|arg| (*arg).to_owned()).collect();
        args.extend(["--manifest-path".to_owned(), "Cargo.toml".to_owned()]);
        let analyzer = Analyzer {
            tool: "cargo".to_owned(),
            version,
            args,
        };
        let output = self
            .cargo(top)
            .args(ARGS)
            .arg("--manifest-path")
            .arg(&manifest)
            .output()?;
        if !output.status.success() {
            return Ok(Metadata::Absent {
                reason: format!("cargo metadata failed: {}", stderr(&output)),
                analyzer: Some(analyzer),
            });
        }
        let json = String::from_utf8(output.stdout)
            .map_err(|_| Error::Metadata("non-UTF-8 cargo metadata".to_owned()))?;
        let (root, workspace) = parse_with_root(&json)?;
        if !same_dir(&root, top)? {
            return Ok(Metadata::Absent {
                reason: "the root manifest belongs to a workspace outside the repository"
                    .to_owned(),
                analyzer: Some(analyzer),
            });
        }
        Ok(Metadata::Observed {
            analyzer,
            workspace,
        })
    }

    /// Cargo with no inherited build configuration: every `CARGO_*` variable
    /// but `CARGO_HOME` is cleared, and so are toolchain and rustc overrides.
    fn cargo(&self, top: &Path) -> Command {
        let mut command = Command::new(&self.cargo);
        for (key, _) in std::env::vars_os() {
            let Some(key) = key.to_str() else { continue };
            let inherited =
                (key.starts_with("CARGO_") && key != "CARGO_HOME") || RUST_OVERRIDES.contains(&key);
            if inherited {
                command.env_remove(key);
            }
        }
        command
            .current_dir(top)
            .env("CARGO_NET_OFFLINE", "true")
            .stdin(Stdio::null());
        command
    }
}

fn ensure_head(top: &Path, revision: &GitObjectId) -> Result<(), Error> {
    let head = git(top, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    let expected = hex(revision);
    if head != expected {
        return Err(Error::RevisionMismatch {
            expected,
            actual: head,
        });
    }
    Ok(())
}

const RUST_OVERRIDES: [&str; 6] = [
    "CARGO",
    "RUSTUP_TOOLCHAIN",
    "RUSTC",
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "RUSTFLAGS",
];

/// The work tree must hold exactly `HEAD`: no changes, untracked files,
/// ignored files Cargo could discover (only a top-level `target/` is allowed),
/// files in a submodule, or index entries marked assume-unchanged or skip-worktree, which hide edits
/// and sparse paths from `git status`.
fn ensure_clean(top: &Path) -> Result<(), Error> {
    ensure_status_clean(top)?;
    ensure_no_submodule_files(top)?;
    let ignored = git(
        top,
        &[
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
        ],
    )?;
    let unexpected: Vec<&str> = ignored.lines().filter(|line| *line != "target/").collect();
    if !unexpected.is_empty() {
        return Err(Error::DirtyCheckout(format!(
            "ignored: {}",
            unexpected.join("\n")
        )));
    }
    let tagged = git_bytes(top, &["ls-files", "-v", "-z"])?;
    let hidden = tagged.split(|byte| *byte == 0).filter(
        |entry| matches!(entry.first(), Some(tag) if tag.is_ascii_lowercase() || *tag == b'S'),
    );
    let hidden: Vec<String> = hidden
        .map(|entry| String::from_utf8_lossy(entry).into_owned())
        .collect();
    if !hidden.is_empty() {
        return Err(Error::DirtyCheckout(format!(
            "hidden by index flags: {}",
            hidden.join("\n")
        )));
    }
    Ok(())
}

/// `git status` does not look into submodules here, so none may hold files. It
/// would run programs that a submodule's own configuration names, and Cargo may
/// have run code from the checkout that wrote one.
fn ensure_no_submodule_files(top: &Path) -> Result<(), Error> {
    let staged = git_bytes(top, &["ls-files", "--stage", "-z"])?;
    let links = staged.split(|byte| *byte == 0);
    for link in links.filter(|entry| entry.starts_with(b"160000 ")) {
        let link = String::from_utf8_lossy(link);
        let path = link.split_once('\t').map_or("", |(_, path)| path);
        let filled = match std::fs::read_dir(top.join(path)) {
            Ok(mut entries) => entries.next().is_some(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(e.into()),
        };
        // A name that is not UTF-8 would be looked for in the wrong place.
        if filled || path.contains(char::REPLACEMENT_CHARACTER) {
            return Err(Error::DirtyCheckout(format!("submodule: {path}")));
        }
    }
    Ok(())
}

fn ensure_status_clean(top: &Path) -> Result<(), Error> {
    let status = git(
        top,
        &[
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
            "--ignore-submodules=dirty",
        ],
    )?;
    if status.is_empty() {
        return Ok(());
    }
    Err(Error::DirtyCheckout(status))
}

fn git_output(dir: &Path, args: &[&str]) -> Result<Output, Error> {
    let mut command = Command::new("git");
    continuum_git::clear_ambient_env(&mut command);
    let output = command
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .output()?;
    if !output.status.success() {
        return Err(Error::Git(stderr(&output)));
    }
    Ok(output)
}

fn git(dir: &Path, args: &[&str]) -> Result<String, Error> {
    text(git_output(dir, args)?, "git")
}

fn git_bytes(dir: &Path, args: &[&str]) -> Result<Vec<u8>, Error> {
    Ok(git_output(dir, args)?.stdout)
}

fn text(output: Output, what: &str) -> Result<String, Error> {
    if !output.status.success() {
        return Err(Error::Metadata(format!("{what}: {}", stderr(&output))));
    }
    let text = String::from_utf8(output.stdout)
        .map_err(|_| Error::Metadata(format!("{what}: non-UTF-8 output")))?;
    Ok(text.trim_end_matches(['\n', '\r']).to_owned())
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).trim().to_owned()
}

fn same_dir(a: &Path, b: &Path) -> Result<bool, Error> {
    Ok(std::fs::canonicalize(a)? == std::fs::canonicalize(b)?)
}

fn hex(id: &GitObjectId) -> String {
    id.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
}
