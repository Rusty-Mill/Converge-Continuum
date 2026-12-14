//! Ancestry and supersession over immutable changes. Pure, in-memory, no I/O.
//!
//! Ancestry comes from each published change's identity-bound parent set. Replacement
//! and withdrawal are separate, additive, content-addressed records: they never
//! rewrite a published change. Dependencies are ignored here (resolution is #984).
//! See `docs/lineage-v1.md` for the normative contract.

use crate::wire::{Reader, Writer};
use crate::{
    ChangeId, Error, HASH_SHA256, MAX_WIRE_BYTES, Provenance, PublishedChange, SCHEMA_VERSION,
    canonicalize_provenance, write_hex,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

const DOMAIN: &[u8] = b"converge.continuum/supersession\0";
const TAG_REPLACED: u8 = 1;
const TAG_WITHDRAWN: u8 = 2;

/// Identity of a supersession record; a namespace distinct from change identity.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SupersessionId {
    digest: [u8; 32],
}
impl SupersessionId {
    pub fn from_parts(schema: u16, hash: u8, digest: [u8; 32]) -> Result<Self, Error> {
        if schema != SCHEMA_VERSION {
            return Err(Error::UnsupportedSchema(schema));
        }
        if hash != HASH_SHA256 {
            return Err(Error::UnsupportedHash(hash));
        }
        Ok(Self { digest })
    }
    pub fn digest(&self) -> &[u8; 32] {
        &self.digest
    }
}
impl fmt::Display for SupersessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cc-supersession:v{SCHEMA_VERSION}:sha256:")?;
        write_hex(f, &self.digest)
    }
}

/// What a record asserts about its predecessor.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Disposition {
    /// The predecessor is replaced by this (already published) change.
    Replaced(ChangeId),
    /// The predecessor is withdrawn with no replacement.
    Withdrawn,
}

/// Immutable assertion that a published change is replaced or withdrawn.
/// The predecessor's own identity and bytes are untouched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SupersessionRecord {
    id: SupersessionId,
    predecessor: ChangeId,
    disposition: Disposition,
    provenance: Provenance,
    canonical: Vec<u8>,
}
impl SupersessionRecord {
    /// Validate, canonicalize (sort work items) and identify a new record.
    pub fn new(
        predecessor: ChangeId,
        disposition: Disposition,
        mut provenance: Provenance,
    ) -> Result<Self, Error> {
        if disposition == Disposition::Replaced(predecessor.clone()) {
            return Err(Error::SelfReference);
        }
        canonicalize_provenance(&mut provenance)?;
        let canonical = encode(&predecessor, &disposition, &provenance)?;
        let id = SupersessionId {
            digest: Sha256::digest(&canonical).into(),
        };
        Ok(Self {
            id,
            predecessor,
            disposition,
            provenance,
            canonical,
        })
    }
    pub fn id(&self) -> &SupersessionId {
        &self.id
    }
    pub fn predecessor(&self) -> &ChangeId {
        &self.predecessor
    }
    pub fn disposition(&self) -> &Disposition {
        &self.disposition
    }
    pub fn provenance(&self) -> &Provenance {
        &self.provenance
    }
    pub fn canonical_bytes(&self) -> &[u8] {
        &self.canonical
    }

    /// Parse strictly canonical bytes; aliases and reordered work items are rejected.
    pub fn from_canonical(bytes: &[u8]) -> Result<Self, Error> {
        let (predecessor, disposition, provenance) = decode(bytes)?;
        let record = Self::new(predecessor, disposition, provenance)?;
        if record.canonical != bytes {
            return Err(Error::NonCanonical);
        }
        Ok(record)
    }
    /// Verify structure and expected identity at a storage boundary.
    pub fn verify(expected: &SupersessionId, bytes: &[u8]) -> Result<Self, Error> {
        let record = Self::from_canonical(bytes)?;
        if record.id() != expected {
            return Err(Error::IdentityMismatch);
        }
        Ok(record)
    }
}

