//! Graph update-cost benchmark (Mill Board #905).
//!
//! `cargo run --release --locked -p continuum-graph --example graph_bench -- [small|medium|large]`
//!
//! Prints `key=value` lines: environment, workload size, wall time for each
//! operation, and peak resident memory where the platform reports it. Every
//! mutation is checked against a cold rebuild of the facts it should leave, and
//! traversals against a shuffled build, so a wrong result exits non-zero
//! instead of reporting a time. `Graph::rebuild` is a sequential apply: cold
//! and incremental differ only in input order.
#[path = "../tests/support/report.rs"]
mod report;
#[path = "../tests/support/workload.rs"]
mod workload;

use continuum_graph::{Applied, Direction, EdgeKind, Fact, Graph, TraversalLimits};
use report::{check, environment, proc_status_kib, report, report_per, report_time, timed};
use std::process::ExitCode;
use workload::{Shape, component, component_observations, shuffled, test_observations};

const SEED: u64 = 905;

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
    let (changes, generate) = timed(|| workload::changes(shape, SEED));
    let observations: Vec<Fact> = component_observations(shape, 1, SEED)
        .into_iter()
        .chain(test_observations(shape, 1))
        .collect();
    let facts: Vec<Fact> = changes
        .iter()
        .cloned()
        .chain(observations.clone())
        .collect();
    report("facts", facts.len());
    report("observations", observations.len());
    report_time("generate_changes", generate);

    // `Graph::rebuild` is a sequential `apply`; applying by reference keeps the
    // input alive across both memory readings, so their difference is the
    // graph's growth (plus allocator slack), not input freed or reused.
    let before = proc_status_kib("VmRSS:");
    let (cold, rebuild) = timed(|| {
        let mut graph = Graph::new();
        for fact in &facts {
            graph.apply(fact);
        }
        graph
    });
    report("rss_before_rebuild_kib", &before);
    report("rss_after_rebuild_kib", proc_status_kib("VmRSS:"));
    report("nodes", cold.node_count());
    report("edges", cold.edge_count());
    report_time("cold_rebuild", rebuild);
    report_per("cold_rebuild_per_fact", rebuild, facts.len());
    check(
        cold == Graph::rebuild(facts.clone()),
        "applying in order != Graph::rebuild",
    )?;

    let order = shuffled(facts.clone(), SEED);
    let (incremental, apply) = timed(|| {
        let mut graph = Graph::new();
        for fact in &order {
            graph.apply(fact);
        }
        graph
    });
    check(
        incremental == cold,
        "shuffled incremental apply != cold rebuild",
    )?;
    report_time("incremental_apply", apply);
    report_per("incremental_apply_per_fact", apply, order.len());

    let renewed = component_observations(shape, 2, SEED + 1);
    let mut graph = cold.clone();
    let (replaced, churn) = timed(|| {
        renewed
            .iter()
            .filter(|fact| graph.apply(fact) == Applied::Replaced)
            .count()
    });
    check(replaced == renewed.len(), "re-observation did not replace")?;
    let expected: Vec<Fact> = changes
        .iter()
        .cloned()
        .chain(renewed.iter().cloned())
        .chain(test_observations(shape, 1))
        .collect();
    check(
        graph == Graph::rebuild(expected),
        "churned graph != rebuild",
    )?;
    report_time("reobserve_components", churn);
    report_per("reobserve_per_observation", churn, renewed.len());

    let mut graph = cold.clone();
    let (_, retract) = timed(|| {
        for fact in &observations {
            graph.retract(&fact.key());
        }
    });
    check(
        graph == Graph::rebuild(changes.clone()),
        "retraction != core rebuild",
    )?;
    report_time("retract_observations", retract);

    let unbounded = TraversalLimits {
        max_depth: usize::MAX,
        max_nodes: usize::MAX,
    };
    let (reverse, traverse) = timed(|| {
        cold.traverse(
            &component(0),
            Direction::Incoming,
            &[EdgeKind::UsesComponent],
            unbounded,
        )
    });
    check(
        reverse.reached.len() == shape.components,
        "reverse dependencies missed components",
    )?;
    report_time("traverse_reverse_dependencies", traverse);

    let bounded = TraversalLimits {
        max_depth: 4,
        max_nodes: 10_000,
    };
    let (both, neighborhood) =
        timed(|| cold.traverse(&component(0), Direction::Both, &[], bounded));
    check(
        both == incremental.traverse(&component(0), Direction::Both, &[], bounded),
        "neighborhood differs on a shuffled build",
    )?;
    check(
        both.reached.len() <= bounded.max_nodes,
        "neighborhood exceeds its node limit",
    )?;
    report("neighborhood_nodes", both.reached.len());
    report("neighborhood_truncated", both.truncated);
    report_time("traverse_neighborhood", neighborhood);

    let (dump, display) = timed(|| cold.to_string());
    check(dump == incremental.to_string(), "text dumps differ")?;
    report("dump_bytes", dump.len());
    report_time("text_dump", display);

    report("peak_rss_kib", proc_status_kib("VmHWM:"));
    Ok(())
}
