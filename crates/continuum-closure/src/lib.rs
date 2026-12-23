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
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Incompatibility {
    /// The change was published for a different repository.
    Repository,
    /// The change uses a different Git object format (SHA-1 versus SHA-256).
    ObjectFormat,
}

/// What the store holds for a deferred optional dependency, observed on this resolution.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Availability {
    /// Stored, verified and compatible with the target.
    Available,
    /// Not stored.
    Absent,
    /// Stored but for another repository or Git object format.
    Incompatible(Incompatibility),
    /// Stored bytes do not verify. Left as found.
    Corrupt,
}

/// An optional dependency whose target is not in the closure. Never pulled in.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Deferred {
    /// The member declaring the optional dependency.
    pub change: ChangeId,
    /// The optional dependency left out of the closure.
    pub optional: ChangeId,
    /// What the store held for `optional`; not bound into the closure identity.
    pub availability: Availability,
}

/// Identity of a resolved closure: SHA-256 of its canonical bytes.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ClosureId {
    digest: [u8; 32],
}

impl ClosureId {
    /// Name a closure by its digest, for example one read back from a record.
    /// Only [`resolve`] shows that a closure with this identity exists.
    pub fn from_digest(digest: [u8; 32]) -> Self {
        Self { digest }
    }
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
/// member, they only order members already present and are otherwise `deferred`
/// with the availability observed in the store.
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
    let deferred = deferred(store, target, &found)?;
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
    match incompatibility(target, change) {
        None => Ok(()),
        Some(reason) => Err(ClosureError::Incompatible {
            change: change.id().clone(),
            reason,
        }),
    }
}

fn incompatibility(target: &Target, change: &PublishedChange) -> Option<Incompatibility> {
    let base = change.manifest().base();
    if base.repository != target.repository {
        Some(Incompatibility::Repository)
    } else if base.revision.format() != target.revision.format() {
        Some(Incompatibility::ObjectFormat)
    } else {
        None
    }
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

fn deferred<S: ChangeStore + ?Sized>(
    store: &S,
    target: &Target,
    found: &BTreeMap<ChangeId, PublishedChange>,
) -> Result<Vec<Deferred>, ClosureError> {
    let mut deferred = Vec::new();
    for (id, change) in found {
        for dependency in change.manifest().dependencies() {
            if dependency.kind != DependencyKind::Optional || found.contains_key(&dependency.change)
            {
                continue;
            }
            deferred.push(Deferred {
                change: id.clone(),
                optional: dependency.change.clone(),
                availability: availability(store, target, &dependency.change)?,
            });
        }
    }
    deferred.sort();
    Ok(deferred)
}

/// Observe an optional target. Corruption is a status here; I/O failures still fail.
fn availability<S: ChangeStore + ?Sized>(
    store: &S,
    target: &Target,
    id: &ChangeId,
) -> Result<Availability, ClosureError> {
    let change = match store.get(id) {
        Ok(Some(change)) => change,
        Ok(None) => return Ok(Availability::Absent),
        Err(StoreError::Corrupt { .. }) => return Ok(Availability::Corrupt),
        Err(e) => return Err(e.into()),
    };
    if change.id() != id {
        return Err(ClosureError::Substituted {
            requested: id.clone(),
            returned: change.id().clone(),
        });
    }
    Ok(
        incompatibility(target, &change)
            .map_or(Availability::Available, Availability::Incompatible),
    )
}

/// Canonical closure record, layout in `docs/dependency-closure-v1.md`.
fn encode(
    target: &Target,
    roots: &[ChangeId],
    ordered: &[ChangeId],
) -> Result<Vec<u8>, ClosureError> {
    // The repository equals a validated member's (`check_target`), so it is already
    // nonempty and NUL-free; only the length bound is rechecked here.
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
