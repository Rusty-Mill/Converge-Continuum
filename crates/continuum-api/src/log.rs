//! Idempotency keys for retried publish commands, and their durable local log.
//!
//! Layout under the root:
//! - `FORMAT`: layout marker, published once.
//! - `publish/sha256/<2 hex>/<62 hex>`: one binding record per key, named by key digest.
//! - `tmp/`: private staging files; never read as records.
//!
//! A binding is written once and never rewritten, so a key names exactly one command.

use continuum_kernel::{ChangeId, HASH_SHA256, SCHEMA_VERSION};
use continuum_store::durable::{FsError, Linked, Staging, sync_dir};
use sha2::{Digest, Sha256};
use std::{
    fmt, fs, io,
    path::{Path, PathBuf},
};

pub const MAX_KEY_BYTES: usize = 128;
const FORMAT_MARKER: &[u8] = b"converge-continuum command log 1\n";
const KEY_DOMAIN: &[u8] = b"converge.continuum/publish-key\0";
const RECORD_DOMAIN: &[u8] = b"converge.continuum/publish-binding\0";
const RECORD_VERSION: u16 = 1;

/// Caller-chosen key naming one publish command across retries.
/// 1 to 128 bytes of visible ASCII (`!` to `~`); compared exactly, never normalized.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct IdempotencyKey(String);

impl IdempotencyKey {
    pub fn new(key: impl Into<String>) -> Result<Self, InvalidKey> {
        let key = key.into();
        let visible = key.bytes().all(|b| b.is_ascii_graphic());
        if key.is_empty() || key.len() > MAX_KEY_BYTES || !visible {
            return Err(InvalidKey);
        }
        Ok(Self(key))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for IdempotencyKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidKey;

impl fmt::Display for InvalidKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "idempotency key must be 1-{MAX_KEY_BYTES} bytes of visible ASCII"
        )
    }
}
impl std::error::Error for InvalidKey {}

/// Result of binding a key: newly bound to the requested change, or already bound.
/// `Existing` carries whatever change the key names, which may differ from the request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Bound {
    New,
    Existing(ChangeId),
}

/// Command-log port: write-once key bindings. There is no update or delete.
pub trait CommandLog {
    /// Durably bind `key` to `change` unless the key is already bound.
    fn bind(&self, key: &IdempotencyKey, change: &ChangeId) -> Result<Bound, LogError>;
    /// The change `key` is bound to, if any.
    fn lookup(&self, key: &IdempotencyKey) -> Result<Option<ChangeId>, LogError>;
}

#[derive(Debug)]
pub enum LogError {
    Io {
        op: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    /// A record does not parse or names another key. Never repaired in place.
    Corrupt { path: PathBuf },
    /// The directory is not a layout-1 command log.
    UnsupportedLayout { path: PathBuf },
}

impl fmt::Display for LogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { op, path, source } => {
                write!(f, "command log: {op} {}: {source}", path.display())
            }
            Self::Corrupt { path } => write!(f, "command log: corrupt record {}", path.display()),
            Self::UnsupportedLayout { path } => {
                write!(f, "command log: unsupported layout at {}", path.display())
            }
        }
    }
}

impl From<FsError> for LogError {
    fn from(e: FsError) -> Self {
        let FsError { op, path, source } = e;
        Self::Io { op, path, source }
    }
}

fn io_err(op: &'static str, path: &Path) -> impl FnOnce(io::Error) -> LogError {
    let path = path.to_path_buf();
    move |source| LogError::Io { op, path, source }
}

impl std::error::Error for LogError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Durable command log in a local directory. Safe across threads and processes.
#[derive(Debug)]
pub struct LocalCommandLog {
    root: PathBuf,
    staging: Staging,
}

impl LocalCommandLog {
    /// Open the log at `root`, creating an empty one if the directory has none.
    /// The root's parent must already exist, so no unsynced ancestor is created.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, LogError> {
        let root = root.into();
        let log = Self {
            staging: Staging::new(root.join("tmp"), "link record"),
            root,
        };
        let parent = log.root_parent();
        if !parent.is_dir() {
            return Err(io_err("open log parent", &parent)(
                io::ErrorKind::NotFound.into(),
            ));
        }
        match fs::create_dir(&log.root) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => {
                return Err(io_err("create directory", &log.root)(e));
            }
            _ => {}
        }
        for dir in [log.shard_root(), log.staging.dir().to_path_buf()] {
            fs::create_dir_all(&dir).map_err(io_err("create directory", &dir))?;
        }
        for dir in [parent, log.root.clone(), log.root.join("publish")] {
            sync_dir(&dir)?;
        }
        sync_dir(&log.shard_root())?;
        log.ensure_marker()?;
        Ok(log)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Path of the binding record for `key`, whether or not it exists.
    pub fn record_path(&self, key: &IdempotencyKey) -> PathBuf {
        let mut hash = Sha256::new();
        hash.update(KEY_DOMAIN);
        hash.update(key.as_str().as_bytes());
        let hex: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
        self.shard_root().join(&hex[..2]).join(&hex[2..])
    }

    fn root_parent(&self) -> PathBuf {
        match self.root.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        }
    }

    fn shard_root(&self) -> PathBuf {
        self.root.join("publish").join("sha256")
    }

    fn ensure_marker(&self) -> Result<(), LogError> {
        let marker = self.root.join("FORMAT");
        if let Linked::Exists = self.staging.publish(&marker, FORMAT_MARKER)? {
            let found = fs::read(&marker).map_err(io_err("read marker", &marker))?;
            if found != FORMAT_MARKER {
                return Err(LogError::UnsupportedLayout { path: marker });
            }
        }
        Ok(())
    }

    /// Read an observed record and make its directory entries durable before use:
    /// another writer may have linked it and stopped before its own sync.
    fn read_existing(&self, key: &IdempotencyKey, path: &Path) -> Result<ChangeId, LogError> {
        let bytes = fs::read(path).map_err(io_err("read record", path))?;
        let change = decode(key, &bytes).ok_or_else(|| LogError::Corrupt {
            path: path.to_path_buf(),
        })?;
        if let Some(fan) = path.parent() {
            sync_dir(fan)?;
        }
        sync_dir(&self.shard_root())?;
        Ok(change)
    }
}

