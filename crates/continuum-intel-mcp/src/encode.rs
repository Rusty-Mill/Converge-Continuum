//! JSON shape of answers. Identities use their canonical text forms; every
//! explanation step carries its evidence inline.

use crate::args::{ToolKind, encode_cursor};
use continuum_closure::{Availability, Deferred, Incompatibility};
use continuum_graph::{Basis, Edge, NodeId};
use continuum_impact::{Finding, Freshness, Relation, Step, Unknown};
use continuum_intel::{Answer, Evidence, IntelError, Intelligence, Item, Scope};
use continuum_kernel::{DependencyKind, GitPath};
use rusty_mcp_server::json::Value;

/// One page as `structuredContent`.
pub fn answer(
    intel: &Intelligence<'_>,
    scope: &Scope,
    tool: ToolKind,
    answer: &Answer,
) -> Result<Value, IntelError> {
    let mut items = Value::array();
    for item in &answer.items {
        items.push(self::item(intel, scope, item)?);
    }
    let mut unknowns = Value::array();
    for u in &answer.unknowns {
        unknowns.push(unknown(u));
    }
    let next = match &answer.next {
        Some(cursor) => Value::from(encode_cursor(tool, cursor)),
        None => Value::Null,
    };
    let mut out = Value::object();
    out.insert("snapshot", answer.snapshot.0)
        .insert("closure", answer.closure.to_string())
        .insert("revision", answer.revision.to_string())
        .insert("total", answer.total as u64)
        .insert("partial", answer.partial)
        .insert("withheld", answer.withheld)
        .insert("next", next)
        .insert("items", items)
        .insert("unknowns", unknowns);
    Ok(out)
}

fn item(intel: &Intelligence<'_>, scope: &Scope, item: &Item) -> Result<Value, IntelError> {
    let mut out = Value::object();
    match item {
        Item::Interface(f) => finding(intel, scope, &mut out, "interface", f)?,
        Item::Dependent(f) => finding(intel, scope, &mut out, "dependent", f)?,
        Item::Related(r) => {
            let mut reasons = Value::array();
            for reason in &r.reasons {
                let mut one = Value::object();
                one.insert("relation", relation(reason.relation))
                    .insert("via", steps(intel, scope, &reason.via)?);
                reasons.push(one);
            }
            out.insert("kind", "related")
                .insert("change", r.change.to_string())
                .insert("reasons", reasons);
        }
        Item::Upstream(change) => {
            out.insert("kind", "upstream")
                .insert("change", change.to_string());
        }
        Item::Deferred(d) => deferred(&mut out, d),
        Item::Step(step) => {
            let mut after = Value::array();
            for (change, kind) in &step.after {
                let mut one = Value::object();
                one.insert("change", change.to_string())
                    .insert("dependency", dependency(*kind));
                after.push(one);
            }
            out.insert("kind", "step")
                .insert("change", step.change.to_string())
                .insert("after", after);
        }
        Item::Overlap(o) => {
            let paths: Vec<Value> = o.paths.iter().map(|p| Value::from(path(p))).collect();
            out.insert("kind", "overlap")
                .insert("first", o.first.to_string())
                .insert("second", o.second.to_string())
                .insert("paths", paths);
        }
        Item::Evidence(e) => {
            out = evidence(e);
            out.insert("kind", "evidence");
        }
    }
    Ok(out)
}

fn finding(
    intel: &Intelligence<'_>,
    scope: &Scope,
    out: &mut Value,
    kind: &str,
    f: &Finding,
) -> Result<(), IntelError> {
    out.insert("kind", kind)
        .insert("node", f.node.to_string())
        .insert("path", steps(intel, scope, &f.path)?);
    Ok(())
}

fn steps(intel: &Intelligence<'_>, scope: &Scope, path: &[Step]) -> Result<Value, IntelError> {
    let mut out = Value::array();
    for step in path {
        let support = intel.evidence(scope, &step.edge)?;
        let mut evidence = Value::array();
        for e in &support.evidence {
            evidence.push(self::evidence(e));
        }
        let mut one = Value::object();
        one.insert("edge", edge(&step.edge))
            .insert("basis", basis(step.basis))
            .insert("freshness", freshness(&step.freshness))
            .insert("evidence", evidence)
            .insert("evidence_truncated", support.truncated);
        out.push(one);
    }
    Ok(out)
}

fn edge(edge: &Edge) -> Value {
    let mut out = Value::object();
    out.insert("from", edge.from().to_string())
        .insert("kind", edge.kind().to_string())
        .insert("to", edge.to().to_string());
    out
}

fn evidence(e: &Evidence) -> Value {
    let at = match &e.at {
        Some(node) => Value::from(node.to_string()),
        None => Value::Null,
    };
    let mut out = Value::object();
    out.insert("fact", e.fact.to_string())
        .insert("basis", basis(e.basis))
        .insert("at", at);
    out
}

fn deferred(out: &mut Value, d: &Deferred) {
    out.insert("kind", "deferred")
        .insert("change", d.change.to_string())
        .insert("optional", d.optional.to_string())
        .insert("availability", availability(d.availability));
}

fn unknown(u: &Unknown) -> Value {
    let (kind, subject) = match u {
        Unknown::NotInGraph(c) => ("not_in_graph", Some(NodeId::Change(c.clone()))),
        Unknown::Unowned(n) => ("unowned", Some(n.clone())),
        Unknown::Uncovered(n) => ("uncovered", Some(n.clone())),
        Unknown::Unmaterialized(n) => ("unmaterialized", Some(n.clone())),
        Unknown::InteractionUnassessed => ("interaction_unassessed", None),
    };
    let mut out = Value::object();
    out.insert("kind", kind);
    if let Some(node) = subject {
        out.insert("node", node.to_string());
    }
    out
}

fn basis(basis: Basis) -> &'static str {
    match basis {
        Basis::Declared => "declared",
        Basis::Observed => "observed",
        Basis::Inferred => "inferred",
    }
}

fn freshness(freshness: &Freshness) -> Value {
    match freshness {
        Freshness::Declared => Value::from("declared"),
        Freshness::Current => Value::from("current"),
        Freshness::Stale(at) => {
            let mut out = Value::object();
            out.insert("stale", at.to_string());
            out
        }
    }
}

fn relation(relation: Relation) -> &'static str {
    match relation {
        Relation::SharedPath => "shared_path",
        Relation::SharedComponent => "shared_component",
        Relation::Ancestry => "ancestry",
        Relation::Dependency => "dependency",
        Relation::Supersession => "supersession",
    }
}

fn dependency(kind: DependencyKind) -> &'static str {
    match kind {
        DependencyKind::Required => "required",
        DependencyKind::Optional => "optional",
    }
}

fn availability(availability: Availability) -> &'static str {
    match availability {
        Availability::Available => "available",
        Availability::Absent => "absent",
        Availability::Incompatible(Incompatibility::Repository) => "incompatible_repository",
        Availability::Incompatible(Incompatibility::ObjectFormat) => "incompatible_object_format",
        Availability::Corrupt => "corrupt",
    }
}

/// Git paths are bytes; non-ASCII and control bytes are escaped.
fn path(path: &GitPath) -> String {
    path.as_bytes().escape_ascii().to_string()
}
