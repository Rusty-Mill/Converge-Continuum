//! Classify how the changes of one integration candidate may interact.
//!
//! Detection only: nothing is merged, resolved, ranked or authorized. A pair with
//! no detected interaction is `Independent`, a planning signal and never proof of
//! semantic independence. See `docs/conflict-classification-v1.md`.
#![forbid(unsafe_code)]

mod classify;
mod record;

use continuum_closure::{ClosureError, ClosureId, Incompatibility, Target, resolve};
use continuum_deps::{Snapshot, Status};
use continuum_git::ObjectReader;
use continuum_kernel::{ChangeId, GitPath, MAX_ITEMS};
use continuum_store::ChangeStore;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

/// Assessment record schema; bound into every assessment identity.
pub const ASSESSMENT_SCHEMA: u16 = 1;

/// What a pair, or a whole assessment, was classified as. Unordered: no severity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    /// Concurrent, fully analyzed and no interaction detected. Not proof of independence.
    Independent,
    /// One change depends on the other; they are integrated in that order.
    StructuralDependency,
    /// Path-level overlap between concurrent changes.
    Structural,
    /// The candidate's dependency closure could not be resolved.
    Dependency,
    /// Concurrent changes affect a shared component: a risk signal, not a verdict.
    SemanticRisk,
    /// Something needed for the analysis was unavailable or unattributable.
    Unknown,
}

/// How the two changes of a pair relate within the closure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Relation {
    /// Neither depends on the other, transitively.
    Concurrent,
    /// `dependent` depends on `dependency`, directly or transitively.
    Ordered {
        dependency: ChangeId,
        dependent: ChangeId,
    },
}

/// One detected interaction between two concurrent changes.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Finding {
    /// Both change `path`; `identical` when both transitions are the same.
    OverlappingPath { path: GitPath, identical: bool },
    /// One change touches `file` and the other a path under `file/`.
    NestedPath { file: GitPath, nested: GitPath },
    /// Both changes' dependency evidence names `package` as possibly affected,
    /// with the strongest status each change's evidence gives it.
    SharedComponent {
        package: String,
        first: Status,
        second: Status,
    },
}

impl Finding {
    /// The classification this finding contributes.
    pub fn kind(&self) -> Kind {
        match self {
            Self::OverlappingPath { .. } | Self::NestedPath { .. } => Kind::Structural,
            Self::SharedComponent { .. } => Kind::SemanticRisk,
        }
    }
}

/// Why a change's interactions could only be partly analyzed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Gap {
    /// No dependency evidence was supplied for the change.
    NoEvidence,
    /// Some paths could not be linked to any package (`Evidence::has_unknown`).
    UnattributedPaths,
}

/// Cargo metadata pinned for one change: at its base revision and at a commit
/// whose tree is exactly the change's result. Both bindings are verified.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshots {
    pub base: Snapshot,
    pub result: Snapshot,
}

/// A member of the closure, with the provenance of the evidence used for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Participant {
    pub change: ChangeId,
    /// Base and result snapshots (revision and analyzer) the evidence came from.
    pub evidence: Option<(Snapshot, Snapshot)>,
    pub gap: Option<Gap>,
}

/// The classification of two members, `first < second` by change ID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pair {
    pub first: ChangeId,
    pub second: ChangeId,
    pub relation: Relation,
    /// Sorted; always empty for an ordered pair.
    pub findings: Vec<Finding>,
    pub kinds: BTreeSet<Kind>,
}

/// A required change is missing, incompatible or cyclic against the target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DependencyConflict {
    UnknownRoot(ChangeId),
    MissingRequired {
        change: ChangeId,
        missing: ChangeId,
    },
    Incompatible {
        change: ChangeId,
        reason: Incompatibility,
    },
    Cycle(Vec<ChangeId>),
}

/// What was assessed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The closure resolved; every pair of its members is classified.
    Resolved {
        closure: ClosureId,
        participants: Vec<Participant>,
        pairs: Vec<Pair>,
    },
    /// The closure did not resolve, so no pair could be classified.
    Unresolved(DependencyConflict),
}

/// The detection method, recorded in every assessment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Detector {
    pub name: &'static str,
    pub version: &'static str,
    pub method: &'static str,
}

/// This crate's detector.
pub const DETECTOR: Detector = Detector {
    name: env!("CARGO_PKG_NAME"),
    version: env!("CARGO_PKG_VERSION"),
    method: "path-overlap+component-impact/1",
};

/// Identity of an assessment: SHA-256 of its canonical bytes.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AssessmentId {
    digest: [u8; 32],
}

impl AssessmentId {
    /// The raw SHA-256 digest.
    pub fn digest(&self) -> &[u8; 32] {
        &self.digest
    }
}

impl fmt::Display for AssessmentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cc-assessment:v{ASSESSMENT_SCHEMA}:sha256:")?;
        self.digest
            .iter()
            .try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

