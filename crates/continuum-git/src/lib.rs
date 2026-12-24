//! Read-only Git import and exact tree reconstruction for canonical changes.
//!
//! Git stays the source authority: this crate reads commits and trees, derives
//! exact path transitions, and recomputes result trees in memory to prove that a
//! change reproduces the pinned Git tree byte for byte. It never updates refs and
//! never writes objects. See `docs/git-import-v1.md` for the contract.
#![forbid(unsafe_code)]

mod cli;
mod commit;
mod import;
mod reconstruct;
mod tree;

pub use cli::{GitCli, clear_ambient_env};
pub use commit::Commit;
pub use import::{ImportedChange, SourceRecord, import_commit, read_commit};
pub use reconstruct::{
    diff_trees, read_file, reconstruct_tree, reconstruct_tree_objects, verify_result_tree,
};

use continuum_kernel::{GitObjectId, GitPath};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::fmt;

/// Failures are explicit; malformed or inconsistent Git input never panics.
#[derive(Debug)]
pub enum Error {
    Kernel(continuum_kernel::Error),
    Io(std::io::Error),
    /// The `git` process failed or answered outside its documented protocol.
    Git(String),
    MissingObject(GitObjectId),
    WrongKind {
        object: GitObjectId,
        expected: ObjectKind,
        actual: ObjectKind,
    },
    /// Object bytes do not hash to the requested ID (corruption or replacement).
    CorruptObject(GitObjectId),
    MalformedTree(GitObjectId),
    MalformedCommit(GitObjectId),
    /// A tree entry mode the canonical change model cannot represent exactly.
    UnsupportedMode(Vec<u8>),
    /// A modification's `before` state disagrees with the base tree.
    BaseMismatch(GitPath),
    /// A path would be both a file and a directory in the result.
    PathConflict(GitPath),
    /// Object ID format differs from the repository's object format.
    FormatMismatch,
    /// Root commits have no base revision to pin; schema 1 needs one.
    RootCommit(GitObjectId),
    /// The commit's tree equals its first parent's tree.
    NoChanges(GitObjectId),
    NonUtf8Ident(GitObjectId),
    ResultMismatch {
        expected: GitObjectId,
        actual: GitObjectId,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Kernel(error) => write!(f, "git import: {error}"),
            Self::Io(error) => write!(f, "git import: io: {error}"),
            Self::Git(message) => write!(f, "git import: git: {message}"),
            Self::MissingObject(id) => write!(f, "git import: missing object {}", hex(id)),
            Self::WrongKind {
                object,
                expected,
                actual,
            } => write!(
                f,
                "git import: object {} is a {actual:?}, expected {expected:?}",
                hex(object)
            ),
            Self::CorruptObject(id) => write!(f, "git import: object {} fails hash", hex(id)),
            Self::MalformedTree(id) => write!(f, "git import: malformed tree {}", hex(id)),
            Self::MalformedCommit(id) => write!(f, "git import: malformed commit {}", hex(id)),
            Self::UnsupportedMode(mode) => write!(
                f,
                "git import: unsupported mode {}",
                String::from_utf8_lossy(mode)
            ),
            Self::BaseMismatch(path) => write!(f, "git import: base mismatch at {}", show(path)),
            Self::PathConflict(path) => write!(f, "git import: path conflict at {}", show(path)),
            Self::FormatMismatch => write!(f, "git import: object format mismatch"),
            Self::RootCommit(id) => write!(f, "git import: root commit {}", hex(id)),
            Self::NoChanges(id) => write!(f, "git import: commit {} changes no paths", hex(id)),
            Self::NonUtf8Ident(id) => write!(f, "git import: non-UTF-8 author in {}", hex(id)),
            Self::ResultMismatch { expected, actual } => write!(
                f,
                "git import: reconstructed tree {} != pinned {}",
                hex(actual),
                hex(expected)
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Kernel(error) => Some(error),
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<continuum_kernel::Error> for Error {
    fn from(error: continuum_kernel::Error) -> Self {
        Self::Kernel(error)
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

fn show(path: &GitPath) -> String {
    String::from_utf8_lossy(path.as_bytes()).into_owned()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectKind {
    Blob,
    Tree,
    Commit,
    Tag,
}

impl ObjectKind {
    fn name(self) -> &'static str {
        match self {
            Self::Blob => "blob",
            Self::Tree => "tree",
            Self::Commit => "commit",
            Self::Tag => "tag",
        }
    }

    fn parse(name: &[u8]) -> Option<Self> {
        match name {
            b"blob" => Some(Self::Blob),
            b"tree" => Some(Self::Tree),
            b"commit" => Some(Self::Commit),
            b"tag" => Some(Self::Tag),
            _ => None,
        }
    }
}

/// Git's object format; the tag values match `GitObjectId::format`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectFormat {
    Sha1 = 1,
    Sha256 = 2,
}

impl ObjectFormat {
    /// Git object ID of `<kind> <len>\0<bytes>`; computes only, writes nothing.
    pub fn object_id(self, kind: ObjectKind, bytes: &[u8]) -> GitObjectId {
        let header = format!("{} {}\0", kind.name(), bytes.len());
        match self {
            Self::Sha1 => {
                let mut hash = Sha1::new();
                hash.update(header.as_bytes());
                hash.update(bytes);
                GitObjectId::Sha1(hash.finalize().into())
            }
            Self::Sha256 => {
                let mut hash = Sha256::new();
                hash.update(header.as_bytes());
                hash.update(bytes);
                GitObjectId::Sha256(hash.finalize().into())
            }
        }
    }

    fn id_len(self) -> usize {
        match self {
            Self::Sha1 => 20,
            Self::Sha256 => 32,
        }
    }

    fn id_from_bytes(self, bytes: &[u8]) -> Option<GitObjectId> {
        match self {
            Self::Sha1 => bytes.try_into().ok().map(GitObjectId::Sha1),
            Self::Sha256 => bytes.try_into().ok().map(GitObjectId::Sha256),
        }
    }

    fn check(self, id: &GitObjectId) -> Result<(), Error> {
        if id.format() != self as u8 {
            return Err(Error::FormatMismatch);
        }
        Ok(())
    }
}

/// Port to a read-only Git object database. Implementations return raw bytes;
/// callers use [`read_verified`] so every read is checked against its ID.
pub trait ObjectReader {
    fn format(&self) -> ObjectFormat;
    /// Kind and bytes of an object, or `None` when it is absent.
    fn read(&mut self, id: &GitObjectId) -> Result<Option<(ObjectKind, Vec<u8>)>, Error>;
    /// Kind of an object without its bytes, or `None` when it is absent.
    fn kind(&mut self, id: &GitObjectId) -> Result<Option<ObjectKind>, Error>;
}

/// Read an object of the expected kind and verify that its bytes hash to `id`.
pub fn read_verified(
    reader: &mut dyn ObjectReader,
    id: &GitObjectId,
    expected: ObjectKind,
) -> Result<Vec<u8>, Error> {
    let format = reader.format();
    format.check(id)?;
    let (actual, bytes) = reader
        .read(id)?
        .ok_or_else(|| Error::MissingObject(id.clone()))?;
    if actual != expected {
        return Err(Error::WrongKind {
            object: id.clone(),
            expected,
            actual,
        });
    }
    if &format.object_id(actual, &bytes) != id {
        return Err(Error::CorruptObject(id.clone()));
    }
    Ok(bytes)
}

/// Lowercase hex of a Git object ID, as Git prints it.
pub fn hex(id: &GitObjectId) -> String {
    id.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
}