impl CommandLog for LocalCommandLog {
    fn bind(&self, key: &IdempotencyKey, change: &ChangeId) -> Result<Bound, LogError> {
        let path = self.record_path(key);
        if path.exists() {
            return self.read_existing(key, &path).map(Bound::Existing);
        }
        if let Some(fan) = path.parent() {
            fs::create_dir_all(fan).map_err(io_err("create directory", fan))?;
            sync_dir(&self.shard_root())?;
        }
        match self.staging.publish(&path, &encode(key, change))? {
            Linked::Created => Ok(Bound::New),
            Linked::Exists => self.read_existing(key, &path).map(Bound::Existing),
        }
    }

    fn lookup(&self, key: &IdempotencyKey) -> Result<Option<ChangeId>, LogError> {
        let path = self.record_path(key);
        match fs::metadata(&path) {
            Ok(_) => self.read_existing(key, &path).map(Some),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io_err("read record", &path)(e)),
        }
    }
}

/// Record: domain, u16 version, u32 key length, key bytes, u16 schema, u8 hash,
/// change digest, then a SHA-256 checksum of everything before it.
fn encode(key: &IdempotencyKey, change: &ChangeId) -> Vec<u8> {
    let key = key.as_str().as_bytes();
    let mut out = Vec::with_capacity(RECORD_DOMAIN.len() + 2 + 4 + key.len() + 3 + 64);
    out.extend_from_slice(RECORD_DOMAIN);
    out.extend_from_slice(&RECORD_VERSION.to_be_bytes());
    // Keys are at most MAX_KEY_BYTES, so the length always fits in a u32.
    out.extend_from_slice(&(key.len() as u32).to_be_bytes());
    out.extend_from_slice(key);
    out.extend_from_slice(&change.schema_version().to_be_bytes());
    out.push(change.hash_algorithm());
    out.extend_from_slice(change.digest());
    let checksum: [u8; 32] = Sha256::digest(&out).into();
    out.extend_from_slice(&checksum);
    out
}

/// Strict inverse of `encode` for `key`; `None` for any other bytes.
fn decode(key: &IdempotencyKey, bytes: &[u8]) -> Option<ChangeId> {
    let (body, checksum) = bytes.split_last_chunk::<32>()?;
    if Sha256::digest(body).as_slice() != checksum {
        return None;
    }
    let rest = body.strip_prefix(RECORD_DOMAIN)?;
    let (version, rest) = rest.split_first_chunk::<2>()?;
    let (length, rest) = rest.split_first_chunk::<4>()?;
    if u16::from_be_bytes(*version) != RECORD_VERSION {
        return None;
    }
    let length = usize::try_from(u32::from_be_bytes(*length)).ok()?;
    let stored_key = rest.get(..length)?;
    let rest = rest.get(length..)?;
    if stored_key != key.as_str().as_bytes() {
        return None;
    }
    let (schema, rest) = rest.split_first_chunk::<2>()?;
    let (&hash, rest) = rest.split_first()?;
    let digest: [u8; 32] = rest.try_into().ok()?;
    let (schema, hash) = (u16::from_be_bytes(*schema), hash);
    if schema != SCHEMA_VERSION || hash != HASH_SHA256 {
        return None;
    }
    ChangeId::from_parts(schema, hash, digest).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> IdempotencyKey {
        IdempotencyKey::new("cmd-1").expect("key")
    }

    fn id(seed: u8) -> ChangeId {
        ChangeId::from_parts(SCHEMA_VERSION, HASH_SHA256, [seed; 32]).expect("id")
    }

    #[test]
    fn record_round_trips_and_rejects_every_alteration() {
        let bytes = encode(&key(), &id(7));
        assert_eq!(decode(&key(), &bytes), Some(id(7)));
        let other = IdempotencyKey::new("cmd-2").expect("key");
        assert_eq!(decode(&other, &bytes), None);
        for len in 0..bytes.len() {
            assert_eq!(decode(&key(), &bytes[..len]), None, "prefix {len}");
        }
        let mut longer = bytes.clone();
        longer.push(0);
        assert_eq!(decode(&key(), &longer), None);
        for at in 0..bytes.len() {
            let mut flipped = bytes.clone();
            flipped[at] ^= 0x01;
            assert_eq!(decode(&key(), &flipped), None, "flip {at}");
        }
    }

    #[test]
    fn keys_are_bounded_visible_ascii() {
        assert!(IdempotencyKey::new("a").is_ok());
        assert!(IdempotencyKey::new("x".repeat(MAX_KEY_BYTES)).is_ok());
        for bad in ["", " ", "a b", "tab\t", "é", "nul\0"] {
            assert_eq!(IdempotencyKey::new(bad), Err(InvalidKey), "{bad:?}");
        }
        assert_eq!(
            IdempotencyKey::new("x".repeat(MAX_KEY_BYTES + 1)),
            Err(InvalidKey)
        );
    }
}
