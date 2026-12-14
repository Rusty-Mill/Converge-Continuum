//! Local content-addressed directory adapter.
//!
//! Layout under the root:
//! - `FORMAT`: layout marker, published once.
//! - `changes/sha256/<2 hex>/<62 hex>`: canonical bytes of one schema-1 change.
//! - `tmp/`: private staging files; never read as objects.
//!
//! An object appears only by hard-linking a fully written, fsynced staging file,
//! which fails rather than replaces when the target exists. Readers therefore see
//! either no object or complete bytes, and an existing object is never rewritten.

use crate::{ChangeStore, Publication, StoreError};
use continuum_kernel::{ChangeId, HASH_SHA256, PublishedChange, SCHEMA_VERSION};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    process,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

const FORMAT_MARKER: &[u8] = b"converge-continuum change store 1\n";
const MAX_STAGING_ATTEMPTS: u32 = 16;

/// A reference from a stored change to a parent or dependency.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Reference {
    pub from: ChangeId,
    pub to: ChangeId,
}

/// Read-only integrity scan result. Every list is sorted for deterministic output.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct IntegrityReport {
    /// Objects whose bytes verify against their identity.
    pub verified: Vec<ChangeId>,
    pub corrupt: Vec<(ChangeId, continuum_kernel::Error)>,
    /// References from verified objects to changes that are absent or corrupt.
    pub dangling: Vec<Reference>,
    /// Entries in the object tree that are not well-formed object names.
    pub stray: Vec<PathBuf>,
    /// Staging files left by in-flight or interrupted writes. Not deleted here.
    pub pending_staging: Vec<PathBuf>,
}

impl IntegrityReport {
    /// True when no corruption, dangling reference or stray entry was found.
    /// Pending staging files are harmless leftovers and do not make a store unclean.
    pub fn is_clean(&self) -> bool {
        self.corrupt.is_empty() && self.dangling.is_empty() && self.stray.is_empty()
    }
}

/// Durable, append-only change store in a local directory.
/// Safe to share between threads and to open from several processes at once.
#[derive(Debug)]
pub struct LocalChangeStore {
    root: PathBuf,
    staging_counter: AtomicU64,
}

enum Linked {
    Created,
    Exists,
}

