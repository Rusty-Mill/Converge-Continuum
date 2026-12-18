//! Project a decoded mainline into the graph and query every change. Pure.
//!
//! Each step applies, in this order of computation, the change itself, the
//! containment ownership of its touched paths (from `continuum_deps::attribute`
//! against the previous revision) and the component statements at its
//! revision. Every `checkpoint` steps, and after the last, the incremental
//! graph must equal a cold [`Graph::rebuild`] from the current facts, and the
//! final graph must also equal a rebuild from those facts in reverse key
//! order. After a change is applied, `impact` and `related` are asked about
//! it at its own revision.
use crate::Error;
use crate::fixture::{Sample, Step};
use continuum_closure::Target;
use continuum_deps::{
    Evidence, Metadata, PathClass, Side, Snapshot, Status, attribute, component_observations,
    ownership_observations,
};
use continuum_graph::{Fact, FactKey, Graph, Key, NodeId, TraversalLimits};
use continuum_impact::{Relation, Unknown, impact, related};
use continuum_kernel::ChangeId;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

/// Effectively unbounded, so answers are complete; `truncated` is reported.
pub const LIMITS: TraversalLimits = TraversalLimits {
    max_depth: 64,
    max_nodes: 100_000,
};

/// What `continuum_deps` itself says about one change, for comparison.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EvidenceCounts {
    /// Result-side members a touched path is directly attributed to.
    pub direct: BTreeSet<String>,
    /// Result-side members impacted, directly or along reverse dependencies.
    pub propagated: usize,
    /// Distinct touched workspace inputs (root manifest, lockfile, toolchain, config).
    pub workspace_inputs: usize,
    /// Distinct touched paths with an `Unknown` entry on either side.
    pub unknown_paths: usize,
}

