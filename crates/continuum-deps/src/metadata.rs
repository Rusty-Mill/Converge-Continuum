//! Parse `cargo metadata --format-version 1 --no-deps` output. No I/O.
//!
//! Cargo reports absolute paths. They are made relative to the reported
//! `workspace_root`, which the adapter has checked is the repository root, so
//! every path compares byte for byte with Git tree paths.
use crate::Error;
use crate::model::{Declared, DepKind, Package, Source, Target, Workspace};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

type Object = Map<String, Value>;

/// Parse Cargo's JSON into a workspace whose paths are relative to its root.
pub fn parse_metadata(json: &str) -> Result<Workspace, Error> {
    parse_with_root(json).map(|(_, workspace)| workspace)
}

/// The reported `workspace_root` and the workspace relative to it.
pub(crate) fn parse_with_root(json: &str) -> Result<(PathBuf, Workspace), Error> {
    let root: Value = serde_json::from_str(json).map_err(|e| Error::Metadata(e.to_string()))?;
    let root = object(&root, "metadata")?;
    if root.get("version").and_then(Value::as_u64) != Some(1) {
        return Err(malformed("format version is not 1"));
    }
    let workspace_root = Path::new(string(root, "workspace_root")?);
    let member_ids: Vec<&str> = array(root, "workspace_members")?
        .iter()
        .map(|id| id.as_str().ok_or_else(|| malformed("member id")))
        .collect::<Result<_, _>>()?;
    let mut members = Vec::new();
    for value in array(root, "packages")? {
        let package = object(value, "package")?;
        if member_ids.contains(&string(package, "id")?) {
            members.push(parse_package(package, workspace_root)?);
        }
    }
    if members.len() != member_ids.len() {
        return Err(malformed("workspace member without a package entry"));
    }
    resolve_sources(&mut members);
    members.sort_by(|a, b| a.name.cmp(&b.name));
    if members.windows(2).any(|pair| pair[0].name == pair[1].name) {
        return Err(malformed("duplicate member name"));
    }
    Ok((workspace_root.to_path_buf(), Workspace { members }))
}

fn parse_package(package: &Object, root: &Path) -> Result<Package, Error> {
    let manifest = Path::new(string(package, "manifest_path")?);
    let dir = manifest
        .parent()
        .ok_or_else(|| malformed("manifest path has no directory"))?;
    let mut targets = array(package, "targets")?
        .iter()
        .map(|target| parse_target(object(target, "target")?, root))
        .collect::<Result<Vec<_>, _>>()?;
    targets.sort_by(|a, b| (&a.src, &a.name).cmp(&(&b.src, &b.name)));
    let dependencies = array(package, "dependencies")?
        .iter()
        .map(|dep| parse_declared(object(dep, "dependency")?, root))
        .collect::<Result<_, _>>()?;
    Ok(Package {
        name: string(package, "name")?.to_owned(),
        version: string(package, "version")?.to_owned(),
        dir: relative(dir, root)?.ok_or_else(|| malformed("member outside workspace root"))?,
        targets,
        features: parse_features(package)?,
        dependencies,
    })
}

fn parse_target(target: &Object, root: &Path) -> Result<Target, Error> {
    let kinds = strings(array(target, "kind")?)?;
    let src = Path::new(string(target, "src_path")?);
    Ok(Target {
        name: string(target, "name")?.to_owned(),
        kinds,
        // A target source outside the repository cannot match a changed path.
        src: relative(src, root)?.unwrap_or_default(),
    })
}

fn parse_features(package: &Object) -> Result<BTreeMap<String, Vec<String>>, Error> {
    object(field(package, "features")?, "features")?
        .iter()
        .map(|(name, enables)| Ok((name.clone(), strings(as_array(enables, "feature")?)?)))
        .collect()
}

fn parse_declared(dep: &Object, root: &Path) -> Result<Declared, Error> {
    let kind = match dep.get("kind").and_then(Value::as_str) {
        None => DepKind::Normal,
        Some("dev") => DepKind::Dev,
        Some("build") => DepKind::Build,
        Some(_) => return Err(malformed("dependency kind")),
    };
    let source = match dep.get("path").and_then(Value::as_str) {
        None => Source::External,
        Some(path) => match relative(Path::new(path), root)? {
            Some(path) => Source::Path(path),
            None => Source::OutsideRepository,
        },
    };
    Ok(Declared {
        name: string(dep, "name")?.to_owned(),
        req: string(dep, "req")?.to_owned(),
        kind,
        optional: boolean(dep, "optional")?,
        platform: dep.get("target").and_then(Value::as_str).map(str::to_owned),
        features: strings(array(dep, "features")?)?,
        default_features: boolean(dep, "uses_default_features")?,
        source,
    })
}

/// A path dependency whose directory is a member's directory is that member.
/// A non-path declaration named like a member may be redirected to it by
/// `[patch]` or `[replace]`, which `--no-deps` does not report.
fn resolve_sources(members: &mut [Package]) {
    let dirs: BTreeMap<String, String> = members
        .iter()
        .map(|p| (p.dir.clone(), p.name.clone()))
        .collect();
    let names: BTreeSet<String> = members.iter().map(|p| p.name.clone()).collect();
    for package in members.iter_mut() {
        for declared in package.dependencies.iter_mut() {
            let resolved = match &declared.source {
                Source::Path(path) => dirs.get(path).map(|name| Source::Member(name.clone())),
                Source::External
                    if declared.name != package.name && names.contains(&declared.name) =>
                {
                    Some(Source::NamedLikeMember(declared.name.clone()))
                }
                _ => None,
            };
            if let Some(source) = resolved {
                declared.source = source;
            }
        }
    }
}

/// `path` relative to `root` with `/` separators, or `None` when outside it.
fn relative(path: &Path, root: &Path) -> Result<Option<String>, Error> {
    let Ok(rest) = path.strip_prefix(root) else {
        return Ok(None);
    };
    // Cargo does not normalize target paths such as `b/../shared/x.rs`.
    let mut parts = Vec::new();
    for component in rest.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_str().ok_or(Error::NonUtf8Path)?),
            Component::CurDir => {}
            Component::ParentDir => {
                if parts.pop().is_none() {
                    return Ok(None);
                }
            }
            Component::RootDir | Component::Prefix(_) => return Ok(None),
        }
    }
    Ok(Some(parts.join("/")))
}

fn malformed(what: &str) -> Error {
    Error::Metadata(format!("malformed cargo metadata: {what}"))
}

fn field<'a>(object: &'a Object, key: &str) -> Result<&'a Value, Error> {
    object.get(key).ok_or_else(|| malformed(key))
}

fn object<'a>(value: &'a Value, what: &str) -> Result<&'a Object, Error> {
    value.as_object().ok_or_else(|| malformed(what))
}

fn as_array<'a>(value: &'a Value, what: &str) -> Result<&'a Vec<Value>, Error> {
    value.as_array().ok_or_else(|| malformed(what))
}

fn array<'a>(object: &'a Object, key: &str) -> Result<&'a Vec<Value>, Error> {
    as_array(field(object, key)?, key)
}

fn string<'a>(object: &'a Object, key: &str) -> Result<&'a str, Error> {
    field(object, key)?.as_str().ok_or_else(|| malformed(key))
}

fn boolean(object: &Object, key: &str) -> Result<bool, Error> {
    field(object, key)?.as_bool().ok_or_else(|| malformed(key))
}

fn strings(values: &[Value]) -> Result<Vec<String>, Error> {
    values
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .ok_or_else(|| malformed("string"))
        })
        .collect()
}