impl LocalChangeStore {
    /// Open the store at `root`, creating an empty one if the directory has none.
    /// The root's parent must already exist: the store creates and syncs only
    /// directories at or below `root`, so it never leaves an unsynced ancestor.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, StoreError> {
        let store = Self {
            root: root.into(),
            staging_counter: AtomicU64::new(0),
        };
        let parent = store.root_parent();
        if !parent.is_dir() {
            return Err(StoreError::Io {
                op: "open store parent",
                path: parent,
                source: io::ErrorKind::NotFound.into(),
            });
        }
        match fs::create_dir(&store.root) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => {
                return Err(io_err("create directory", &store.root)(e));
            }
            _ => {}
        }
        for dir in [store.shard_root(), store.staging_dir()] {
            fs::create_dir_all(&dir).map_err(io_err("create directory", &dir))?;
        }
        store.sync_layout()?;
        store.ensure_marker()?;
        Ok(store)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Path of the object file for `id`, whether or not it exists.
    pub fn object_path(&self, id: &ChangeId) -> PathBuf {
        let hex = to_hex(id.digest());
        self.shard_root().join(&hex[..2]).join(&hex[2..])
    }

    /// Verify every stored object and reference. Reads only; repairs and deletes nothing.
    pub fn scan(&self) -> Result<IntegrityReport, StoreError> {
        let mut report = IntegrityReport::default();
        let mut references = Vec::new();
        for fan in read_dir_sorted(&self.shard_root())? {
            let Some(prefix) = valid_name(&fan, 2).filter(|_| fan.is_dir()) else {
                report.stray.push(fan);
                continue;
            };
            for object in read_dir_sorted(&fan)? {
                let Some(id) = valid_name(&object, 62).and_then(|rest| parse_id(&prefix, &rest))
                else {
                    report.stray.push(object);
                    continue;
                };
                let bytes = fs::read(&object).map_err(io_err("read object", &object))?;
                match PublishedChange::verify(&id, &bytes) {
                    Ok(change) => {
                        references.extend(referenced(&change).map(|to| Reference {
                            from: id.clone(),
                            to,
                        }));
                        report.verified.push(id);
                    }
                    Err(reason) => report.corrupt.push((id, reason)),
                }
            }
        }
        report.pending_staging = read_dir_sorted(&self.staging_dir())?;
        report.verified.sort();
        report.corrupt.sort_by(|a, b| a.0.cmp(&b.0));
        report.dangling = references
            .into_iter()
            .filter(|r| report.verified.binary_search(&r.to).is_err())
            .collect();
        report.dangling.sort();
        report.stray.sort();
        Ok(report)
    }

    /// Persist every layout directory entry, from the root's own entry downwards,
    /// so a power loss cannot orphan objects under a directory that was never synced.
    fn sync_layout(&self) -> Result<(), StoreError> {
        for dir in [
            self.root_parent(),
            self.root.clone(),
            self.root.join("changes"),
            self.shard_root(),
        ] {
            sync_dir(&dir)?;
        }
        Ok(())
    }

    /// Make an object observed on disk durable before relying on it. Another writer
    /// may have linked it and stopped before its own directory sync.
    fn ensure_durable(&self, id: &ChangeId) -> Result<(), StoreError> {
        let path = self.object_path(id);
        if let Some(fan) = path.parent() {
            sync_dir(fan)?;
        }
        sync_dir(&self.shard_root())
    }

    fn root_parent(&self) -> PathBuf {
        match self.root.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        }
    }

    fn shard_root(&self) -> PathBuf {
        self.root.join("changes").join("sha256")
    }

    fn staging_dir(&self) -> PathBuf {
        self.root.join("tmp")
    }

    fn ensure_marker(&self) -> Result<(), StoreError> {
        let marker = self.root.join("FORMAT");
        if let Linked::Exists = self.publish_bytes(&marker, FORMAT_MARKER)? {
            let found = fs::read(&marker).map_err(io_err("read marker", &marker))?;
            if found != FORMAT_MARKER {
                return Err(StoreError::UnsupportedLayout { path: marker });
            }
        }
        Ok(())
    }

    /// Stage `bytes` durably, then link them to `target` without replacing anything.
    fn publish_bytes(&self, target: &Path, bytes: &[u8]) -> Result<Linked, StoreError> {
        let (staged, mut file) = self.create_staging_file()?;
        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(io_err("write staging file", &staged))?;
        drop(file);
        let linked = match fs::hard_link(&staged, target) {
            Ok(()) => Linked::Created,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Linked::Exists,
            Err(e) => {
                // The link error is the one to report; a leftover staging file
                // is harmless and surfaces in `scan` as pending staging.
                let _ = fs::remove_file(&staged);
                return Err(io_err("link object", target)(e));
            }
        };
        if let Some(parent) = target.parent() {
            sync_dir(parent)?;
        }
        fs::remove_file(&staged).map_err(io_err("remove staging file", &staged))?;
        Ok(linked)
    }

    fn create_staging_file(&self) -> Result<(PathBuf, File), StoreError> {
        let dir = self.staging_dir();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        for _ in 0..MAX_STAGING_ATTEMPTS {
            let n = self.staging_counter.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!("{}-{nanos}-{n}.tmp", process::id()));
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => return Ok((path, file)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(io_err("create staging file", &path)(e)),
            }
        }
        Err(StoreError::Io {
            op: "create staging file",
            path: dir,
            source: io::Error::from(io::ErrorKind::AlreadyExists),
        })
    }

    fn verify_existing(&self, change: &PublishedChange) -> Result<Publication, StoreError> {
        let id = change.id();
        let stored = self.get(id)?.ok_or_else(|| {
            io_err("read object", &self.object_path(id))(io::ErrorKind::NotFound.into())
        })?;
        if stored.canonical_bytes() != change.canonical_bytes() {
            return Err(StoreError::IdentityCollision { id: id.clone() });
        }
        self.ensure_durable(id)?;
        Ok(Publication::AlreadyPresent)
    }
}

