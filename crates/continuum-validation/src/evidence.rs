//! Immutable validation evidence and the content-addressed logs it points to.

use continuum_store::durable::{FsError, Linked, Staging};
use continuum_usage::Usage;
use sha2::{Digest, Sha256};
use std::io;
use std::path::{Path, PathBuf};

use crate::inputs::{Inputs, ValidationKey};

/// How one check ended. Only `Passed` counts towards readiness.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Passed,
    /// Exited unsuccessfully; `None` when ended by a signal.
    Failed {
        code: Option<i32>,
    },
    TimedOut,
    Canceled,
    /// Wrote more than the log limit; the log holds the first limit bytes.
    LogLimit,
}

/// A durable log: its SHA-256 and length, which is how it is found and checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogRef {
    pub sha256: [u8; 32],
    pub len: u64,
}

/// The result of one check, run or cut short.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckResult {
    pub name: String,
    pub status: Status,
    /// Combined stdout and stderr.
    pub log: LogRef,
    pub elapsed_ms: u64,
    /// CPU and memory used. Provenance: bound into nothing, never a basis for
    /// readiness or reuse.
    pub usage: Usage,
}

/// The immutable record of one validation run over exact [`Inputs`].
///
/// Only the runner builds one, and only after every log it names is durable.
/// A canceled run stops at the canceled check, so later checks have no result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Evidence {
    pub(crate) inputs: Inputs,
    pub(crate) results: Vec<CheckResult>,
    pub(crate) runner: String,
    pub(crate) started_ms: u64,
    pub(crate) finished_ms: u64,
}

impl Evidence {
    pub fn inputs(&self) -> &Inputs {
        &self.inputs
    }
    /// Derived from the inputs, so it can never disagree with them.
    pub fn key(&self) -> ValidationKey {
        self.inputs.key()
    }
    /// In check order; shorter than the checks only after a cancel.
    pub fn results(&self) -> &[CheckResult] {
        &self.results
    }
    /// Name and version of the runner that produced it.
    pub fn runner(&self) -> &str {
        &self.runner
    }
    /// Wall-clock provenance in Unix milliseconds; bound into nothing.
    pub fn started_ms(&self) -> u64 {
        self.started_ms
    }
    pub fn finished_ms(&self) -> u64 {
        self.finished_ms
    }
    /// Every required check ran and passed.
    pub fn passed(&self) -> bool {
        self.results.len() == self.inputs.checks().len()
            && self.results.iter().all(|r| r.status == Status::Passed)
    }
}

/// Reads logs back by reference; the gate's only view of storage.
pub trait Artifacts {
    /// The stored bytes, or `None` if no log exists under `log`.
    fn read(&self, log: &LogRef) -> io::Result<Option<Vec<u8>>>;
}

/// Logs as publish-once files named by their SHA-256 under one directory.
#[derive(Debug)]
pub struct FsArtifacts {
    dir: PathBuf,
    staging: Staging,
}

impl FsArtifacts {
    /// Use `dir`, creating it and its private staging directory if needed. A
    /// relative `dir` is fixed against the current directory now, because Git
    /// later reads scratch files from here while running in the worktree.
    pub fn open(dir: &Path) -> Result<Self, FsError> {
        let dir = &std::path::absolute(dir).map_err(|source| FsError {
            op: "resolve artifact directory",
            path: dir.to_path_buf(),
            source,
        })?;
        let staging = dir.join("staging");
        std::fs::create_dir_all(&staging).map_err(|source| FsError {
            op: "create artifact directory",
            path: staging.clone(),
            source,
        })?;
        Ok(Self {
            dir: dir.to_path_buf(),
            staging: Staging::new(staging, "link log"),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The staging directory, where the runner writes live logs.
    pub(crate) fn staging(&self) -> &Path {
        self.staging.dir()
    }

    fn path(&self, sha256: &[u8; 32]) -> PathBuf {
        let hex: String = sha256.iter().map(|b| format!("{b:02x}")).collect();
        self.dir.join(format!("sha256-{hex}"))
    }

    /// Durably store `bytes` and return its reference. An existing file under
    /// the same digest is read back and must hold exactly these bytes.
    pub(crate) fn publish(&self, bytes: &[u8]) -> Result<LogRef, crate::Error> {
        let log = LogRef {
            sha256: Sha256::digest(bytes).into(),
            len: bytes.len() as u64,
        };
        let path = self.path(&log.sha256);
        if self.staging.publish(&path, bytes)? == Linked::Exists {
            let stored = self
                .read(&log)
                .map_err(|e| crate::Error::io("read log", &path, e))?;
            if !verify(&log, &stored) {
                return Err(crate::Error::CorruptArtifact(path));
            }
        }
        Ok(log)
    }
}

impl Artifacts for FsArtifacts {
    fn read(&self, log: &LogRef) -> io::Result<Option<Vec<u8>>> {
        match std::fs::read(self.path(&log.sha256)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// `bytes` exist and are exactly the referenced log.
pub(crate) fn verify(log: &LogRef, bytes: &Option<Vec<u8>>) -> bool {
    bytes.as_ref().is_some_and(|bytes| {
        bytes.len() as u64 == log.len && <[u8; 32]>::from(Sha256::digest(bytes)) == log.sha256
    })
}
