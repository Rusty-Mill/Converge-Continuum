//! Immutable, versioned change identity. No storage, transport or integration authority.
//!
//! See `docs/canonical-change-v1.md` for the normative wire contract and limits.
#![forbid(unsafe_code)]

mod lineage;
mod wire;

pub use lineage::{
    Disposition, Insertion, Lineage, LineageError, SupersessionId, SupersessionRecord,
};

use sha2::{Digest, Sha256};
use std::fmt;

pub const SCHEMA_VERSION: u16 = 1;
pub const HASH_SHA256: u8 = 1;
pub const MAX_WIRE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_FIELD_BYTES: usize = 1024 * 1024;
pub const MAX_ITEMS: usize = 65_536;

/// Stable machine-readable errors; malformed external input never requires a panic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    UnsupportedSchema(u16),
    UnsupportedHash(u8),
    InvalidTag(u8),
    InvalidObjectId,
    InvalidPath,
    InvalidText,
    InvalidModification,
    MixedObjectFormats,
    Duplicate,
    LimitExceeded,
    Truncated,
    TrailingBytes,
    NonCanonical,
    IdentityMismatch,
    /// A lineage record names the same change as predecessor and replacement.
    SelfReference,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "canonical change: {self:?}")
    }
}
impl std::error::Error for Error {}

/// Git object formats remain explicit; they are distinct from the change hash algorithm.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum GitObjectId {
    Sha1([u8; 20]),
    Sha256([u8; 32]),
}
impl GitObjectId {
    pub fn from_hex(format: u8, hex: &str) -> Result<Self, Error> {
        let length = match format {
            1 => 20,
            2 => 32,
            other => return Err(Error::UnsupportedHash(other)),
        };
        if hex.len() != length * 2 {
            return Err(Error::InvalidObjectId);
        }
        let mut bytes = Vec::new();
        for pair in hex.as_bytes().as_chunks::<2>().0 {
            fn nibble(b: u8) -> Result<u8, Error> {
                match b {
                    b'0'..=b'9' => Ok(b - b'0'),
                    b'a'..=b'f' => Ok(b - b'a' + 10),
                    _ => Err(Error::InvalidObjectId),
                }
            }
            bytes.push((nibble(pair[0])? << 4) | nibble(pair[1])?);
        }
        match format {
            1 => Ok(Self::Sha1(
                bytes.try_into().map_err(|_| Error::InvalidObjectId)?,
            )),
            2 => Ok(Self::Sha256(
                bytes.try_into().map_err(|_| Error::InvalidObjectId)?,
            )),
            other => Err(Error::UnsupportedHash(other)),
        }
    }

    /// Digest Git's exact `blob <length>\0<bytes>` object, including binary content.
    /// This computes a reference only; it does not persist or verify object availability.
    pub fn blob_sha256(bytes: &[u8]) -> Self {
        let mut hash = Sha256::new();
        hash.update(format!("blob {}\0", bytes.len()).as_bytes());
        hash.update(bytes);
        Self::Sha256(hash.finalize().into())
    }

    pub fn format(&self) -> u8 {
        match self {
            Self::Sha1(_) => 1,
            Self::Sha256(_) => 2,
        }
    }
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Sha1(bytes) => bytes,
            Self::Sha256(bytes) => bytes,
        }
    }
}

/// Algorithm/schema tags are part of the identity, never inferred from digest length.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ChangeId {
    digest: [u8; 32],
}
impl ChangeId {
    pub fn from_parts(schema: u16, hash: u8, digest: [u8; 32]) -> Result<Self, Error> {
        if schema != SCHEMA_VERSION {
            return Err(Error::UnsupportedSchema(schema));
        }
        if hash != HASH_SHA256 {
            return Err(Error::UnsupportedHash(hash));
        }
        Ok(Self { digest })
    }
    pub fn schema_version(&self) -> u16 {
        SCHEMA_VERSION
    }
    pub fn hash_algorithm(&self) -> u8 {
        HASH_SHA256
    }
    pub fn digest(&self) -> &[u8; 32] {
        &self.digest
    }
}
impl fmt::Display for ChangeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cc-change:v{}:sha256:", SCHEMA_VERSION)?;
        write_hex(f, &self.digest)
    }
}

fn write_hex(f: &mut fmt::Formatter<'_>, bytes: &[u8]) -> fmt::Result {
    bytes.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
}

