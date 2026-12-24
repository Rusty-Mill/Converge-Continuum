//! What the operator's machine holds for a pilot, outside anybody's plan: whose
//! keys may sign one, and the one journal of each branch.

use crate::land::failed;
use crate::{Book, LandError, Plan};
use continuum_merge::Login;
use sha2::{Digest, Sha256};
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// What a signature is for, so one made for anything else does not count.
const NAMESPACE: &str = "converge-pilot";
const SIGNERS: &str = "/etc/converge-pilot/allowed_signers";
const ACTIVE: &str = "/etc/converge-pilot/active";
const KEYGEN: &str = "/usr/bin/ssh-keygen";
const TOOLCHAIN: &str = "/usr/local/lib/converge-pilot/toolchain/bin";
const BOOKS: &str = "/var/lib/converge-pilot";

/// A plan that its signer signed. Only [`Site::signed`] makes one, and
/// nothing lands without one. It keeps the site whose keys it was checked
/// against, so its journal cannot be another site's.
#[derive(Clone, Debug)]
pub struct Signed {
    plan: Plan,
    /// SHA-256 of the signed bytes, in hex.
    digest: String,
    site: Site,
}

impl Signed {
    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    /// Whether an administrator switched landing on for exactly this plan. A
    /// signature agrees to a plan; this starts it, and removing the file stops it.
    /// Who may write the file is checked each time, before it is read.
    pub fn active(&self) -> Result<(), SignError> {
        let path = &self.site.active;
        let inactive = || SignError::Inactive(path.clone(), self.digest.clone());
        path.parent().map_or(Ok(()), self.site.guard)?;
        match std::fs::symlink_metadata(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(inactive()),
            Err(e) => return Err(SignError::Io(path.clone(), e)),
            Ok(found) if !found.is_file() => return Err(SignError::Unprotected(path.clone())),
            Ok(_) => (self.site.guard)(path)?,
        }
        let kept = std::fs::read_to_string(path).map_err(|e| SignError::Io(path.clone(), e))?;
        // As `sha256sum` writes it: the digest, then the file's name.
        (kept.split_whitespace().next() == Some(&self.digest))
            .then_some(())
            .ok_or_else(inactive)
    }

    /// The one journal of the plan's branch. Its place follows from the
    /// repository and branch alone, so another plan for them meets the same one
    /// and is refused. Refused too unless the plan is active. The directory that holds the journals is never made here:
    /// if it is gone, so may be the record of an unfinished merge.
    pub fn book(self) -> Result<Book, LandError> {
        self.active().map_err(failed)?;
        owned(&self.site.books).map_err(failed)?;
        // GitHub ignores the case of a repository's name, but not a branch's.
        let repository = self.plan.repository.as_str().to_ascii_lowercase();
        let name = Sha256::digest(format!("{repository}\n{}", self.plan.branch.as_str()));
        let dir = self.site.books.join(format!("{name:x}"));
        if std::fs::symlink_metadata(&dir).is_ok() {
            owned(&dir).map_err(failed)?;
        }
        Book::open(&dir, self)
    }
}

/// Why a plan does not count as signed.
#[derive(Debug)]
pub enum SignError {
    Io(PathBuf, io::Error),
    Plan(crate::PlanError),
    /// Someone else could change who may sign, how that is checked, or which
    /// journal is used.
    Unprotected(PathBuf),
    /// No administrator activated the plan with this digest.
    Inactive(PathBuf, String),
    /// Root passes every check of who may write a file.
    Root,
    /// No valid signature of these exact bytes by this person.
    Unsigned(Login, String),
}

impl fmt::Display for SignError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(path, e) => write!(f, "{}: {e}", path.display()),
            Self::Plan(e) => write!(f, "{e}"),
            Self::Unprotected(path) => write!(
                f,
                "{} is a link, or people who should not can write it",
                path.display()
            ),
            Self::Inactive(path, digest) => write!(
                f,
                "not activated: {} does not hold {digest}",
                path.display()
            ),
            Self::Root => f.write_str("run this as an ordinary user, not as root"),
            Self::Unsigned(who, why) => write!(f, "not signed by {}: {why}", who.as_str()),
        }
    }
}

impl std::error::Error for SignError {}

/// Where a machine keeps both, and the program that checks signatures. Outside
/// this crate only [`Site::operator`] makes one.
#[derive(Clone, Debug)]
pub struct Site {
    pub(crate) signers: PathBuf,
    pub(crate) active: PathBuf,
    /// Whether only an administrator can change what is at a path.
    pub(crate) guard: fn(&Path) -> Result<(), SignError>,
    pub(crate) books: PathBuf,
    /// Whose `cargo` and `rustc` decide what counts as validated.
    pub(crate) toolchain: PathBuf,
    pub(crate) keygen: PathBuf,
}

impl Site {
    /// The fixed places on an operator's machine. No argument or variable moves
    /// them, so a second run finds the journal of the first. The keys and
    /// `ssh-keygen` must be root's, and so must all directories above the three.
    pub fn operator() -> Result<Self, SignError> {
        let site = Self {
            signers: SIGNERS.into(),
            active: ACTIVE.into(),
            guard: protected,
            books: BOOKS.into(),
            toolchain: TOOLCHAIN.into(),
            keygen: KEYGEN.into(),
        };
        if user()? == 0 {
            return Err(SignError::Root);
        }
        let above = site.books.ancestors().skip(1);
        let roots = site.signers.ancestors().chain(site.keygen.ancestors());
        let roots = roots.chain(site.toolchain.ancestors().skip(1));
        for path in roots.chain(above) {
            protected(path)?;
        }
        // The compiler loads its libraries and Cargo runs programs beside it.
        tree(
            site.toolchain.parent().unwrap_or(&site.toolchain),
            &protected,
        )?;
        owned(&site.books)?;
        Ok(site)
    }