/// Query answers for one change, at the revision it landed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    /// [`label`] of the step.
    pub label: String,
    pub prs: Vec<u64>,
    pub revision: String,
    pub change: ChangeId,
    pub paths: usize,
    /// Components `impact` reached, by name.
    pub components: Vec<String>,
    /// Files `impact` reached.
    pub files: usize,
    pub dependents: usize,
    pub unknowns: BTreeMap<&'static str, usize>,
    pub evidence: EvidenceCounts,
    /// Related earlier changes (by label) and the relations found.
    pub related: Vec<(String, Vec<&'static str>)>,
    pub truncated: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Timings {
    pub apply: Duration,
    pub rebuild: Duration,
    pub queries: Duration,
}

/// Everything a run found. All fields but `timings` are deterministic.
#[derive(Clone, Debug)]
pub struct Outcome {
    pub answers: Vec<Answer>,
    pub revisions: usize,
    pub checkpoints: usize,
    pub facts: usize,
    pub nodes: usize,
    pub edges: usize,
    /// SHA-256 of the final graph's text dump.
    pub graph_sha256: String,
    pub members_start: usize,
    pub members_end: usize,
    pub absent: usize,
    pub timings: Timings,
}

/// Run the whole sample, checking rebuild equivalence every `checkpoint` steps.
pub fn run(sample: &Sample, checkpoint: usize) -> Result<Outcome, Error> {
    let repository = Key::new(sample.repository.clone()).map_err(check)?;
    let labels: BTreeMap<ChangeId, String> = sample
        .steps
        .iter()
        .filter_map(|step| Some((step.change.as_ref()?.id().clone(), label(step))))
        .collect();
    let mut graph = Graph::new();
    let mut facts: BTreeMap<FactKey, Fact> = BTreeMap::new();
    let mut components_from: Option<&Snapshot> = None;
    let mut timings = Timings::default();
    let mut answers = Vec::new();
    let mut checkpoints = 0;
    let last = sample.steps.len().saturating_sub(1);
    for (index, step) in sample.steps.iter().enumerate() {
        let mut step_facts = Vec::new();
        let mut evidence = None;
        if let (Some(change), Some(previous)) = (&step.change, index.checked_sub(1)) {
            let base = sample.steps[previous].snapshot.clone();
            let found = attribute(
                base,
                step.snapshot.clone(),
                change.manifest().modifications(),
            );
            step_facts.push(Fact::Change(change.clone()));
            step_facts.extend(observations(ownership_observations(&repository, &found))?);
            evidence = Some(found);
        }
        step_facts.extend(observations(component_observations(
            &repository,
            components_from,
            &step.snapshot,
        ))?);
        if matches!(step.snapshot.metadata, Metadata::Observed { .. }) {
            components_from = Some(&step.snapshot);
        }
        let started = Instant::now();
        for fact in step_facts {
            graph.apply(&fact);
            facts.insert(fact.key(), fact);
        }
        timings.apply += started.elapsed();
        if let (Some(change), Some(evidence)) = (&step.change, &evidence) {
            let started = Instant::now();
            answers.push(answer(
                &graph,
                &sample.repository,
                step,
                change.id(),
                evidence,
                &labels,
            )?);
            timings.queries += started.elapsed();
        }
        if index % checkpoint.max(1) == 0 || index == last {
            let started = Instant::now();
            let rebuilt = Graph::rebuild(facts.values().cloned());
            timings.rebuild += started.elapsed();
            if rebuilt != graph || rebuilt.to_string() != graph.to_string() {
                return Err(Error::Check(format!(
                    "incremental graph differs from a cold rebuild after {}",
                    step_label(step)
                )));
            }
            checkpoints += 1;
        }
    }
    if Graph::rebuild(facts.values().rev().cloned()) != graph {
        return Err(Error::Check("rebuild depends on fact order".to_owned()));
    }
    Ok(Outcome {
        answers,
        revisions: sample.steps.len(),
        checkpoints,
        facts: facts.len(),
        nodes: graph.node_count(),
        edges: graph.edge_count(),
        graph_sha256: crate::sha256(graph.to_string().as_bytes()),
        members_start: members(sample.steps.first()),
        members_end: members(sample.steps.last()),
        absent: sample
            .steps
            .iter()
            .filter(|s| matches!(s.snapshot.metadata, Metadata::Absent { .. }))
            .count(),
        timings,
    })
}

fn answer(
    graph: &Graph,
    repository: &str,
    step: &Step,
    change: &ChangeId,
    evidence: &Evidence,
    labels: &BTreeMap<ChangeId, String>,
) -> Result<Answer, Error> {
    let target = Target {
        repository: repository.to_owned(),
        revision: step.revision.clone(),
    };
    let found = impact(graph, &target, change, LIMITS).map_err(check)?;
    let near = related(graph, &target, change, LIMITS).map_err(check)?;
    let mut components = Vec::new();
    let mut files = 0;
    for finding in &found.interfaces {
        match &finding.node {
            NodeId::Component { name, .. } => components.push(name.as_str().to_owned()),
            NodeId::File { .. } => files += 1,
            _ => {}
        }
    }
    components.sort();
    let counts = evidence_counts(evidence);
    let missing: Vec<&String> = counts
        .direct
        .iter()
        .filter(|name| components.binary_search(name).is_err())
        .collect();
    if !missing.is_empty() {
        return Err(Error::Check(format!(
            "{}: directly attributed members {missing:?} not reached by impact",
            step_label(step)
        )));
    }
    let mut unknowns = BTreeMap::new();
    for unknown in &found.unknowns {
        *unknowns.entry(unknown_name(unknown)).or_insert(0) += 1;
    }
    let related = near
        .related
        .iter()
        .map(|other| {
            let name = match &other.change {
                NodeId::Change(id) => labels.get(id).cloned().unwrap_or_else(|| id.to_string()),
                node => node.to_string(),
            };
            let relations = other
                .reasons
                .iter()
                .map(|r| relation_name(r.relation))
                .collect();
            (name, relations)
        })
        .collect();
    Ok(Answer {
        label: label(step),
        prs: step.prs.clone(),
        revision: continuum_git::hex(&step.revision),
        change: change.clone(),
        paths: evidence_paths(evidence),
        components,
        files,
        dependents: found.dependents.len(),
        unknowns,
        evidence: counts,
        related,
        truncated: found.truncated || near.truncated,
    })
}

fn evidence_counts(evidence: &Evidence) -> EvidenceCounts {
    let mut counts = EvidenceCounts::default();
    let (mut unknown, mut inputs) = (BTreeSet::new(), BTreeSet::new());
    for path in &evidence.paths {
        if path.status == Status::Unknown {
            unknown.insert(&path.path);
        }
        if path.class == PathClass::WorkspaceInput {
            inputs.insert(&path.path);
        }
        let direct = matches!(
            path.class,
            PathClass::Manifest
                | PathClass::TargetRoot(_)
                | PathClass::BuildScript
                | PathClass::Contained
        );
        if let (Side::Result, true, Some(package)) = (path.side, direct, &path.package) {
            counts.direct.insert(package.clone());
        }
    }
    counts.unknown_paths = unknown.len();
    counts.workspace_inputs = inputs.len();
    counts.propagated = evidence
        .impacts
        .iter()
        .filter(|impact| impact.side == Side::Result)
        .count();
    counts
}

/// Distinct touched paths.
fn evidence_paths(evidence: &Evidence) -> usize {
    evidence
        .paths
        .iter()
        .map(|path| &path.path)
        .collect::<BTreeSet<_>>()
        .len()
}

fn observations(
    found: Result<Vec<continuum_graph::Observation>, continuum_deps::Error>,
) -> Result<impl Iterator<Item = Fact>, Error> {
    Ok(found.map_err(check)?.into_iter().map(Fact::Observation))
}

fn members(step: Option<&Step>) -> usize {
    match step.map(|s| &s.snapshot.metadata) {
        Some(Metadata::Observed { workspace, .. }) => workspace.members.len(),
        _ => 0,
    }
}

/// `pr:N` (`pr:N+M` for a merge of several), or the revision for a commit
/// outside the cohort.
pub fn label(step: &Step) -> String {
    if step.prs.is_empty() {
        return format!("rev:{}", continuum_git::hex(&step.revision));
    }
    let numbers: Vec<String> = step.prs.iter().map(u64::to_string).collect();
    format!("pr:{}", numbers.join("+"))
}

fn step_label(step: &Step) -> String {
    format!("{} ({})", label(step), continuum_git::hex(&step.revision))
}

pub fn unknown_name(unknown: &Unknown) -> &'static str {
    match unknown {
        Unknown::NotInGraph(_) => "not_in_graph",
        Unknown::Unowned(_) => "unowned",
        Unknown::Uncovered(_) => "uncovered",
        Unknown::Unmaterialized(_) => "unmaterialized",
        Unknown::InteractionUnassessed => "interaction_unassessed",
    }
}

pub fn relation_name(relation: Relation) -> &'static str {
    match relation {
        Relation::SharedPath => "shared_path",
        Relation::SharedComponent => "shared_component",
        Relation::Ancestry => "ancestry",
        Relation::Dependency => "dependency",
        Relation::Supersession => "supersession",
    }
}

fn check(error: impl std::fmt::Display) -> Error {
    Error::Check(error.to_string())
}
