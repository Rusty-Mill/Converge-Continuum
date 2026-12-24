//! What the operator's machine holds for a pilot, outside anybody's plan: whose
//! keys may sign one, and the one journal of each branch.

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
const KEYGEN: &str = "/usr/bin/ssh-keygen";
const BOOKS: &str = "/var/lib/converge-pilot";

/// A plan that both its signers signed. Only [`Site::signed`] makes one, and
/// nothing lands without one. It keeps the site whose keys it was checked
/// against, so its journal cannot be another site's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signed {
    plan: Plan,
    site: Site,
}

impl Signed {
    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    pub(crate) fn into_plan(self) -> Plan {
        self.plan
    }

    /// The one journal of the plan's branch. Its place follows from the
    /// repository and branch alone, so another plan for them meets the same one
    /// and is refused. The directory that holds the journals is never made here:
    /// if it is gone, so may be the record of an unfinished merge.
    pub fn book(self) -> Result<Book, LandError> {
        let failed = |e: SignError| LandError::Failed(Box::new(e));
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
    /// No valid signature of these exact bytes by this person.
    Unsigned(Login, String),
    /// One key signed for both people.
    SameKey,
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
            Self::Unsigned(who, why) => write!(f, "not signed by {}: {why}", who.as_str()),
            Self::SameKey => f.write_str("one key signed for both signers"),
        }
    }
}

impl std::error::Error for SignError {}

/// Where a machine keeps both, and the program that checks signatures. Outside
/// this crate only [`Site::operator`] makes one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Site {
    pub(crate) signers: PathBuf,
    pub(crate) books: PathBuf,
    pub(crate) keygen: PathBuf,
}

impl Site {
    /// The fixed places on an operator's machine. No argument or variable moves
    /// them, so a second run finds the journal of the first. The keys and
    /// `ssh-keygen` must be root's, and so must all directories above the three.
    pub fn operator() -> Result<Self, SignError> {
        let site = Self {
            signers: SIGNERS.into(),
            books: BOOKS.into(),
            keygen: KEYGEN.into(),
        };
        let above = site.books.ancestors().skip(1);
        let roots = site.signers.ancestors().chain(site.keygen.ancestors());
        for path in roots.chain(above) {
            protected(path)?;
        }
        owned(&site.books)?;
        Ok(site)
    }

    /// Read the plan at `path` and check that each of its signers signed exactly
    /// those bytes, in `<path>.<login>.sig`, with a different key.
    pub fn signed(&self, path: &Path) -> Result<Signed, SignError> {
        let text = std::fs::read_to_string(path).map_err(|e| SignError::Io(path.into(), e))?;
        let plan = Plan::from_json(&text).map_err(SignError::Plan)?;
        let [one, two] = &plan.signers;
        if self.key(path, &text, one)? == self.key(path, &text, two)? {
            return Err(SignError::SameKey);
        }
        let site = self.clone();
        Ok(Signed { plan, site })
    }

    /// The fingerprint of the key with which `who` signed `text`.
    fn key(&self, path: &Path, text: &str, who: &Login) -> Result<String, SignError> {
        let mut signature = path.as_os_str().to_owned();
        signature.push(format!(".{}.sig", who.as_str()));
        let unsigned = |why: &str| SignError::Unsigned(who.clone(), why.trim().to_owned());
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
            return Err(unsigned(&String::from_utf8_lossy(&out.stderr)));
        }
        let said = String::from_utf8_lossy(&out.stdout);
        let key = said.split_whitespace().last();
        let key = key.filter(|k| k.starts_with("SHA256:"));
        key.map(str::to_owned)
            .ok_or_else(|| unsigned("ssh-keygen named no key"))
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
    #[cfg(unix)]
    let private = std::os::unix::fs::MetadataExt::mode(&found) & 0o022 == 0;
    #[cfg(not(unix))]
    let private = true;
    (found.is_dir() && private)
        .then_some(())
        .ok_or_else(|| SignError::Unprotected(path.into()))
}