impl ChangeStore for LocalChangeStore {
    fn publish(&self, change: &PublishedChange) -> Result<Publication, StoreError> {
        for missing in referenced(change) {
            if self.get(&missing)?.is_none() {
                return Err(StoreError::MissingReference {
                    change: change.id().clone(),
                    missing,
                });
            }
            self.ensure_durable(&missing)?;
        }
        let target = self.object_path(change.id());
        if target.exists() {
            return self.verify_existing(change);
        }
        if let Some(fan) = target.parent() {
            fs::create_dir_all(fan).map_err(io_err("create directory", fan))?;
            sync_dir(&self.shard_root())?;
        }
        match self.publish_bytes(&target, change.canonical_bytes())? {
            Linked::Created => Ok(Publication::Created),
            Linked::Exists => self.verify_existing(change),
        }
    }

    fn get(&self, id: &ChangeId) -> Result<Option<PublishedChange>, StoreError> {
        let path = self.object_path(id);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_err("read object", &path)(e)),
        };
        PublishedChange::verify(id, &bytes)
            .map(Some)
            .map_err(|reason| StoreError::Corrupt {
                id: id.clone(),
                reason,
            })
    }
}

fn referenced(change: &PublishedChange) -> impl Iterator<Item = ChangeId> + '_ {
    let manifest = change.manifest();
    manifest
        .parents()
        .iter()
        .chain(manifest.dependencies().iter().map(|d| &d.change))
        .cloned()
}

fn io_err(op: &'static str, path: &Path) -> impl FnOnce(io::Error) -> StoreError {
    let path = path.to_path_buf();
    move |source| StoreError::Io { op, path, source }
}

/// Persist directory entries (new links and subdirectories) across power loss.
#[cfg(unix)]
fn sync_dir(dir: &Path) -> Result<(), StoreError> {
    File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(io_err("sync directory", dir))
}

/// Flush a directory handle (`FlushFileBuffers`). Opening a directory needs
/// `FILE_FLAG_BACKUP_SEMANTICS`; flushing needs write access. Fails closed.
#[cfg(windows)]
fn sync_dir(dir: &Path) -> Result<(), StoreError> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(dir)
        .and_then(|d| d.sync_all())
        .map_err(io_err("sync directory", dir))
}

/// No known directory barrier: refuse rather than claim durability.
#[cfg(not(any(unix, windows)))]
fn sync_dir(dir: &Path) -> Result<(), StoreError> {
    Err(io_err("sync directory", dir)(
        io::ErrorKind::Unsupported.into(),
    ))
}

fn read_dir_sorted(dir: &Path) -> Result<Vec<PathBuf>, StoreError> {
    let mut paths = fs::read_dir(dir)
        .map_err(io_err("list directory", dir))?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(io_err("list directory", dir))?;
    paths.sort();
    Ok(paths)
}

/// The file name when it is exactly `len` lowercase hex digits.
fn valid_name(path: &Path, len: usize) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let ok = name.len() == len && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    ok.then(|| name.to_owned())
}

fn parse_id(prefix: &str, rest: &str) -> Option<ChangeId> {
    let hex = format!("{prefix}{rest}");
    let mut digest = [0u8; 32];
    for (byte, pair) in digest.iter_mut().zip(hex.as_bytes().as_chunks::<2>().0) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    ChangeId::from_parts(SCHEMA_VERSION, HASH_SHA256, digest).ok()
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
