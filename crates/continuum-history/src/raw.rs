//! [`Fetch`] adapter that replays a capture offline from its kept raw responses.
//!
//! Each response is stored as `<sha256>.json` directly in the raw directory
//! (see the CLI's `raw_dir`). Pins are validated before any I/O: every digest
//! must be 64 lower-case hex characters and each path pinned to one digest.
//! A path is served only if pinned, only from a regular file that resolves
//! inside the directory, and only if its bytes hash to the pin.

use crate::capture::Fetch;
use crate::dataset::{Page, sha256};
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::PathBuf;

/// Serves pinned pages from a raw-response directory.
#[derive(Debug)]
pub struct RawDir {
    /// Canonical directory; every served file must resolve directly inside it.
    dir: PathBuf,
    pinned: BTreeMap<String, String>,
}

/// Why pins or the directory were refused before any page was read.
#[derive(Debug)]
pub enum PinError {
    /// A digest is not 64 lower-case hex characters.
    Digest {
        path: String,
        digest: String,
    },
    /// One path is pinned to two different digests.
    Conflict {
        path: String,
    },
    Dir {
        dir: PathBuf,
        source: io::Error,
    },
}

impl fmt::Display for PinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PinError::Digest { path, digest } => {
                write!(
                    f,
                    "{path}: pinned digest `{digest}` is not a SHA-256 hex string"
                )
            }
            PinError::Conflict { path } => write!(f, "{path}: pinned to conflicting digests"),
            PinError::Dir { dir, source } => write!(f, "{}: {source}", dir.display()),
        }
    }
}

impl std::error::Error for PinError {}

/// True for exactly 64 lower-case hex characters.
pub fn is_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl RawDir {
    /// Validates every pin and resolves `dir` before anything is read.
    pub fn new(dir: PathBuf, pages: &[Page]) -> Result<Self, PinError> {
        let mut pinned: BTreeMap<String, String> = BTreeMap::new();
        for p in pages {
            if !is_sha256(&p.sha256) {
                let (path, digest) = (p.path.clone(), p.sha256.clone());
                return Err(PinError::Digest { path, digest });
            }
            match pinned.get(&p.path) {
                Some(d) if *d != p.sha256 => {
                    return Err(PinError::Conflict {
                        path: p.path.clone(),
                    });
                }
                Some(_) => {}
                None => {
                    pinned.insert(p.path.clone(), p.sha256.clone());
                }
            }
        }
        let dir = fs::canonicalize(&dir).map_err(|source| PinError::Dir { dir, source })?;
        Ok(RawDir { dir, pinned })
    }
}

impl Fetch for RawDir {
    fn get(&self, path: &str) -> Result<Vec<u8>, String> {
        let digest = self
            .pinned
            .get(path)
            .ok_or("not pinned by the source manifest")?;
        let file = self.dir.join(format!("{digest}.json"));
        let resolved = fs::canonicalize(&file).map_err(|e| format!("{}: {e}", file.display()))?;
        if resolved.parent() != Some(self.dir.as_path()) || !resolved.is_file() {
            return Err(format!(
                "{}: resolves outside the raw directory",
                file.display()
            ));
        }
        let bytes = fs::read(&resolved).map_err(|e| format!("{}: {e}", resolved.display()))?;
        if sha256(&bytes) != *digest {
            return Err(format!(
                "{}: bytes no longer match the pinned digest",
                file.display()
            ));
        }
        Ok(bytes)
    }
}
