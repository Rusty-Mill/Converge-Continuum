//! Render a run's answers (`answers.jsonl`) and its report (`report.txt`).
//! Both are deterministic: timings are printed separately, never pinned.
use crate::run::{Answer, Outcome, Timings};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt::Write;

/// One JSON line per change, in mainline order.
pub fn answers(outcome: &Outcome) -> String {
    outcome
        .answers
        .iter()
        .map(|answer| format!("{}\n", answer_json(answer)))
        .collect()
}

fn answer_json(answer: &Answer) -> Value {
    let related: Vec<Value> = answer
        .related
        .iter()
        .map(|(change, relations)| json!({"change": change, "relations": relations}))
        .collect();
    json!({
        "label": answer.label,
        "prs": answer.prs,
        "revision": answer.revision,
        "change": answer.change.to_string(),
        "paths": answer.paths,
        "components": answer.components,
        "files": answer.files,
        "dependents": answer.dependents,
        "unknowns": answer.unknowns,
        "evidence": {
            "direct": answer.evidence.direct,
            "propagated": answer.evidence.propagated,
            "workspace_inputs": answer.evidence.workspace_inputs,
            "unknown_paths": answer.evidence.unknown_paths,
        },
        "related": related,
        "truncated": answer.truncated,
    })
}

/// The human report: what was projected and what the queries found.
pub fn render(dataset: &str, repository: &str, outcome: &Outcome) -> String {
    let answers = &outcome.answers;
    let mut out = String::new();
    let line = &mut out;
    let cohort: usize = answers.iter().map(|a| a.prs.len()).sum();
    let outside = answers.iter().filter(|a| a.prs.is_empty()).count();
    let _ = writeln!(line, "Graph and impact queries over real history");
    let _ = writeln!(line, "dataset {dataset}");
    let _ = writeln!(line, "repository {repository}");
    let _ = writeln!(
        line,
        "revisions {} (changes {}: {outside} outside the cohort; cohort PRs {cohort})",
        outcome.revisions,
        answers.len()
    );
    let _ = writeln!(
        line,
        "workspace members {} at start, {} at end; metadata absent at {} revisions",
        outcome.members_start, outcome.members_end, outcome.absent
    );
    let _ = writeln!(
        line,
        "graph facts {} nodes {} edges {}",
        outcome.facts, outcome.nodes, outcome.edges
    );
    let _ = writeln!(line, "final graph sha256 {}", outcome.graph_sha256);
    let _ = writeln!(
        line,
        "incremental graph equal to a cold rebuild at {} checkpoints, and order-independent at the end",
        outcome.checkpoints
    );
    let _ = writeln!(line);
    let _ = writeln!(line, "Per change (n = {})", answers.len());
    stat(line, "paths touched", answers.iter().map(|a| a.paths));
    stat(
        line,
        "components reached by impact",
        answers.iter().map(|a| a.components.len()),
    );
    stat(
        line,
        "deps: members directly attributed",
        answers.iter().map(|a| a.evidence.direct.len()),
    );
    stat(
        line,
        "deps: members impacted (propagated)",
        answers.iter().map(|a| a.evidence.propagated),
    );
    stat(
        line,
        "related earlier changes",
        answers.iter().map(|a| a.related.len()),
    );
    let _ = writeln!(
        line,
        "  directly attributed members missing from impact: 0 (checked per change)"
    );
    let count = |f: &dyn Fn(&Answer) -> bool| answers.iter().filter(|a| f(a)).count();
    let _ = writeln!(
        line,
        "  changes reaching no component: {}",
        count(&|a| a.components.is_empty())
    );
    let _ = writeln!(
        line,
        "  changes touching workspace inputs: {}",
        count(&|a| a.evidence.workspace_inputs > 0)
    );
    let _ = writeln!(
        line,
        "  changes with unknown paths: {}",
        count(&|a| a.evidence.unknown_paths > 0)
    );
    let _ = writeln!(
        line,
        "  impact vs deps propagation: graph wider {}, equal {}, narrower {}",
        count(&|a| a.components.len() > a.evidence.propagated),
        count(&|a| a.components.len() == a.evidence.propagated),
        count(&|a| a.components.len() < a.evidence.propagated)
    );
    let _ = writeln!(line, "  truncated answers: {}", count(&|a| a.truncated));
    let mut unknowns: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for answer in answers {
        for (name, n) in &answer.unknowns {
            let entry = unknowns.entry(name).or_default();
            entry.0 += 1;
            entry.1 += n;
        }
    }
    for (name, (changes, total)) in unknowns {
        let _ = writeln!(line, "  unknown {name}: {total} in {changes} changes");
    }
    let mut relations: BTreeMap<&str, usize> = BTreeMap::new();
    for (_, found) in answers.iter().flat_map(|a| &a.related) {
        for relation in found {
            *relations.entry(relation).or_default() += 1;
        }
    }
    for (relation, n) in relations {
        let _ = writeln!(line, "  related pairs by {relation}: {n}");
    }
    let _ = writeln!(line);
    let _ = writeln!(line, "Widest impact");
    let mut widest: Vec<&Answer> = answers.iter().collect();
    widest.sort_by_key(|a| (std::cmp::Reverse(a.components.len()), a.revision.clone()));
    for answer in widest.iter().take(5) {
        let _ = writeln!(
            line,
            "  {} {} components from {} paths",
            answer.label,
            answer.components.len(),
            answer.paths
        );
    }
    out
}

/// `min / median / p90 / max` of `values`.
fn stat(out: &mut String, name: &str, values: impl Iterator<Item = usize>) {
    let mut values: Vec<usize> = values.collect();
    values.sort_unstable();
    let at = |q: usize| {
        values
            .get((values.len().saturating_sub(1)) * q / 100)
            .copied()
            .unwrap_or(0)
    };
    let _ = writeln!(
        out,
        "  {name}: min {} median {} p90 {} max {}",
        at(0),
        at(50),
        at(90),
        at(100)
    );
}

/// Timings, which vary between runs and machines.
pub fn timings(timings: &Timings) -> String {
    format!(
        "apply_ms={} rebuild_ms={} queries_ms={}\n",
        timings.apply.as_millis(),
        timings.rebuild.as_millis(),
        timings.queries.as_millis()
    )
}