fn encode(
    predecessor: &ChangeId,
    disposition: &Disposition,
    provenance: &Provenance,
) -> Result<Vec<u8>, Error> {
    let mut w = Writer(Vec::new());
    w.raw(DOMAIN)?;
    w.raw(&SCHEMA_VERSION.to_be_bytes())?;
    w.byte(HASH_SHA256)?;
    w.change(predecessor)?;
    match disposition {
        Disposition::Replaced(by) => {
            w.byte(TAG_REPLACED)?;
            w.change(by)?;
        }
        Disposition::Withdrawn => w.byte(TAG_WITHDRAWN)?,
    }
    w.field(provenance.actor.as_bytes())?;
    w.count(provenance.work_items.len())?;
    for item in &provenance.work_items {
        w.field(item.as_bytes())?;
    }
    Ok(w.0)
}

fn decode(bytes: &[u8]) -> Result<(ChangeId, Disposition, Provenance), Error> {
    if bytes.len() > MAX_WIRE_BYTES {
        return Err(Error::LimitExceeded);
    }
    let mut r = Reader(bytes);
    if r.raw(DOMAIN.len())? != DOMAIN {
        return Err(Error::NonCanonical);
    }
    let schema = r.u16()?;
    if schema != SCHEMA_VERSION {
        return Err(Error::UnsupportedSchema(schema));
    }
    let hash = r.byte()?;
    if hash != HASH_SHA256 {
        return Err(Error::UnsupportedHash(hash));
    }
    let predecessor = r.change()?;
    let disposition = match r.byte()? {
        TAG_REPLACED => Disposition::Replaced(r.change()?),
        TAG_WITHDRAWN => Disposition::Withdrawn,
        other => return Err(Error::InvalidTag(other)),
    };
    let actor = r.text()?;
    let mut work_items = Vec::new();
    for _ in 0..r.count()? {
        work_items.push(r.text()?);
    }
    if !r.0.is_empty() {
        return Err(Error::TrailingBytes);
    }
    Ok((predecessor, disposition, Provenance { actor, work_items }))
}

/// Result of an idempotent lineage insertion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Insertion {
    Added,
    AlreadyPresent,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LineageError {
    /// A parent, predecessor, replacement or queried change is not in this lineage.
    UnknownChange(ChangeId),
    /// The record would make a change (transitively) replace itself.
    ReplacementCycle(SupersessionId),
}
impl fmt::Display for LineageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownChange(id) => write!(f, "lineage: unknown change {id}"),
            Self::ReplacementCycle(id) => write!(f, "lineage: {id} creates a replacement cycle"),
        }
    }
}
impl std::error::Error for LineageError {}

/// Append-only ancestry DAG plus supersession records. Insertion order enforces that
/// every referenced change is already present, so ancestry is acyclic by construction.
#[derive(Clone, Debug, Default)]
pub struct Lineage {
    parents: BTreeMap<ChangeId, Vec<ChangeId>>,
    children: BTreeMap<ChangeId, BTreeSet<ChangeId>>,
    records: BTreeMap<SupersessionId, SupersessionRecord>,
    /// predecessor -> ids of records naming it.
    dispositions: BTreeMap<ChangeId, BTreeSet<SupersessionId>>,
    /// predecessor -> replacements.
    replacements: BTreeMap<ChangeId, BTreeSet<ChangeId>>,
}

impl Lineage {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a published change. All of its parents must already be present.
    pub fn add_change(&mut self, change: &PublishedChange) -> Result<Insertion, LineageError> {
        let id = change.id();
        if self.parents.contains_key(id) {
            return Ok(Insertion::AlreadyPresent);
        }
        let parents = change.manifest().parents();
        if let Some(missing) = parents.iter().find(|p| !self.parents.contains_key(*p)) {
            return Err(LineageError::UnknownChange(missing.clone()));
        }
        for parent in parents {
            self.children
                .entry(parent.clone())
                .or_default()
                .insert(id.clone());
        }
        self.parents.insert(id.clone(), parents.to_vec());
        Ok(Insertion::Added)
    }

