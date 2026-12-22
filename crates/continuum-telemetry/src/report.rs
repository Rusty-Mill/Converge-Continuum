//! Plain-text reports, observation lines and cross-source correlation. Pure.

use serde_json::{Value as Json, json};
use std::fmt::Write as _;

use crate::findings::{self, Finding, Stats, duration, stats};
use crate::model::{
    ANALYZER, Basis, Coverage, Metric, Observation, Role, SCHEMA, Snapshot, Source, Subject, Unit,
    Value,
};

const FOOTER: &str = "Advisory only: findings cite observations and change no policy. A \
hypothesis needs a controlled\nexperiment before it informs a decision. Compare \
snapshots only under equivalent policy and inputs.\n";

/// The snapshot's header, coverage, per-metric table and findings.
pub fn render(s: &Snapshot) -> String {
    let mut out = String::new();
    header(&mut out, s);
    table(&mut out, s);
    let found = findings::findings(s);
    out.push_str("\nfindings:\n");
    if found.is_empty() {
        out.push_str("  none\n");
    }
    for f in &found {
        finding(&mut out, f);
    }
    out.push('\n');
    out.push_str(FOOTER);
    out
}

fn header(out: &mut String, s: &Snapshot) {
    let _ = writeln!(out, "{SCHEMA} by {ANALYZER} {}", s.analyzer_version);
    match &s.basis {
        Basis::Journal { seq, digest } => {
            let _ = writeln!(out, "basis journal seq {seq} digest {digest}");
        }
        Basis::History {
            dataset,
            manifest_sha256,
        } => {
            let _ = writeln!(
                out,
                "basis history {dataset} manifest sha256 {manifest_sha256}"
            );
        }
    }
    let _ = writeln!(out, "config sha256 {} {:?}", s.config.digest(), s.config);
    let _ = writeln!(
        out,
        "observations {} (dropped {}); rejected events {}",
        s.observations.len(),
        s.dropped,
        s.rejected.len()
    );
    out.push_str("coverage:\n");
    for (area, c) in &s.coverage {
        let line = match c {
            Coverage::Observed => "observed".to_owned(),
            Coverage::ReportedOnly(why) => format!("reported only: {why}"),
            Coverage::CountedOnly(why) => format!("counted only: {why}"),
            Coverage::NotRecorded(why) => format!("not recorded: {why}"),
        };
        let _ = writeln!(out, "  {area}: {line}");
    }
}

fn table(out: &mut String, s: &Snapshot) {
    let _ = writeln!(
        out,
        "\n{:<34} {:<12} {:<5} {:<4} {:<4} {:<22} {:<9} {:<9} {:<9} max",
        "metric", "role", "unit", "n", "n/a", "missing", "p50", "p90", "min"
    );
    for m in findings::metrics(s) {
        let st = stats(s, m);
        let unit = m.unit();
        let [p50, p90, min, max] = cells(unit, &st);
        let _ = writeln!(
            out,
            "{:<34} {:<12} {:<5} {:<4} {:<4} {:<22} {:<9} {:<9} {:<9} {}",
            m.name(),
            m.role().name(),
            unit_name(unit),
            st.n,
            st.not_applicable,
            counts(&st.missing),
            p50,
            p90,
            min,
            max,
        );
    }
}

fn finding(out: &mut String, f: &Finding) {
    let cited: Vec<String> = f.support.iter().map(|i| format!("#{i}")).collect();
    let more = f.support_total.saturating_sub(f.support.len());
    let _ = writeln!(out, "  [{}] {}: {}", f.kind.name(), f.rule, f.statement);
    let _ = write!(out, "    evidence {}", cited.join(" "));
    if more > 0 {
        let _ = write!(out, " (+{more} more)");
    }
    out.push('\n');
}

fn unit_name(u: Unit) -> &'static str {
    match u {
        Unit::Millis => "time",
        Unit::Count => "count",
        Unit::MicroUsd => "usd",
        Unit::Bytes => "bytes",
        Unit::Class => "class",
    }
}

