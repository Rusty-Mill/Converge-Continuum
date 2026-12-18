//! Compact `cargo metadata --no-deps` output for a fixture, and reassemble it.
//!
//! Cargo's output for a large workspace is about a megabyte per revision and
//! mostly repeats itself between revisions. A fixture keeps, per member
//! package, only the fields [`continuum_deps::parse_metadata`] reads, with the
//! checkout's absolute root rewritten to [`ROOT`], and stores each distinct
//! package once. [`reassemble`] rebuilds a document that parses to the same
//! workspace; capture checks that it does for every revision.
use crate::Error;
use serde_json::{Map, Value, json};

/// The workspace root every fixture path is rewritten to.
pub const ROOT: &str = "/workspace";

const PACKAGE_FIELDS: [&str; 7] = [
    "id",
    "name",
    "version",
    "manifest_path",
    "features",
    "targets",
    "dependencies",
];
const TARGET_FIELDS: [&str; 3] = ["name", "kind", "src_path"];
const DEPENDENCY_FIELDS: [&str; 8] = [
    "name",
    "req",
    "kind",
    "optional",
    "target",
    "features",
    "uses_default_features",
    "path",
];

/// The workspace members of Cargo's `json`, in `workspace_members` order,
/// each reduced to the parsed fields with paths under [`ROOT`].
pub fn compact(json: &str) -> Result<Vec<Value>, Error> {
    let document: Value = serde_json::from_str(json).map_err(|e| malformed(&e.to_string()))?;
    let root = document
        .get("workspace_root")
        .and_then(Value::as_str)
        .ok_or_else(|| malformed("workspace_root"))?;
    let members = document
        .get("workspace_members")
        .and_then(Value::as_array)
        .ok_or_else(|| malformed("workspace_members"))?;
    let packages = document
        .get("packages")
        .and_then(Value::as_array)
        .ok_or_else(|| malformed("packages"))?;
    members
        .iter()
        .map(|id| {
            let package = packages
                .iter()
                .find(|package| package.get("id") == Some(id))
                .ok_or_else(|| malformed("member without a package"))?;
            let mut kept = keep(package, &PACKAGE_FIELDS)?;
            for (field, fields) in [
                ("targets", &TARGET_FIELDS[..]),
                ("dependencies", &DEPENDENCY_FIELDS[..]),
            ] {
                let items = kept
                    .get(field)
                    .and_then(Value::as_array)
                    .ok_or_else(|| malformed(field))?
                    .iter()
                    .map(|item| keep(item, fields).map(Value::Object))
                    .collect::<Result<Vec<_>, _>>()?;
                kept.insert(field.to_owned(), Value::Array(items));
            }
            Ok(rerooted(Value::Object(kept), root))
        })
        .collect()
}

/// A `cargo metadata` document holding exactly `packages` as the members.
pub fn reassemble(packages: &[&Value]) -> String {
    let members: Vec<&Value> = packages
        .iter()
        .filter_map(|package| package.get("id"))
        .collect();
    json!({
        "version": 1,
        "workspace_root": ROOT,
        "workspace_members": members,
        "packages": packages,
    })
    .to_string()
}

/// Only `fields` of `value`, which must be an object. Absent fields stay absent.
fn keep(value: &Value, fields: &[&str]) -> Result<Map<String, Value>, Error> {
    let object = value.as_object().ok_or_else(|| malformed("object"))?;
    Ok(fields
        .iter()
        .filter_map(|field| Some(((*field).to_owned(), object.get(*field)?.clone())))
        .collect())
}

/// `value` with every occurrence of the directory `root` replaced by [`ROOT`].
fn rerooted(value: Value, root: &str) -> Value {
    match value {
        Value::String(text) if text == root => Value::String(ROOT.to_owned()),
        Value::String(text) => {
            Value::String(text.replace(&format!("{root}/"), &format!("{ROOT}/")))
        }
        Value::Array(items) => Value::Array(items.into_iter().map(|v| rerooted(v, root)).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .into_iter()
                .map(|(key, v)| (key, rerooted(v, root)))
                .collect(),
        ),
        other => other,
    }
}

fn malformed(what: &str) -> Error {
    Error::Capture(format!("malformed cargo metadata: {what}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use continuum_deps::parse_metadata;

    const SAMPLE: &str = r#"{
      "version": 1,
      "workspace_root": "/tmp/co",
      "workspace_members": ["path+file:///tmp/co/crates/a#0.1.0"],
      "packages": [{
        "id": "path+file:///tmp/co/crates/a#0.1.0",
        "name": "a", "version": "0.1.0", "description": "dropped",
        "manifest_path": "/tmp/co/crates/a/Cargo.toml",
        "features": {"x": []},
        "targets": [{"name": "a", "kind": ["lib"], "src_path": "/tmp/co/crates/a/src/lib.rs", "edition": "2024"}],
        "dependencies": [{"name": "b", "req": "*", "kind": null, "optional": false, "target": null,
          "features": [], "uses_default_features": true, "path": "/tmp/co/crates/b", "rename": null}]
      }]
    }"#;

    #[test]
    fn compacted_parses_like_the_original() {
        let packages = compact(SAMPLE).expect("compact");
        let refs: Vec<&Value> = packages.iter().collect();
        let again = parse_metadata(&reassemble(&refs)).expect("parse compacted");
        assert_eq!(again, parse_metadata(SAMPLE).expect("parse original"));
        let text = packages[0].to_string();
        assert!(!text.contains("/tmp/co"), "{text}");
        assert!(
            !text.contains("dropped") && !text.contains("edition"),
            "{text}"
        );
    }

    #[test]
    fn a_member_without_a_package_is_refused() {
        let broken = SAMPLE.replace("\"packages\": [{", "\"packages\": [], \"x\": [{");
        assert!(compact(&broken).is_err());
    }
}
