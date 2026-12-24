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
const BOOKS: &str = "/var/lib/converge-pilot";

/// A plan that both its signers signed. Only [`Site::signed`] makes one, and
/// nothing lands without one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signed(Plan);

impl Signed {
    pub fn plan(&self) -> &Plan {
        &self.0
    }
}

/// Why a plan does not count as signed.
#[derive(Debug)]
pub enum SignError {
    Io(PathBuf, io::Error),
    Plan(crate::PlanError),
    /// Someone other than root could change who may sign.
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
                "{} must belong to root and be writable by nobody else",
                path.display()
            ),
            Self::Unsigned(who, why) => write!(f, "not signed by {}: {why}", who.as_str()),
            Self::SameKey => f.write_str("one key signed for both signers"),
        }
    }
}

impl std::error::Error for SignError {}

/// Where a machine keeps both.
#[derive(Clone, Debug)]
pub struct Site {
    signers: PathBuf,
    books: PathBuf,
}

impl Site {
    /// The fixed places on an operator's machine. No argument or variable moves
    /// them, so a second run finds the journal of the first.
    pub fn operator() -> Result<Self, SignError> {
        let site = Self::at(SIGNERS.into(), BOOKS.into());
        for path in site.signers.ancestors() {
            protected(path)?;
        }
        Ok(site)
    }

    /// Other places, unchecked. For tests.
    pub fn at(signers: PathBuf, books: PathBuf) -> Self {
        Self { signers, books }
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
        Ok(Signed(plan))
    }

    /// The fingerprint of the key with which `who` signed `text`.
    fn key(&self, path: &Path, text: &str, who: &Login) -> Result<String, SignError> {
        let mut signature = path.as_os_str().to_owned();
        signature.push(format!(".{}.sig", who.as_str()));
        let unsigned = |why: &str| SignError::Unsigned(who.clone(), why.trim().to_owned());
        let tool = |e| SignError::Io("ssh-keygen".into(), e);
        let mut child = Command::new("ssh-keygen")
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

    /// The one journal of the plan's branch. Its place follows from the
    /// repository and branch alone, so another plan for them meets the same one
    /// and is refused. The directory that holds the journals is never made here:
    /// if it is gone, so may be the record of an unfinished merge.
    pub fn book(&self, signed: &Signed) -> Result<Book, LandError> {
        let kept = std::fs::metadata(&self.books).and_then(|m| {
            m.is_dir()
                .then_some(())
                .ok_or_else(|| io::ErrorKind::NotADirectory.into())
        });
        kept.map_err(|e: io::Error| {
            LandError::Failed(format!("{}: {e}", self.books.display()).into())
        })?;
        let plan = signed.plan();
        // GitHub ignores the case of a repository's name, but not a branch's.
        let repository = plan.repository.as_str().to_ascii_lowercase();
        let name = Sha256::digest(format!("{repository}\n{}", plan.branch.as_str()));
        Book::open(&self.books.join(format!("{name:x}")), plan)
    }
}

#[cfg(unix)]
fn protected(path: &Path) -> Result<(), SignError> {
    use std::os::unix::fs::MetadataExt;
    let found = std::fs::symlink_metadata(path).map_err(|e| SignError::Io(path.into(), e))?;
    let safe = !found.is_symlink() && found.uid() == 0 && found.mode() & 0o022 == 0;
    safe.then_some(())
        .ok_or_else(|| SignError::Unprotected(path.into()))
}

/// Nothing here checks who may write a file on this system, so nothing passes.
#[cfg(not(unix))]
fn protected(path: &Path) -> Result<(), SignError> {
    Err(SignError::Unprotected(path.into()))
}