fn counts(m: &std::collections::BTreeMap<&'static str, usize>) -> String {
    if m.is_empty() {
        return "0".into();
    }
    m.iter()
        .map(|(k, n)| format!("{k}={n}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// p50, p90, min and max; a class metric shows its class counts in place of p50.
fn cells(u: Unit, st: &Stats) -> [String; 4] {
    let show = |v: Option<i64>| match (u, v) {
        (_, None) | (Unit::Class, _) => "-".to_owned(),
        (Unit::Count | Unit::Bytes, Some(v)) => v.to_string(),
        (Unit::MicroUsd, Some(v)) => format!("{}.{:06}", v / 1_000_000, v % 1_000_000),
        (Unit::Millis, Some(v)) => duration(v),
    };
    let first = match u {
        Unit::Class => counts(&st.classes),
        _ => show(st.p50),
    };
    [first, show(st.p90), show(st.min), show(st.max)]
}

/// One JSON line per observation, in snapshot order, with its index.
pub fn observations_jsonl(s: &Snapshot) -> String {
    let mut out = String::new();
    for (i, o) in s.observations.iter().enumerate() {
        out.push_str(&observation_json(i, o).to_string());
        out.push('\n');
    }
    out
}

fn observation_json(i: usize, o: &Observation) -> Json {
    let value = match o.value {
        Value::Measured(v) => json!({"measured": v}),
        Value::Reported(v) => json!({"reported": v}),
        Value::Class(c) => json!({"class": c}),
        Value::NotApplicable => json!("not_applicable"),
        Value::Missing(m) => json!({"missing": m.label()}),
    };
    let subject = match &o.subject {
        Subject::Job(id) => json!({"job": id.to_hex()}),
        Subject::Attempt {
            job,
            attempt,
            worker,
        } => {
            json!({"job": job.to_hex(), "attempt": attempt, "worker": worker.as_ref().map(|w| w.as_str())})
        }
        Subject::Stream(s) => json!({"stream": s}),
        Subject::Spend {
            change,
            purpose,
            model,
        } => json!({
            "change": change.to_string(),
            "purpose": purpose.map(|p| p.name()),
            "model": model.as_ref().map(|m| m.as_str()),
        }),
        Subject::Check { run, check } => json!({"validation": run, "check": check}),
        Subject::Pr(n) => json!({"pr": n}),
        Subject::Run(n) => json!({"run": n}),
        Subject::Landing(sha) => json!({"landing": sha}),
    };
    let source = match &o.source {
        Source::Journal { stream, events } => json!({
            "journal": stream,
            "events": events.iter().map(|e| json!({"seq": e.seq, "kind": e.kind, "schema": e.schema})).collect::<Vec<_>>(),
        }),
        Source::History { file, record } => json!({"file": file, "record": record}),
        Source::Mainline { landings, runs } => {
            json!({"landings.jsonl": landings, "main_runs.jsonl": runs})
        }
    };
    json!({
        "i": i,
        "metric": o.metric.name(),
        "subject": subject,
        "value": value,
        "revision": o.revision,
        "source": source,
        "clock": o.clock.map(|c| c.name()),
    })
}

/// One row comparing a role's timed metrics across two snapshots.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Correlation {
    pub role: Role,
    pub left: Vec<(Metric, Option<i64>)>,
    pub right: Vec<(Metric, Option<i64>)>,
}

/// Wait, work and integration p50s side by side, for roles both snapshots time.
pub fn correlate(left: &Snapshot, right: &Snapshot) -> Vec<Correlation> {
    let timed = |s: &Snapshot, role: Role| -> Vec<(Metric, Option<i64>)> {
        findings::metrics(s)
            .into_iter()
            .filter(|m| m.role() == role && m.unit() == Unit::Millis)
            .map(|m| (m, stats(s, m).p50))
            .collect()
    };
    [Role::Wait, Role::Work, Role::Integration]
        .into_iter()
        .map(|role| Correlation {
            role,
            left: timed(left, role),
            right: timed(right, role),
        })
        .filter(|c| !c.left.is_empty() && !c.right.is_empty())
        .collect()
}

/// The correlation table, labelled as descriptive.
pub fn render_correlation(left: &Snapshot, right: &Snapshot) -> String {
    let mut out = String::from("role         metric                             p50\n");
    for c in correlate(left, right) {
        for (side, rows) in [("left", &c.left), ("right", &c.right)] {
            for (m, p50) in rows {
                let _ = writeln!(
                    out,
                    "{:<12} {:<34} {} ({side})",
                    c.role.name(),
                    m.name(),
                    p50.map_or("-".into(), duration)
                );
            }
        }
    }
    out.push_str(
        "\nDifferent sources, clocks and policies: descriptive only, no causal or speedup claim.\n",
    );
    out
}
