//! Resolve the exact dependency closure of published changes for a target revision.
//!
//! Reads published changes through the `ChangeStore` port and never writes. The
//! closure is pinned by exact change IDs: supersession is never consulted, so no
//! change is silently replaced. See `docs/dependency-closure-v1.md`.
#![forbid(unsafe_code)]

mod order;

use continuum_kernel::{
    ChangeId, DependencyKind, GitObjectId, HASH_SHA256, MAX_FIELD_BYTES, MAX_ITEMS, PublishedChange,
};
use continuum_store::{ChangeStore, StoreError};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

/// Closure record schema; bound into every closure identity.
pub const CLOSURE_SCHEMA: u16 = 1;
const DOMAIN: &[u8] = b"converge.continuum/closure\0";

/// The repository revision a closure is resolved for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    /// Opaque repository key; must equal every member's base repository.
    pub repository: String,
    /// The pinned authoritative revision; its Git object format must match every member.
    pub revision: GitObjectId,
}

/// Why a member cannot be resolved against the target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Incompatibility {
    /// The change was published for a different repository.
    Repository,
    /// The change uses a different Git object format (SHA-1 versus SHA-256).
    ObjectFormat,
}

/// An optional dependency whose target is not in the closure. Never pulled in.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Deferred {
    /// The member declaring the optional dependency.
    pub change: ChangeId,
    /// The optional dependency left out of the closure.
    pub optional: ChangeId,
}

/// Identity of a resolved closure: SHA-256 of its canonical bytes.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ClosureId {
    digest: [u8; 32],
}

impl ClosureId {
    /// The raw SHA-256 digest.
    pub fn digest(&self) -> &[u8; 32] {
        &self.digest
    }
}

impl fmt::Display for ClosureId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cc-closure:v{CLOSURE_SCHEMA}:sha256:")?;
        self.digest
            .iter()
            .try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

/// The exact set of published changes needed by the roots, in dependency order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Closure {
    id: ClosureId,
    target: Target,
    roots: Vec<ChangeId>,
    members: Vec<PublishedChange>,
    deferred: Vec<Deferred>,
    canonical: Vec<u8>,
}

impl Closure {
    /// Identity binding the target, the roots and the ordered members.
    pub fn id(&self) -> &ClosureId {
        &self.id
    }
    /// The revision this closure was resolved for.
    pub fn target(&self) -> &Target {
        &self.target
    }
    /// The requested changes, sorted by ID.
    pub fn roots(&self) -> &[ChangeId] {
        &self.roots
    }
    /// Every member exactly as stored, dependencies before dependents, ties by ID.
    pub fn members(&self) -> &[PublishedChange] {
        &self.members
    }
    /// Optional dependencies outside the closure, sorted.
    pub fn deferred(&self) -> &[Deferred] {
        &self.deferred
    }
    /// The canonical record whose SHA-256 is the closure ID.
    pub fn canonical_bytes(&self) -> &[u8] {
        &self.canonical
    }
}

/// Resolution failures. Nothing is written, repaired or substituted on any path.
#[derive(Debug)]
pub enum ClosureError {
    /// No root was given.
    NoRoots,
    /// The same root was given twice.
    DuplicateRoot(ChangeId),
    /// A root is not stored.
    UnknownRoot(ChangeId),
    /// `change` requires `missing`, which is not stored.
    MissingRequired { change: ChangeId, missing: ChangeId },
    /// The store answered a read of `requested` with a different change.
    Substituted {
        requested: ChangeId,
        returned: ChangeId,
    },
    /// A member cannot be resolved against the target.
    Incompatible {
        change: ChangeId,
        reason: Incompatibility,
    },
    /// Members that cannot be ordered: on a dependency cycle or depending on one.
    Cycle(Vec<ChangeId>),
    /// The closure or a field exceeds the schema-1 limits.
    LimitExceeded,
    /// A read failed, including a corrupt stored change.
    Store(StoreError),
}

impl fmt::Display for ClosureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoRoots => write!(f, "closure: no roots"),
            Self::DuplicateRoot(id) => write!(f, "closure: duplicate root {id}"),
            Self::UnknownRoot(id) => write!(f, "closure: unknown root {id}"),
            Self::MissingRequired { change, missing } => {
                write!(f, "closure: {change} requires unstored {missing}")
            }
            Self::Substituted {
                requested,
                returned,
            } => write!(f, "closure: read of {requested} returned {returned}"),
            Self::Incompatible { change, reason } => {
                write!(
                    f,
                    "closure: {change} is incompatible with target: {reason:?}"
                )
            }
            Self::Cycle(ids) => write!(f, "closure: {} members cannot be ordered", ids.len()),
            Self::LimitExceeded => write!(f, "closure: limit exceeded"),
            Self::Store(e) => write!(f, "closure: {e}"),
        }
    }
}

impl std::error::Error for ClosureError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(e) => Some(e),
            _ => None,
        }
    }
}

