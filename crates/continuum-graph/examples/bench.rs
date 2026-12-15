//! Graph update-cost benchmark (Mill Board #905).
//!
//! `cargo run --release --locked -p continuum-graph --example bench -- [small|medium|large]`
//!
//! Prints `key=value` lines: environment, workload size, wall time for each
//! operation, and peak resident memory where the platform reports it. Every
//! timed operation is checked against a cold rebuild, so a wrong result exits
//! non-zero instead of reporting a time.
#[path = "../tests/support/workload.rs"]
mod workload;

use continuum_graph::{Applied, Direction, EdgeKind, Fact, Graph, TraversalLimits};
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant};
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
    environment(&scale, shape);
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
    report("changes", changes.len());
    report("observations", observations.len());
    report_time("generate_changes", generate);

    let before = proc_status_kib("VmRSS:");
    let (cold, rebuild) = timed(|| Graph::rebuild(facts.clone()));
    report("rss_before_rebuild_kib", &before);
    report("rss_after_rebuild_kib", proc_status_kib("VmRSS:"));
    report("nodes", cold.node_count());
    report("edges", cold.edge_count());
    report_time("cold_rebuild", rebuild);
    report_per("cold_rebuild_per_fact", rebuild, facts.len());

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

fn environment(scale: &str, shape: Shape) {
    report("scale", scale);
    report("components", shape.components);
    report("files_per_component", shape.files_per_component);
    report("os", std::env::consts::OS);
    report("arch", std::env::consts::ARCH);
    let cpus = std::thread::available_parallelism().map_or(0, usize::from);
    report("cpus", cpus);
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    report("profile", profile);
    report("rustc", command("rustc", &["--version"]));
    report(
        "git_head",
        command("git", &["rev-parse", "--short", "HEAD"]),
    );
    report("seed", SEED);
}

/// First line of a command's output, or `unknown` when it cannot run.
fn command(program: &str, args: &[&str]) -> String {
    Command::new(program)
        .args(args)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .and_then(|text| text.lines().next().map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_owned())
}

/// A memory figure from `/proc/self/status` (Linux only): `VmRSS:` is the
/// current resident set, `VmHWM:` its peak.
fn proc_status_kib(field: &str) -> String {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return "unavailable".to_owned();
    };
    status
        .lines()
        .find_map(|line| line.strip_prefix(field))
        .and_then(|rest| rest.split_whitespace().next())
        .map_or_else(|| "unavailable".to_owned(), str::to_owned)
}

fn timed<T>(work: impl FnOnce() -> T) -> (T, Duration) {
    let start = Instant::now();
    let value = work();
    (value, start.elapsed())
}

fn check(ok: bool, what: &str) -> Result<(), String> {
    if ok {
        return Ok(());
    }
    Err(what.to_owned())
}

fn report(key: &str, value: impl std::fmt::Display) {
    println!("{key}={value}");
}

fn report_time(key: &str, duration: Duration) {
    println!("{key}_ms={:.3}", duration.as_secs_f64() * 1e3);
}

fn report_per(key: &str, duration: Duration, count: usize) {
    let micros = duration.as_secs_f64() * 1e6 / count.max(1) as f64;
    println!("{key}_us={micros:.3}");
}