    /// Read the plan at `path` and check that its signer signed exactly those
    /// bytes, in `<path>.sig`.
    pub fn signed(&self, path: &Path) -> Result<Signed, SignError> {
        let text = std::fs::read_to_string(path).map_err(|e| SignError::Io(path.into(), e))?;
        let plan = Plan::from_json(&text).map_err(SignError::Plan)?;
        self.verify(path, &text, &plan.signer)?;
        let site = self.clone();
        let digest = format!("{:x}", Sha256::digest(&text));
        Ok(Signed { plan, digest, site })
    }

    /// Whether a key of `who` signed `text`.
    fn verify(&self, path: &Path, text: &str, who: &Login) -> Result<(), SignError> {
        let mut signature = path.as_os_str().to_owned();
        signature.push(".sig");
        let tool = |e| SignError::Io(self.keygen.clone(), e);
        let mut command = Command::new(&self.keygen);
        // Windows programs need theirs, and no operator's site exists there.
        #[cfg(unix)]
        command.env_clear();
        let mut child = command
            .args(["-Y", "verify", "-n", NAMESPACE, "-I", who.as_str(), "-f"])
            .arg(&self.signers)
            .arg("-s")
            .arg(signature)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(tool)?;
        // It stops reading when it cannot use the signature: its answer says why.
        if let Some(mut stdin) = child.stdin.take()
            && let Err(e) = stdin.write_all(text.as_bytes())
            && e.kind() != io::ErrorKind::BrokenPipe
        {
            return Err(tool(e));
        }
        let out = child.wait_with_output().map_err(tool)?;
        if !out.status.success() {
            let why = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            return Err(SignError::Unsigned(who.clone(), why));
        }
        Ok(())
    }
}

/// Only root can change what `path` is.
#[cfg(unix)]
pub(crate) fn protected(path: &Path) -> Result<(), SignError> {
    use std::os::unix::fs::MetadataExt;
    let found = std::fs::symlink_metadata(path).map_err(|e| SignError::Io(path.into(), e))?;
    let safe = !found.is_symlink() && found.uid() == 0 && found.mode() & 0o022 == 0;
    safe.then_some(())
        .ok_or_else(|| SignError::Unprotected(path.into()))
}

/// Nothing here checks who may write a file on this system, so nothing passes.
#[cfg(not(unix))]
pub(crate) fn protected(path: &Path) -> Result<(), SignError> {
    Err(SignError::Unprotected(path.into()))
}

/// `path` is a real directory that only its owner can write.
pub(crate) fn owned(path: &Path) -> Result<(), SignError> {
    let found = std::fs::symlink_metadata(path).map_err(|e| SignError::Io(path.into(), e))?;
    if !found.is_dir() {
        return Err(SignError::Unprotected(path.into()));
    }
    private(path)
}

/// `path` is no link, and only its owner can write it.
pub(crate) fn private(path: &Path) -> Result<(), SignError> {
    let found = std::fs::symlink_metadata(path).map_err(|e| SignError::Io(path.into(), e))?;
    #[cfg(unix)]
    let private = std::os::unix::fs::MetadataExt::mode(&found) & 0o022 == 0;
    #[cfg(not(unix))]
    let private = true;
    (!found.is_symlink() && private)
        .then_some(())
        .ok_or_else(|| SignError::Unprotected(path.into()))
}

/// `check` holds for `path` and everything in it.
pub(crate) fn tree(
    path: &Path,
    check: &impl Fn(&Path) -> Result<(), SignError>,
) -> Result<(), SignError> {
    check(path)?;
    if !path.is_dir() {
        return Ok(());
    }
    let io = |e| SignError::Io(path.into(), e);
    for entry in std::fs::read_dir(path).map_err(io)? {
        tree(&entry.map_err(io)?.path(), check)?;
    }
    Ok(())
}

/// Only root and this account can change what is at `path`, a path without links.
pub(crate) fn ours(path: &Path) -> Result<(), SignError> {
    let user = user()?;
    path.ancestors().try_for_each(|p| kept_by(p, user))
}

#[cfg(unix)]
fn kept_by(path: &Path, user: u32) -> Result<(), SignError> {
    use std::os::unix::fs::MetadataExt;
    let found = std::fs::symlink_metadata(path).map_err(|e| SignError::Io(path.into(), e))?;
    let safe = [0, user].contains(&found.uid()) && found.mode() & 0o022 == 0;
    (safe && !found.is_symlink())
        .then_some(())
        .ok_or_else(|| SignError::Unprotected(path.into()))
}

#[cfg(not(unix))]
fn kept_by(path: &Path, _: u32) -> Result<(), SignError> {
    protected(path)
}

/// The account this runs as. Only Linux says so here; elsewhere it is an error.
fn user() -> Result<u32, SignError> {
    let path = Path::new("/proc/self");
    let found = std::fs::metadata(path).map_err(|e| SignError::Io(path.into(), e))?;
    #[cfg(unix)]
    let user = std::os::unix::fs::MetadataExt::uid(&found);
    #[cfg(not(unix))]
    let user = u32::from(found.is_file());
    Ok(user)
}