/// A finalized, immutable assessment. A reassessment is a new value with a new ID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Assessment {
    id: AssessmentId,
    target: Target,
    roots: Vec<ChangeId>,
    outcome: Outcome,
    canonical: Vec<u8>,
}

impl Assessment {
    /// Identity binding target, roots, detector, evidence provenance and outcome.
    pub fn id(&self) -> &AssessmentId {
        &self.id
    }
    /// The candidate revision.
    pub fn target(&self) -> &Target {
        &self.target
    }
    /// The requested changes, sorted by ID.
    pub fn roots(&self) -> &[ChangeId] {
        &self.roots
    }
    pub fn outcome(&self) -> &Outcome {
        &self.outcome
    }
    /// The detector this crate records.
    pub fn detector(&self) -> &'static Detector {
        &DETECTOR
    }
    /// Every kind found: `{Dependency}` when unresolved, else the union over pairs.
    pub fn kinds(&self) -> BTreeSet<Kind> {
        match &self.outcome {
            Outcome::Unresolved(_) => BTreeSet::from([Kind::Dependency]),
            Outcome::Resolved { pairs, .. } => {
                pairs.iter().flat_map(|p| p.kinds.iter().copied()).collect()
            }
        }
    }
    /// The canonical record whose SHA-256 is the assessment ID.
    pub fn canonical_bytes(&self) -> &[u8] {
        &self.canonical
    }
}

/// Failures that leave nothing to classify. Nothing is written on any path.
#[derive(Debug)]
pub enum AssessError {
    /// Closure resolution failed for a reason other than a dependency conflict:
    /// invalid roots, a store read, corruption or a substituting adapter.
    Closure(ClosureError),
    /// Snapshots were supplied for a change outside the closure.
    UnrelatedEvidence(ChangeId),
    /// The base snapshot is not at the change's base revision, or the result
    /// snapshot's commit tree is not the change's exact result.
    EvidenceMismatch(ChangeId),
    /// Git could not verify a change's result snapshot.
    Git {
        change: ChangeId,
        error: continuum_git::Error,
    },
    /// More pairs than the schema-1 list limit, or an oversized field.
    LimitExceeded,
}

impl fmt::Display for AssessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closure(e) => write!(f, "assessment: {e}"),
            Self::UnrelatedEvidence(id) => write!(f, "assessment: evidence for non-member {id}"),
            Self::EvidenceMismatch(id) => write!(f, "assessment: evidence does not match {id}"),
            Self::Git { change, error } => {
                write!(f, "assessment: cannot verify result of {change}: {error}")
            }
            Self::LimitExceeded => write!(f, "assessment: limit exceeded"),
        }
    }
}

impl std::error::Error for AssessError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Closure(e) => Some(e),
            Self::Git { error, .. } => Some(error),
            _ => None,
        }
    }
}

/// Assess the candidate formed by `roots` for `target`.
///
/// Resolves the dependency closure, then classifies every pair of members.
/// `snapshots` maps members to pinned Cargo metadata. Each is verified against
/// the change through `git`, and dependency evidence is attributed here from the
/// change's exact transitions, never taken from the caller. A member without
/// snapshots is analyzed by paths only and is `Unknown` in every concurrent pair.
pub fn assess<S: ChangeStore + ?Sized>(
    store: &S,
    git: &mut dyn ObjectReader,
    target: &Target,
    roots: &[ChangeId],
    snapshots: &BTreeMap<ChangeId, Snapshots>,
) -> Result<Assessment, AssessError> {
    let mut sorted_roots = roots.to_vec();
    sorted_roots.sort();
    let outcome = match resolve(store, target, roots) {
        Ok(closure) => {
            let (participants, pairs) = classify::classify(&closure, git, snapshots)?;
            Outcome::Resolved {
                closure: closure.id().clone(),
                participants,
                pairs,
            }
        }
        Err(e) => Outcome::Unresolved(dependency_conflict(e)?),
    };
    let canonical = record::encode(target, &sorted_roots, &outcome)?;
    Ok(Assessment {
        id: AssessmentId {
            digest: Sha256::digest(&canonical).into(),
        },
        target: target.clone(),
        roots: sorted_roots,
        outcome,
        canonical,
    })
}

fn dependency_conflict(e: ClosureError) -> Result<DependencyConflict, AssessError> {
    Ok(match e {
        ClosureError::UnknownRoot(id) => DependencyConflict::UnknownRoot(id),
        ClosureError::MissingRequired { change, missing } => {
            DependencyConflict::MissingRequired { change, missing }
        }
        ClosureError::Incompatible { change, reason } => {
            DependencyConflict::Incompatible { change, reason }
        }
        ClosureError::Cycle(ids) => DependencyConflict::Cycle(ids),
        other => return Err(AssessError::Closure(other)),
    })
}

/// Pair-count limit, matching the schema-1 list limit.
const MAX_PAIRS: usize = MAX_ITEMS;