    /// Add a supersession record. Its predecessor and any replacement must be present,
    /// and no change may come to replace itself through a chain of records.
    pub fn add_record(&mut self, record: &SupersessionRecord) -> Result<Insertion, LineageError> {
        if self.records.contains_key(record.id()) {
            return Ok(Insertion::AlreadyPresent);
        }
        let predecessor = record.predecessor();
        self.require(predecessor)?;
        if let Disposition::Replaced(by) = record.disposition() {
            self.require(by)?;
            if self.replacement_closure(by).contains(predecessor) {
                return Err(LineageError::ReplacementCycle(record.id().clone()));
            }
            self.replacements
                .entry(predecessor.clone())
                .or_default()
                .insert(by.clone());
        }
        self.dispositions
            .entry(predecessor.clone())
            .or_default()
            .insert(record.id().clone());
        self.records.insert(record.id().clone(), record.clone());
        Ok(Insertion::Added)
    }

    pub fn contains(&self, id: &ChangeId) -> bool {
        self.parents.contains_key(id)
    }

    /// The change's identity-bound parent set, in canonical (sorted) order.
    pub fn parents(&self, id: &ChangeId) -> Result<&[ChangeId], LineageError> {
        self.parents
            .get(id)
            .map(Vec::as_slice)
            .ok_or_else(|| LineageError::UnknownChange(id.clone()))
    }

    /// Changes naming `id` as a parent. Two or more children make `id` a fork point.
    pub fn children(&self, id: &ChangeId) -> Result<Vec<ChangeId>, LineageError> {
        self.require(id)?;
        Ok(self
            .children
            .get(id)
            .map(|c| c.iter().cloned().collect())
            .unwrap_or_default())
    }

    /// All transitive ancestors of `id`, excluding `id`, sorted.
    pub fn ancestors(&self, id: &ChangeId) -> Result<BTreeSet<ChangeId>, LineageError> {
        let mut seen = BTreeSet::new();
        let mut pending = self.parents(id)?.to_vec();
        while let Some(next) = pending.pop() {
            if seen.insert(next.clone()) {
                pending.extend_from_slice(self.parents(&next)?);
            }
        }
        Ok(seen)
    }

    /// True when `ancestor` is a strict ancestor of `descendant`.
    pub fn descends_from(
        &self,
        descendant: &ChangeId,
        ancestor: &ChangeId,
    ) -> Result<bool, LineageError> {
        self.require(ancestor)?;
        Ok(self.ancestors(descendant)?.contains(ancestor))
    }

    /// Records naming `id` as predecessor, sorted by record identity.
    pub fn dispositions(&self, id: &ChangeId) -> Result<Vec<&SupersessionRecord>, LineageError> {
        self.require(id)?;
        Ok(self
            .dispositions
            .get(id)
            .into_iter()
            .flatten()
            .filter_map(|record| self.records.get(record))
            .collect())
    }

    /// Live means no record replaces or withdraws the change.
    pub fn is_live(&self, id: &ChangeId) -> Result<bool, LineageError> {
        self.require(id)?;
        Ok(!self.dispositions.contains_key(id))
    }

    /// Live changes reachable from `id` through replacements, including `id` if live.
    /// Empty when the chain ends only in withdrawals; several when replacements diverge.
    pub fn heads(&self, id: &ChangeId) -> Result<BTreeSet<ChangeId>, LineageError> {
        self.require(id)?;
        let mut closure = self.replacement_closure(id);
        closure.insert(id.clone());
        Ok(closure
            .into_iter()
            .filter(|c| !self.dispositions.contains_key(c))
            .collect())
    }

    fn require(&self, id: &ChangeId) -> Result<(), LineageError> {
        match self.parents.contains_key(id) {
            true => Ok(()),
            false => Err(LineageError::UnknownChange(id.clone())),
        }
    }

    /// Changes reachable from `id` by following replacements, excluding `id` itself
    /// unless a cycle leads back to it (which `add_record` prevents).
    fn replacement_closure(&self, id: &ChangeId) -> BTreeSet<ChangeId> {
        let mut seen = BTreeSet::new();
        let mut pending: Vec<&ChangeId> = vec![id];
        while let Some(next) = pending.pop() {
            for by in self.replacements.get(next).into_iter().flatten() {
                if seen.insert(by.clone()) {
                    pending.push(by);
                }
            }
        }
        seen
    }
}
