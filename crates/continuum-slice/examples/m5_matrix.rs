//! M5 scale, failure and recovery matrix (Mill Board #923): runs every fault
//! on both shapes of a frozen matched workload and prints the report, the
//! trial series and their comparisons with the frozen baseline (#919).
//!
//! ```sh
//! cargo run --locked --release -p continuum-slice --example m5_matrix -- [seed changes shared us_per_s]
//! ```
//!
//! Defaults: `923 12 2 500` (12 changes, 2 hot paths, 0.5 ms per workload
//! second). Trials run one after another. See `docs/scale-matrix-v1.md`.

#[path = "../tests/matrix/mod.rs"]
mod matrix;
#[path = "../tests/slice/mod.rs"]
mod slice;

use continuum_bench::compare;
use continuum_bench::workload::Shape;
use matrix::*;
use std::fmt::Write as _;

fn arg(args: &[String], i: usize, default: u64) -> u64 {
    args.get(i)
        .map_or(default, |a| a.parse().expect("a number"))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (seed, changes, shared, us) = (
        arg(&args, 0, 923),
        arg(&args, 1, 12),
        arg(&args, 2, 2),
        arg(&args, 3, 500),
    );
    let bench = Bench::load(
        seed,
        u32::try_from(changes).expect("changes"),
        u32::try_from(shared).expect("shared"),
    );
    let env = environment();
    let mut out = String::new();
    let _ = writeln!(out, "# M5 matrix\n\n- command: `{}`", command(&bench, us));
    let _ = writeln!(out, "- source: {}", source_commit());
    for (k, v) in &env {
        let _ = writeln!(out, "- {k}: {v}");
    }
    for shape in [Shape::Disjoint, Shape::Overlapping] {
        let _ = writeln!(out, "- workload {}", pin_text(&bench.matched.pin(shape)));
    }
    let mut runs = Vec::new();
    for shape in [Shape::Disjoint, Shape::Overlapping] {
        for fault in Fault::ALL {
            eprintln!("running {} {}", shape.name(), fault.name());
            runs.push(run(
                &bench,
                Trial {
                    shape,
                    fault,
                    us_per_s: us,
                },
            ));
        }
    }
    out.push_str(&table(&runs));
    for r in &runs {
        for n in &r.notes {
            let _ = writeln!(
                out,
                "- {} {}: {n}",
                r.trial.shape.name(),
                r.trial.fault.name()
            );
        }
    }
    out.push_str("\n## Correctness checks\n");
    for r in &runs {
        let _ = writeln!(
            out,
            "\n### {} {}\n",
            r.trial.shape.name(),
            r.trial.fault.name()
        );
        for (what, ok) in &r.correctness {
            let _ = writeln!(out, "- {}: {what}", if *ok { "pass" } else { "FAILED" });
        }
    }
    for shape in [Shape::Disjoint, Shape::Overlapping] {
        let mine: Vec<_> = runs.iter().filter(|r| r.trial.shape == shape).collect();
        let reference = series(&bench, mine[0], &env);
        let frozen = bench
            .frozen
            .series_for(&bench.matched, shape)
            .expect("frozen source");
        let _ = writeln!(out, "\n## {} vs frozen baseline\n\n```text", shape.name());
        out.push_str(&compare::render_series(&reference));
        out.push_str(&compare::render(
            &compare::compare(&frozen, &reference).expect("comparable"),
        ));
        let _ = writeln!(out, "```");
        for r in &mine[1..] {
            let c = compare::compare(&reference, &series(&bench, r, &env)).expect("comparable");
            let _ = writeln!(
                out,
                "\n### {} {} vs {} none\n\n```text",
                shape.name(),
                r.trial.fault.name(),
                shape.name()
            );
            out.push_str(
                compare::render(&c)
                    .split("declared confounders:")
                    .next()
                    .unwrap_or(""),
            );
            let _ = writeln!(out, "```");
        }
    }
    println!("{out}");
}

fn table(runs: &[TrialRun]) -> String {
    let mut out = String::from(
        "\n| shape | fault | integrated | latency p50/p95 obs | est | queue p50/p95 obs | est | exec p50/p95 obs | est | validations (redundant) | rebases | attempts | util % | max wait | correct | makespan | host ms per validation: prepare / per integration: promote |\n|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|\n",
    );
    for r in runs {
        let p = |v: &[i64]| format!("{}/{}", show(pct(v, 50)), show(pct(v, 95)));
        let validations: i64 = r.validations.iter().sum();
        let attempts: Vec<String> = r.endings.iter().map(|(k, v)| format!("{k} {v}")).collect();
        let ok = r.correctness.iter().all(|(_, ok)| *ok);
        let _ = writeln!(
            out,
            "| {} | {} | {}/{} | {} | {} | {} | {} | {} | {} | {} ({}) | {} | {} | {} | {} | {} | {:.1} s | {} / {} |",
            r.trial.shape.name(),
            r.trial.fault.name(),
            r.integrations,
            r.changes,
            p(&r.latency),
            p(&r.estimated_latency),
            p(&r.queue),
            p(&r.estimated_queue),
            p(&r.execution),
            p(&r.gate_costs),
            validations,
            validations - r.changes as i64,
            r.rebases.iter().sum::<i64>(),
            attempts.join(", "),
            r.utilization_pct,
            r.max_queue,
            if ok {
                format!("{}/{}", r.correctness.len(), r.correctness.len())
            } else {
                "NO".into()
            },
            r.makespan.as_secs_f64(),
            r.spent.prepare.as_millis() / validations.max(1) as u128,
            r.spent.promote.as_millis() / r.integrations.max(1) as u128,
        );
    }
    out
}

fn show(v: Option<i64>) -> String {
    v.map_or("-".into(), |v| v.to_string())
}
