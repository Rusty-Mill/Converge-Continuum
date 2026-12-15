//! Impact and relatedness query cost over the #905 synthetic workload.
//!
//! `cargo run --release --locked -p continuum-impact --example impact_bench -- [small|medium|large]`
//!
//! Prints `key=value` lines like `graph_bench`. Every sampled answer is
//! checked for build-order independence (the same query on a shuffled build),
//! and full impact answers against the workload's known reach: the component
//! ring makes every component part of every change's impact. A failed check
//! exits non-zero instead of reporting a time.
#[path = "../../continuum-graph/tests/support/report.rs"]
mod report;
#[path = "../../continuum-graph/tests/support/workload.rs"]
mod workload;

use continuum_closure::Target;
use continuum_graph::{Fact, Graph, NodeId, TraversalLimits};
use continuum_impact::{Impact, Relatedness, impact, related};
use continuum_kernel::ChangeId;
use report::{check, environment, proc_status_kib, report, report_per, timed};
use std::process::ExitCode;
use workload::{REPO, Shape, component, revision, shuffled};

const SEED: u64 = 905;
const SAMPLES: usize = 100;
/// The bound an interactive caller would use.
const WIDE: TraversalLimits = TraversalLimits {
    max_depth: 8,
    max_nodes: 256,
};
/// Effectively unbounded: every reachable node, to show the full answer cost.
const FULL: TraversalLimits = TraversalLimits {
    max_depth: 64,
    max_nodes: 1_000_000,
};

fn main() -> ExitCode {
    let scale = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "medium".to_owned());
    let shape = match scale.as_str() {
        "small" => Shape::SMALL,
        "medium" => Shape::MEDIUM,
        "large" => Shape::LARGE,
        other => {
            eprintln!("unknown scale {other:?}: use small, medium or large");
            return ExitCode::FAILURE;
        }
    };
    environment(&scale, shape, SEED);
    match run(shape) {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            eprintln!("check failed: {failure}");
            ExitCode::FAILURE
        }
    }
}

fn run(shape: Shape) -> Result<(), String> {
    let facts = workload::all(shape, 1, SEED);
    let ids: Vec<ChangeId> = facts
        .iter()
        .filter_map(|fact| match fact {
            Fact::Change(change) => Some(change.id().clone()),
            _ => None,
        })
        .collect();
    let step = (ids.len() / SAMPLES).max(1);
    let sample: Vec<ChangeId> = ids.iter().step_by(step).cloned().collect();
    let graph = Graph::rebuild(facts.clone());
    let mut shuffled_graph = Graph::new();
    for fact in shuffled(facts, SEED) {
        shuffled_graph.apply(&fact);
    }
    report("nodes", graph.node_count());
    report("edges", graph.edge_count());
    report("samples", sample.len());
    let target = Target {
        repository: REPO.into(),
        revision: revision(1),
    };

    for (name, limits) in [("wide", WIDE), ("full", FULL)] {
        let (answers, took) = timed(|| impacts(&graph, &target, &sample, limits));
        let answers = answers?;
        check(
            answers == impacts(&shuffled_graph, &target, &sample, limits)?,
            "impact differs on a shuffled build",
        )?;
        if limits == FULL {
            check(
                answers.iter().all(|a| reaches_every_component(a, shape)),
                "full impact missed a component",
            )?;
        }
        let reached: usize = answers.iter().map(|a| a.interfaces.len()).sum();
        let cut = answers.iter().filter(|a| a.truncated).count();
        report(
            &format!("impact_{name}_mean_interfaces"),
            reached / answers.len().max(1),
        );
        report(&format!("impact_{name}_truncated"), cut);
        report_per(&format!("impact_{name}_per_query"), took, sample.len());

        let (answers, took) = timed(|| relatednesses(&graph, &target, &sample, limits));
        let answers = answers?;
        check(
            answers == relatednesses(&shuffled_graph, &target, &sample, limits)?,
            "related differs on a shuffled build",
        )?;
        let found: usize = answers.iter().map(|a| a.related.len()).sum();
        let cut = answers.iter().filter(|a| a.truncated).count();
        report(
            &format!("related_{name}_mean_changes"),
            found / answers.len().max(1),
        );
        report(&format!("related_{name}_truncated"), cut);
        report_per(&format!("related_{name}_per_query"), took, sample.len());
    }
    report("peak_rss_kib", proc_status_kib("VmHWM:"));
    Ok(())
}

fn reaches_every_component(answer: &Impact, shape: Shape) -> bool {
    let reached: Vec<&NodeId> = answer.interfaces.iter().map(|f| &f.node).collect();
    (0..shape.components).all(|i| reached.contains(&&component(i)))
}

fn impacts(
    graph: &Graph,
    target: &Target,
    ids: &[ChangeId],
    limits: TraversalLimits,
) -> Result<Vec<Impact>, String> {
    ids.iter()
        .map(|id| impact(graph, target, id, limits).map_err(|e| e.to_string()))
        .collect()
}

fn relatednesses(
    graph: &Graph,
    target: &Target,
    ids: &[ChangeId],
    limits: TraversalLimits,
) -> Result<Vec<Relatedness>, String> {
    ids.iter()
        .map(|id| related(graph, target, id, limits).map_err(|e| e.to_string()))
        .collect()
}