impl From<StoreError> for ClosureError {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

/// Resolve the closure of `roots` over required dependencies for `target`.
///
/// Required dependencies are followed transitively; optional ones never add a
/// member, they only order members already present and are otherwise `deferred`.
/// Integration status is not consulted: unintegrated changes resolve like any other.
pub fn resolve<S: ChangeStore + ?Sized>(
    store: &S,
    target: &Target,
    roots: &[ChangeId],
) -> Result<Closure, ClosureError> {
    let roots = canonical_roots(roots)?;
    let mut found = collect(store, target, &roots)?;
    let graph: BTreeMap<ChangeId, BTreeSet<ChangeId>> = found
        .iter()
        .map(|(id, change)| (id.clone(), dependency_ids(change)))
        .collect();
    let ordered = order::order(&graph).map_err(ClosureError::Cycle)?;
    let deferred = deferred(&found);
    let canonical = encode(target, &roots, &ordered)?;
    let members = ordered.iter().filter_map(|id| found.remove(id)).collect();
    Ok(Closure {
        id: ClosureId {
            digest: Sha256::digest(&canonical).into(),
        },
        target: target.clone(),
        roots,
        members,
        deferred,
        canonical,
    })
}

fn canonical_roots(roots: &[ChangeId]) -> Result<Vec<ChangeId>, ClosureError> {
    if roots.is_empty() {
        return Err(ClosureError::NoRoots);
    }
    if roots.len() > MAX_ITEMS {
        return Err(ClosureError::LimitExceeded);
    }
    let mut sorted = roots.to_vec();
    sorted.sort();
    if let Some(pair) = sorted.windows(2).find(|w| w[0] == w[1]) {
        return Err(ClosureError::DuplicateRoot(pair[0].clone()));
    }
    Ok(sorted)
}

/// Walk required dependencies from the roots, in ID order so errors are deterministic.
fn collect<S: ChangeStore + ?Sized>(
    store: &S,
    target: &Target,
    roots: &[ChangeId],
) -> Result<BTreeMap<ChangeId, PublishedChange>, ClosureError> {
    // Pending ID -> the member that requires it (`None` for a root).
    let mut pending: BTreeMap<ChangeId, Option<ChangeId>> =
        roots.iter().map(|id| (id.clone(), None)).collect();
    let mut found = BTreeMap::new();
    while let Some((id, required_by)) = pending.pop_first() {
        if found.len() >= MAX_ITEMS {
            return Err(ClosureError::LimitExceeded);
        }
        let change = fetch(store, &id, required_by)?;
        check_target(target, &change)?;
        for dependency in change.manifest().dependencies() {
            if dependency.kind == DependencyKind::Required
                && !found.contains_key(&dependency.change)
            {
                pending
                    .entry(dependency.change.clone())
                    .or_insert_with(|| Some(id.clone()));
            }
        }
        found.insert(id, change);
    }
    Ok(found)
}

fn fetch<S: ChangeStore + ?Sized>(
    store: &S,
    id: &ChangeId,
    required_by: Option<ChangeId>,
) -> Result<PublishedChange, ClosureError> {
    let Some(change) = store.get(id)? else {
        return Err(match required_by {
            None => ClosureError::UnknownRoot(id.clone()),
            Some(change) => ClosureError::MissingRequired {
                change,
                missing: id.clone(),
            },
        });
    };
    if change.id() != id {
        return Err(ClosureError::Substituted {
            requested: id.clone(),
            returned: change.id().clone(),
        });
    }
    Ok(change)
}

fn check_target(target: &Target, change: &PublishedChange) -> Result<(), ClosureError> {
    let base = change.manifest().base();
    let reason = if base.repository != target.repository {
        Incompatibility::Repository
    } else if base.revision.format() != target.revision.format() {
        Incompatibility::ObjectFormat
    } else {
        return Ok(());
    };
    Err(ClosureError::Incompatible {
        change: change.id().clone(),
        reason,
    })
}

/// Every declared dependency, required or optional; ordering ignores non-members.
fn dependency_ids(change: &PublishedChange) -> BTreeSet<ChangeId> {
    change
        .manifest()
        .dependencies()
        .iter()
        .map(|d| d.change.clone())
        .collect()
}

fn deferred(found: &BTreeMap<ChangeId, PublishedChange>) -> Vec<Deferred> {
    let mut deferred: Vec<Deferred> = found
        .iter()
        .flat_map(|(id, change)| {
            change
                .manifest()
                .dependencies()
                .iter()
                .filter(|d| !found.contains_key(&d.change))
                .map(|d| Deferred {
                    change: id.clone(),
                    optional: d.change.clone(),
                })
        })
        .collect();
    deferred.sort();
    deferred
}

/// Canonical closure record, layout in `docs/dependency-closure-v1.md`.
fn encode(
    target: &Target,
    roots: &[ChangeId],
    ordered: &[ChangeId],
) -> Result<Vec<u8>, ClosureError> {
    if target.repository.len() > MAX_FIELD_BYTES {
        return Err(ClosureError::LimitExceeded);
    }
    let mut out = DOMAIN.to_vec();
    out.extend_from_slice(&CLOSURE_SCHEMA.to_be_bytes());
    out.push(HASH_SHA256);
    out.extend_from_slice(&length(target.repository.len())?);
    out.extend_from_slice(target.repository.as_bytes());
    out.push(target.revision.format());
    out.extend_from_slice(target.revision.as_bytes());
    for list in [roots, ordered] {
        out.extend_from_slice(&length(list.len())?);
        for id in list {
            out.extend_from_slice(&id.schema_version().to_be_bytes());
            out.push(id.hash_algorithm());
            out.extend_from_slice(id.digest());
        }
    }
    Ok(out)
}

fn length(len: usize) -> Result<[u8; 4], ClosureError> {
    u32::try_from(len)
        .map(u32::to_be_bytes)
        .map_err(|_| ClosureError::LimitExceeded)
}
