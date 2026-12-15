//! Pairwise classification over a resolved closure. Pure: no I/O.

use crate::{AssessError, Finding, Gap, Kind, MAX_PAIRS, Pair, Participant, Relation, Snapshots};
use continuum_closure::Closure;
use continuum_deps::{Evidence, Status, attribute};
use continuum_git::{ObjectKind, ObjectReader, read_verified, verify_result_tree};
use continuum_kernel::{ChangeId, GitObjectId, GitPath, Modification, PublishedChange};
use std::collections::{BTreeMap, BTreeSet};

/// What one member contributes to pair analysis.
struct Member<'a> {
    change: &'a PublishedChange,
    /// Transitive dependencies within the closure.
    depends_on: BTreeSet<ChangeId>,
    /// Package -> strongest status, when evidence was supplied.
    components: Option<BTreeMap<String, Status>>,
    gap: Option<Gap>,
}

pub(crate) fn classify(
    closure: &Closure,
    git: &mut dyn ObjectReader,
    snapshots: &BTreeMap<ChangeId, Snapshots>,
) -> Result<(Vec<Participant>, Vec<Pair>), AssessError> {
    let members = members(closure, git, snapshots)?;
    let count = members.len();
    if count.saturating_sub(1).saturating_mul(count) / 2 > MAX_PAIRS {
        return Err(AssessError::LimitExceeded);
    }
    let participants = members
        .iter()
        .map(|m| Participant {
            change: m.change.id().clone(),
            evidence: snapshots
                .get(m.change.id())
                .map(|s| (s.base.clone(), s.result.clone())),
            gap: m.gap,
        })
        .collect();
    let mut pairs = Vec::new();
    for (i, first) in members.iter().enumerate() {
        for second in &members[i + 1..] {
            pairs.push(pair(first, second));
        }
    }
    Ok((participants, pairs))
}

/// Members sorted by change ID, with transitive dependencies and evidence checked.
fn members<'a>(
    closure: &'a Closure,
    git: &mut dyn ObjectReader,
    snapshots: &BTreeMap<ChangeId, Snapshots>,
) -> Result<Vec<Member<'a>>, AssessError> {
    let ids: BTreeSet<&ChangeId> = closure.members().iter().map(|c| c.id()).collect();
    if let Some(unrelated) = snapshots.keys().find(|id| !ids.contains(id)) {
        return Err(AssessError::UnrelatedEvidence(unrelated.clone()));
    }
    // Closure members come dependencies first, so one pass sees every dependency.
    let mut depends_on: BTreeMap<&ChangeId, BTreeSet<ChangeId>> = BTreeMap::new();
    for change in closure.members() {
        let mut all = BTreeSet::new();
        for dependency in change.manifest().dependencies() {
            if let Some(transitive) = depends_on.get(&dependency.change) {
                all.insert(dependency.change.clone());
                all.extend(transitive.iter().cloned());
            }
        }
        depends_on.insert(change.id(), all);
    }
    let mut members = Vec::with_capacity(closure.members().len());
    for change in closure.members() {
        let found = match snapshots.get(change.id()) {
            None => None,
            Some(pinned) => Some(evidence(git, change, pinned)?),
        };
        members.push(Member {
            change,
            depends_on: depends_on.remove(change.id()).unwrap_or_default(),
            components: found.as_ref().map(components),
            gap: match &found {
                None => Some(Gap::NoEvidence),
                Some(e) if e.has_unknown() => Some(Gap::UnattributedPaths),
                Some(_) => None,
            },
        });
    }
    members.sort_by(|a, b| a.change.id().cmp(b.change.id()));
    Ok(members)
}

/// Verify both snapshots against the change, then attribute its exact transitions.
fn evidence(
    git: &mut dyn ObjectReader,
    change: &PublishedChange,
    pinned: &Snapshots,
) -> Result<Evidence, AssessError> {
    let manifest = change.manifest();
    let mismatch = || AssessError::EvidenceMismatch(change.id().clone());
    if pinned.base.revision != manifest.base().revision {
        return Err(mismatch());
    }
    let git_error = |error| AssessError::Git {
        change: change.id().clone(),
        error,
    };
    let tree = commit_tree(git, &pinned.result.revision).map_err(git_error)?;
    match verify_result_tree(git, &manifest.base().tree, manifest.modifications(), &tree) {
        Ok(()) => {}
        Err(continuum_git::Error::ResultMismatch { .. }) => return Err(mismatch()),
        Err(error) => return Err(git_error(error)),
    }
    Ok(attribute(
        pinned.base.clone(),
        pinned.result.clone(),
        manifest.modifications(),
    ))
}

