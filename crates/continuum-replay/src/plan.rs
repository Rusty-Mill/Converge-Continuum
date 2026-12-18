//! Pure replay planning: which mainline revisions to try, and how a pair of
//! changes relates. No I/O.

use std::collections::BTreeSet;

/// How the members of one replay subject relate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Case {
    /// One PR's change against successive mainline revisions.
    Single,
    /// Two in-flight changes with disjoint paths and no dependency link.
    Independent,
    /// Two in-flight changes that touch at least one common path.
    Overlapping,
    /// Disjoint paths, but one touches a crate the other's crate depends on.
    Interface,
    /// A stacked change whose required dependency is not available.
    MissingDependency,
    /// A stacked change resolved with its required dependency.
    Stacked,
}

impl Case {
    pub const ALL: [Case; 6] = [
        Case::Single,
        Case::Independent,
        Case::Overlapping,
        Case::Interface,
        Case::MissingDependency,
        Case::Stacked,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Case::Single => "single",
            Case::Independent => "independent",
            Case::Overlapping => "overlapping",
            Case::Interface => "interface",
            Case::MissingDependency => "missing_dependency",
            Case::Stacked => "stacked",
        }
    }

    pub fn from_name(name: &str) -> Option<Case> {
        Case::ALL.into_iter().find(|c| c.name() == name)
    }
}

/// Up to `max` indices from `first..=last`, evenly spaced, always both ends.
pub fn sample(first: usize, last: usize, max: usize) -> Vec<usize> {
    if last < first || max == 0 {
        return Vec::new();
    }
    let span = last - first;
    if span < max || max == 1 {
        let n = if max == 1 { 0 } else { span };
        return (first..=first + n).collect();
    }
    let steps = max - 1;
    let mut out: Vec<usize> = (0..=steps)
        .map(|i| first + (i * span).div_euclid(steps))
        .collect();
    out.dedup();
    out
}

/// The crate directory a path belongs to: its components before the first
/// `src`, `tests`, `benches`, `examples`, `Cargo.toml` or `build.rs`. Paths with
/// none of these (workspace files, docs) belong to no crate.
pub fn crate_of(path: &str) -> Option<&str> {
    const MARKERS: [&str; 6] = [
        "src",
        "tests",
        "benches",
        "examples",
        "Cargo.toml",
        "build.rs",
    ];
    let mut end = 0;
    for part in path.split('/') {
        if MARKERS.contains(&part) {
            return (end > 0).then(|| &path[..end - 1]);
        }
        end += part.len() + 1;
    }
    None
}

/// Crate directories touched by `paths`.
pub fn crates<'a>(paths: impl IntoIterator<Item = &'a str>) -> BTreeSet<&'a str> {
    paths.into_iter().filter_map(crate_of).collect()
}

/// `[package] name` from a Cargo manifest's text.
pub fn package_name(manifest: &str) -> Option<String> {
    let mut in_package = false;
    for line in manifest.lines().map(str::trim) {
        if line.starts_with('[') {
            in_package = line == "[package]";
            continue;
        }
        let Some(rest) = line.strip_prefix("name").map(str::trim_start) else {
            continue;
        };
        if in_package && let Some(value) = rest.strip_prefix('=') {
            return Some(value.trim().trim_matches('"').to_owned());
        }
    }
    None
}

/// Whether a Cargo manifest names `package` as a key in any dependency table.
pub fn depends_on(manifest: &str, package: &str) -> bool {
    let mut in_deps = false;
    for line in manifest.lines().map(str::trim) {
        if line.starts_with('[') {
            let table = line.trim_matches(|c| c == '[' || c == ']');
            in_deps = table.ends_with("dependencies");
            if table.ends_with(&format!("dependencies.{package}")) {
                return true;
            }
            continue;
        }
        let Some(rest) = line.strip_prefix(package) else {
            continue;
        };
        let rest = rest.trim_start();
        if in_deps && (rest.starts_with('=') || rest.starts_with('.')) {
            return true;
        }
    }
    false
}

/// The case of two in-flight changes. `interface` says whether either touches
/// a crate the other's crates depend on; it is only consulted for disjoint paths.
pub fn classify(a: &BTreeSet<String>, b: &BTreeSet<String>, interface: bool) -> Case {
    if a.intersection(b).next().is_some() {
        Case::Overlapping
    } else if interface {
        Case::Interface
    } else {
        Case::Independent
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_evenly_with_both_ends() {
        assert_eq!(sample(3, 3, 6), [3]);
        assert_eq!(sample(0, 4, 6), [0, 1, 2, 3, 4]);
        assert_eq!(sample(0, 10, 3), [0, 5, 10]);
        assert_eq!(sample(2, 9, 4), [2, 4, 6, 9]);
        assert_eq!(sample(0, 10, 1), [0]);
        assert!(sample(5, 4, 6).is_empty());
    }

    #[test]
    fn crate_directories() {
        assert_eq!(
            crate_of("crates/libs/rusty_json/src/lib.rs"),
            Some("crates/libs/rusty_json")
        );
        assert_eq!(crate_of("crates/a/Cargo.toml"), Some("crates/a"));
        assert_eq!(crate_of("src/main.rs"), None);
        assert_eq!(crate_of("docs/x.md"), None);
    }

    #[test]
    fn manifests() {
        let m = "[package]\nname = \"rusty_app\"\n\n[dependencies]\nrusty_json = { workspace = true }\nserde.workspace = true\n\n[dev-dependencies.rusty_test]\npath = \"../t\"\n";
        assert_eq!(package_name(m).as_deref(), Some("rusty_app"));
        assert!(depends_on(m, "rusty_json"));
        assert!(depends_on(m, "serde"));
        assert!(depends_on(m, "rusty_test"));
        assert!(!depends_on(m, "rusty_app"));
        assert!(!depends_on(m, "rusty"));
    }

    #[test]
    fn classifies_pairs() {
        let set = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>();
        assert_eq!(
            classify(&set(&["a", "b"]), &set(&["b"]), true),
            Case::Overlapping
        );
        assert_eq!(classify(&set(&["a"]), &set(&["b"]), true), Case::Interface);
        assert_eq!(
            classify(&set(&["a"]), &set(&["b"]), false),
            Case::Independent
        );
    }
}
