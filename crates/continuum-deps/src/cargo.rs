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
        let head = git(&top, &["rev-parse", "--verify", "HEAD^{commit}"])?;
        let expected = hex(revision);
        if head != expected {
            return Err(Error::RevisionMismatch {
                expected,
                actual: head,
            });
        }
        ensure_clean(&top)?;
        let metadata = self.metadata(&top)?;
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
            });
        }
        let version = text(
            self.cargo(top).arg("--version").output()?,
            "cargo --version",
        )?;
        let output = self
            .cargo(top)
            .args(ARGS)
            .arg("--manifest-path")
            .arg(&manifest)
            .output()?;
        if !output.status.success() {
            return Ok(Metadata::Absent {
                reason: format!("cargo metadata failed: {}", stderr(&output)),
            });
        }
        let json = String::from_utf8(output.stdout)
            .map_err(|_| Error::Metadata("non-UTF-8 cargo metadata".to_owned()))?;
        let (root, workspace) = parse_with_root(&json)?;
        if !same_dir(&root, top)? {
            return Ok(Metadata::Absent {
                reason: "the root manifest belongs to a workspace outside the repository"
                    .to_owned(),
            });
        }
        let mut args: Vec<String> = ARGS.iter().map(|arg| (*arg).to_owned()).collect();
        args.extend(["--manifest-path".to_owned(), "Cargo.toml".to_owned()]);
        let analyzer = Analyzer {
            tool: "cargo".to_owned(),
            version,
            args,
        };
        Ok(Metadata::Observed {
            analyzer,
            workspace,
        })
    }

    fn cargo(&self, top: &Path) -> Command {
        let mut command = Command::new(&self.cargo);
        command
            .current_dir(top)
            .env("CARGO_NET_OFFLINE", "true")
            .stdin(Stdio::null());
        command
    }
}

fn ensure_clean(top: &Path) -> Result<(), Error> {
    let status = git(
        top,
        &[
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    )?;
    if status.is_empty() {
        return Ok(());
    }
    Err(Error::DirtyCheckout(status))
}

fn git(dir: &Path, args: &[&str]) -> Result<String, Error> {
    let output = Command::new("git")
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
    text(output, "git")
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