/// The tree of a verified commit object: its first header line, `tree <hex>`.
fn commit_tree(
    git: &mut dyn ObjectReader,
    commit: &GitObjectId,
) -> Result<GitObjectId, continuum_git::Error> {
    let bytes = read_verified(git, commit, ObjectKind::Commit)?;
    let malformed = || continuum_git::Error::MalformedCommit(commit.clone());
    let line = bytes.split(|b| *b == b'\n').next().ok_or_else(malformed)?;
    let hex = line.strip_prefix(b"tree ").ok_or_else(malformed)?;
    let hex = std::str::from_utf8(hex).map_err(|_| malformed())?;
    GitObjectId::from_hex(commit.format(), hex).map_err(|_| malformed())
}

/// Each impacted package with the strongest status over both revisions.
fn components(evidence: &Evidence) -> BTreeMap<String, Status> {
    let mut strongest = BTreeMap::new();
    for impact in &evidence.impacts {
        let entry = strongest
            .entry(impact.package.clone())
            .or_insert(Status::Unknown);
        *entry = (*entry).max(impact.status);
    }
    strongest
}

fn pair(first: &Member, second: &Member) -> Pair {
    let (a, b) = (first.change.id(), second.change.id());
    let relation = if second.depends_on.contains(a) {
        Some((a, b))
    } else if first.depends_on.contains(b) {
        Some((b, a))
    } else {
        None
    };
    if let Some((dependency, dependent)) = relation {
        return Pair {
            first: a.clone(),
            second: b.clone(),
            relation: Relation::Ordered {
                dependency: dependency.clone(),
                dependent: dependent.clone(),
            },
            findings: Vec::new(),
            kinds: BTreeSet::from([Kind::StructuralDependency]),
        };
    }
    let mut findings = path_findings(
        first.change.manifest().modifications(),
        second.change.manifest().modifications(),
    );
    if let (Some(x), Some(y)) = (&first.components, &second.components) {
        findings.extend(x.iter().filter_map(|(package, status)| {
            y.get(package).map(|other| Finding::SharedComponent {
                package: package.clone(),
                first: *status,
                second: *other,
            })
        }));
    }
    findings.sort();
    let mut kinds: BTreeSet<Kind> = findings.iter().map(Finding::kind).collect();
    if first.gap.is_some() || second.gap.is_some() {
        kinds.insert(Kind::Unknown);
    }
    if kinds.is_empty() {
        kinds.insert(Kind::Independent);
    }
    Pair {
        first: a.clone(),
        second: b.clone(),
        relation: Relation::Concurrent,
        findings,
        kinds,
    }
}

/// Same-path overlaps, and a file in one change with paths under it in the other.
fn path_findings(first: &[Modification], second: &[Modification]) -> Vec<Finding> {
    let by_path = |mods: &[Modification]| -> BTreeMap<Vec<u8>, (GitPath, usize)> {
        mods.iter()
            .enumerate()
            .map(|(i, m)| (m.path.as_bytes().to_vec(), (m.path.clone(), i)))
            .collect()
    };
    let (x, y) = (by_path(first), by_path(second));
    let mut findings = Vec::new();
    for (bytes, (path, i)) in &x {
        if let Some((_, j)) = y.get(bytes) {
            let (m, n) = (&first[*i], &second[*j]);
            findings.push(Finding::OverlappingPath {
                path: path.clone(),
                identical: m.before == n.before && m.after == n.after,
            });
        }
    }
    for (inner, outer) in [(&x, &y), (&y, &x)] {
        for (bytes, (nested, _)) in inner {
            for (at, _) in bytes.iter().enumerate().filter(|(_, b)| **b == b'/') {
                if let Some((file, _)) = outer.get(&bytes[..at]) {
                    findings.push(Finding::NestedPath {
                        file: file.clone(),
                        nested: nested.clone(),
                    });
                }
            }
        }
    }
    findings
}
