//! Content-addressed artifact directory: publish-once, verified reads, no delete.

use crate::ids::ArtifactId;
use continuum_store::durable::{FsError, Linked, Staging, sync_dir};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

/// Outcome of [`ArtifactStore::put`]. Both mean the exact bytes are durable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stored {
    Created,
    AlreadyPresent,
}

/// Artifact store failure.
#[derive(Debug)]
pub enum ArtifactError {
    Io(FsError),
    /// Stored bytes do not hash to their identity. Never repaired in place.
    Corrupt {
        id: ArtifactId,
    },
}

impl From<FsError> for ArtifactError {
    fn from(e: FsError) -> Self {
        Self::Io(e)
    }
}

/// What [`ArtifactStore::scan`] found. It reads everything and changes nothing.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ArtifactScan {
    pub verified: Vec<ArtifactId>,
    pub corrupt: Vec<ArtifactId>,
    /// Entries in the object tree that are not artifact paths.
    pub stray: Vec<PathBuf>,
}

/// Verified reads of a journal's artifacts, without borrowing the journal. It
/// cannot write. Artifacts are publish-once, so it stays valid while the
/// journal is appended to, or closed.
#[derive(Clone, Debug)]
pub struct ArtifactReader {
    objects: PathBuf,
}

/// `<root>/artifacts/sha256/<2 hex>/<62 hex>`, staged through `<root>/tmp/`.
#[derive(Debug)]
pub struct ArtifactStore {
    reader: ArtifactReader,
    staging: Staging,
}

fn io_err(op: &'static str, path: &Path) -> impl FnOnce(io::Error) -> FsError {
    let path = path.to_path_buf();
    move |source| FsError { op, path, source }
}

impl ArtifactReader {
    fn path(&self, id: &ArtifactId) -> PathBuf {
        let hex = id.to_hex();
        self.objects.join(&hex[..2]).join(&hex[2..])
    }

    /// Read and verify an artifact; `None` when it was never stored.
    pub fn get(&self, id: &ArtifactId) -> Result<Option<Vec<u8>>, ArtifactError> {
        let path = self.path(id);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_err("read artifact", &path)(e).into()),
        };
        if ArtifactId::of(&bytes) != *id {
            return Err(ArtifactError::Corrupt { id: *id });
        }
        Ok(Some(bytes))
    }
}

impl ArtifactStore {
    /// Use `objects` for artifacts and `tmp` for staging; both must exist.
    pub(crate) fn new(objects: PathBuf, tmp: PathBuf) -> Self {
        Self {
            reader: ArtifactReader { objects },
            staging: Staging::new(tmp, "link artifact"),
        }
    }

    /// A read-only handle to the same artifacts, owned by the caller.
    pub fn reader(&self) -> ArtifactReader {
        self.reader.clone()
    }

    /// Durably store `bytes` once and return their identity.
    pub fn put(&self, bytes: &[u8]) -> Result<(ArtifactId, Stored), ArtifactError> {
        let id = ArtifactId::of(bytes);
        let path = self.reader.path(&id);
        let fanout = path.parent().unwrap_or(&self.reader.objects);
        fs::create_dir_all(fanout).map_err(io_err("create artifact directory", fanout))?;
        let stored = match self.staging.publish(&path, bytes)? {
            Linked::Created => Stored::Created,
            Linked::Exists => {
                self.require(&id)?;
                Stored::AlreadyPresent
            }
        };
        // Always: another put may have created the fanout and not synced it yet.
        sync_dir(&self.reader.objects)?;
        Ok((id, stored))
    }

    /// Read and verify an artifact; `None` when it was never stored.
    pub fn get(&self, id: &ArtifactId) -> Result<Option<Vec<u8>>, ArtifactError> {
        self.reader.get(id)
    }

    /// Whether `id` is stored, verifies, and its directory entry is synced, so a
    /// commit may reference it. A link left unsynced by a crashed writer is synced here.
    pub(crate) fn require(&self, id: &ArtifactId) -> Result<bool, ArtifactError> {
        if self.get(id)?.is_none() {
            return Ok(false);
        }
        let path = self.reader.path(id);
        if let Some(fanout) = path.parent() {
            sync_dir(fanout)?;
        }
        sync_dir(&self.reader.objects)?;
        Ok(true)
    }

    /// Every stored artifact, verified. Sorted.
    pub fn scan(&self) -> Result<ArtifactScan, ArtifactError> {
        let mut scan = ArtifactScan::default();
        for fanout in read_dir(&self.reader.objects)? {
            let name = fanout.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !fanout.is_dir() || name.len() != 2 {
                scan.stray.push(fanout);
                continue;
            }
            for object in read_dir(&fanout)? {
                let rest = object.file_name().and_then(|n| n.to_str()).unwrap_or("");
                match ArtifactId::from_hex(&format!("{name}{rest}")) {
                    None => scan.stray.push(object),
                    Some(id) => match self.get(&id) {
                        Ok(Some(_)) => scan.verified.push(id),
                        // Listed but gone: a concurrent rename; nothing to verify.
                        Ok(None) => {}
                        Err(ArtifactError::Corrupt { .. }) => scan.corrupt.push(id),
                        Err(e) => return Err(e),
                    },
                }
            }
        }
        scan.verified.sort();
        scan.corrupt.sort();
        scan.stray.sort();
        Ok(scan)
    }
}

fn read_dir(dir: &Path) -> Result<Vec<PathBuf>, FsError> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).map_err(io_err("list directory", dir))? {
        out.push(entry.map_err(io_err("list directory", dir))?.path());
    }
    Ok(out)
}