/// Raw Git tree path bytes. No Unicode, case, separator or platform normalization.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct GitPath(Vec<u8>);
impl GitPath {
    pub fn new(bytes: impl Into<Vec<u8>>) -> Result<Self, Error> {
        let bytes = bytes.into();
        if bytes.len() > MAX_FIELD_BYTES {
            return Err(Error::LimitExceeded);
        }
        if bytes.is_empty()
            || bytes.contains(&0)
            || bytes
                .split(|b| *b == b'/')
                .any(|c| c.is_empty() || c == b"." || c == b"..")
        {
            return Err(Error::InvalidPath);
        }
        Ok(Self(bytes))
    }
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum FileMode {
    Regular = 1,    // 100644
    Executable = 2, // 100755
    Symlink = 3,    // 120000, symlink target bytes are a blob
    Gitlink = 4,    // 160000, reference is a commit in the submodule
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileState {
    pub mode: FileMode,
    pub object: GitObjectId,
}

/// One exact path transition. Rename detection is derived: encode delete + add.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Modification {
    pub path: GitPath,
    pub before: Option<FileState>,
    pub after: Option<FileState>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitBase {
    /// Opaque, stable repository key, not a branch name or mutable hosting label.
    pub repository: String,
    pub revision: GitObjectId,
    pub tree: GitObjectId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum DependencyKind {
    Required = 1,
    Optional = 2,
}
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Dependency {
    pub change: ChangeId,
    pub kind: DependencyKind,
}

/// Identity-bound origin assertion, not proof of authentication or an attestation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Provenance {
    pub actor: String,
    pub work_items: Vec<String>,
}

/// Mutable fields never participate in publication. Timestamps are annotations too.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Annotations {
    pub labels: Vec<String>,
    pub note: String,
    pub observed_at: Option<String>,
}

/// Unpublished editing state. Publication validates and canonicalizes a snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkingChange {
    pub base: GitBase,
    pub modifications: Vec<Modification>,
    /// Ancestry (derived-from) references: a set, not an ordered or primary parent.
    /// Supersession is a separate `SupersessionRecord`; dependencies are separate too.
    pub parents: Vec<ChangeId>,
    pub dependencies: Vec<Dependency>,
    pub provenance: Provenance,
    pub annotations: Annotations,
}
impl WorkingChange {
    pub fn publish(&self) -> Result<PublishedChange, Error> {
        let mut manifest = Manifest {
            base: self.base.clone(),
            modifications: self.modifications.clone(),
            parents: self.parents.clone(),
            dependencies: self.dependencies.clone(),
            provenance: self.provenance.clone(),
        };
        manifest.canonicalize()?;
        let canonical = wire::encode(&manifest)?;
        let id = ChangeId {
            digest: Sha256::digest(&canonical).into(),
        };
        Ok(PublishedChange {
            id,
            manifest,
            canonical,
        })
    }
}

/// Validated immutable fields. Accessors return shared references only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    base: GitBase,
    modifications: Vec<Modification>,
    parents: Vec<ChangeId>,
    dependencies: Vec<Dependency>,
    provenance: Provenance,
}
impl Manifest {
    fn canonicalize(&mut self) -> Result<(), Error> {
        validate_text(&self.base.repository)?;
        validate_text(&self.provenance.actor)?;
        if self.base.revision.format() != self.base.tree.format() {
            return Err(Error::MixedObjectFormats);
        }
        for count in [
            self.modifications.len(),
            self.parents.len(),
            self.dependencies.len(),
            self.provenance.work_items.len(),
        ] {
            if count > MAX_ITEMS {
                return Err(Error::LimitExceeded);
            }
        }
        if self.modifications.is_empty() {
            return Err(Error::InvalidModification);
        }
        self.modifications.sort_by(|a, b| a.path.cmp(&b.path));
        if self
            .modifications
            .windows(2)
            .any(|w| w[0].path == w[1].path)
        {
            return Err(Error::Duplicate);
        }
        for modification in &self.modifications {
            if modification.before == modification.after {
                return Err(Error::InvalidModification);
            }
            for state in [&modification.before, &modification.after]
                .into_iter()
                .flatten()
            {
                if state.object.format() != self.base.revision.format() {
                    return Err(Error::MixedObjectFormats);
                }
            }
        }
        // Exact tree paths may have a file/directory transition (delete a, add a/b).
        // Whether before/after references match actual trees is the Git adapter's job.
        self.parents.sort();
        if self.parents.windows(2).any(|w| w[0] == w[1]) {
            return Err(Error::Duplicate);
        }
        self.dependencies.sort();
        if self
            .dependencies
            .windows(2)
            .any(|w| w[0].change == w[1].change)
        {
            return Err(Error::Duplicate);
        }
        canonicalize_provenance(&mut self.provenance)
    }
    pub fn base(&self) -> &GitBase {
        &self.base
    }
    pub fn modifications(&self) -> &[Modification] {
        &self.modifications
    }
    pub fn parents(&self) -> &[ChangeId] {
        &self.parents
    }
    pub fn dependencies(&self) -> &[Dependency] {
        &self.dependencies
    }
    pub fn provenance(&self) -> &Provenance {
        &self.provenance
    }
}
/// Validate the actor and sort work items; shared by changes and lineage records.
fn canonicalize_provenance(provenance: &mut Provenance) -> Result<(), Error> {
    validate_text(&provenance.actor)?;
    if provenance.work_items.len() > MAX_ITEMS {
        return Err(Error::LimitExceeded);
    }
    for item in &provenance.work_items {
        validate_text(item)?;
    }
    provenance.work_items.sort();
    if provenance.work_items.windows(2).any(|w| w[0] == w[1]) {
        return Err(Error::Duplicate);
    }
    Ok(())
}
fn validate_text(text: &str) -> Result<(), Error> {
    if text.len() > MAX_FIELD_BYTES {
        return Err(Error::LimitExceeded);
    }
    if text.is_empty() || text.as_bytes().contains(&0) {
        return Err(Error::InvalidText);
    }
    Ok(())
}

/// A publication cannot be mutated. Applications/transactions reference its ID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishedChange {
    id: ChangeId,
    manifest: Manifest,
    canonical: Vec<u8>,
}
impl PublishedChange {
    pub fn id(&self) -> &ChangeId {
        &self.id
    }
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    pub fn canonical_bytes(&self) -> &[u8] {
        &self.canonical
    }

    /// Parse strictly canonical bytes; reordering or redundant encodings are rejected.
    pub fn from_canonical(bytes: &[u8]) -> Result<Self, Error> {
        let working = wire::decode(bytes)?;
        let published = working.publish()?;
        if published.canonical_bytes() != bytes {
            return Err(Error::NonCanonical);
        }
        Ok(published)
    }
    /// Verify both structure and expected identity at an object-store boundary.
    pub fn verify(expected: &ChangeId, bytes: &[u8]) -> Result<Self, Error> {
        let published = Self::from_canonical(bytes)?;
        if published.id() != expected {
            return Err(Error::IdentityMismatch);
        }
        Ok(published)
    }
}
