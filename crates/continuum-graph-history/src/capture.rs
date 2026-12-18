//! Capture a fixture from a local clone. The only module with I/O beyond files.
//!
//! Walks the first-parent mainline from the parent of the cohort's first merge
//! through its last, imports every commit's first-parent change with
//! `continuum_git`, checks the commit out in a scratch work tree and observes
//! it with `continuum_deps::CargoMetadata`. Cargo also runs once more per
//! revision for the raw output the fixture stores in compact form; the
//! compacted form must parse to exactly the observed workspace. Git is only
//! read, apart from moving the scratch work tree's detached `HEAD`.
use crate::compact::compact;
use crate::fixture::{Fixture, Manifest, Revision, Stored, delta, to_hex};
use crate::{Error, report, run, sha256};
use continuum_deps::{Analyzer, CargoMetadata, Metadata};
use continuum_git::{GitCli, clear_ambient_env, hex, import_commit};
use continuum_history::dataset::Dataset;
use continuum_kernel::Provenance;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

/// Rebuild-equivalence checkpoint interval used for pinned outputs.
pub const CHECKPOINT: usize = 25;

/// What a capture needs.
pub struct Options<'a> {
    pub history: &'a Path,
    /// A local clone holding the mainline (bare is fine).
    pub clone: &'a Path,
    /// A scratch path for the work tree; created when missing.
    pub checkout: &'a Path,
    pub out: &'a Path,
    /// The Cargo executable, as `CargoMetadata` takes it.
    pub cargo: &'a Path,
}

/// Capture, run and write the fixture. Nothing is written unless every
/// revision was observed and every check passed.
pub fn capture(options: &Options<'_>) -> Result<Fixture, Error> {
    let history = Dataset::load(options.history).map_err(|e| fail(&e.to_string()))?;
    let history_sha256 = sha256(&std::fs::read(options.history.join("manifest.json"))?);
    let mut merges: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    for pr in &history.prs {
        if let Some(merge) = &pr.merge_commit_sha {
            merges.entry(merge.clone()).or_default().push(pr.number);
        }
    }
    let chain = mainline(options.clone, &history.manifest.base)?;
    let positions: Vec<usize> = chain
        .iter()
        .enumerate()
        .filter(|(_, commit)| merges.contains_key(*commit))
        .map(|(index, _)| index)
        .collect();
    if positions.len() != merges.len() {
        return Err(fail(
            "some cohort merge commits are not on the first-parent mainline",
        ));
    }
    let (Some(first), Some(last)) = (positions.first(), positions.last()) else {
        return Err(fail("empty cohort"));
    };
    let start = first
        .checked_sub(1)
        .ok_or_else(|| fail("first merge has no parent"))?;
    let repository = format!("github:{}", history.manifest.repo);
    ensure_checkout(options.clone, options.checkout, &chain[start])?;
    let mut reader = GitCli::open(options.clone).map_err(|e| fail(&e.to_string()))?;
    let observer = CargoMetadata::new(options.cargo);
    let mut packages = BTreeMap::new();
    let mut revisions = Vec::new();
    let mut analyzer: Option<Analyzer> = None;
    let mut members: BTreeSet<String> = BTreeSet::new();
    for (index, commit) in chain[start..=*last].iter().enumerate() {
        git(
            options.checkout,
            &["checkout", "--quiet", "--detach", commit],
        )?;
        let id = reader
            .resolve_commit(commit)
            .map_err(|e| fail(&e.to_string()))?;
        let snapshot = observer
            .observe(options.checkout, &id)
            .map_err(|e| fail(&format!("{commit}: {e}")))?;
        let metadata = match &snapshot.metadata {
            Metadata::Absent { reason, analyzer } => Stored::Absent {
                reason: reason.clone(),
                analyzer: analyzer.is_some(),
            },
            Metadata::Observed {
                analyzer: seen,
                workspace,
            } => {
                same_analyzer(&mut analyzer, seen, commit)?;
                let compacted = compact(&raw_metadata(options.cargo, options.checkout)?)?;
                let refs: Vec<&Value> = compacted.iter().collect();
                let again = continuum_deps::parse_metadata(&crate::compact::reassemble(&refs))
                    .map_err(|e| fail(&e.to_string()))?;
                if &again != workspace {
                    return Err(fail(&format!(
                        "{commit}: compacted metadata parses differently"
                    )));
                }
                let mut current = BTreeSet::new();
                for package in compacted {
                    let digest = sha256(package.to_string().as_bytes());
                    packages.insert(digest.clone(), package);
                    current.insert(digest);
                }
                let stored = delta(&members, &current);
                members = current;
                stored
            }
        };
        let prs = merges.get(commit).cloned().unwrap_or_default();
        let change = match index {
            0 => None,
            _ => {
                let mut imported = import_commit(&mut reader, &repository, &id, &[])
                    .map_err(|e| fail(&format!("{commit}: {e}")))?;
                // The author identity stays in Git; the fixture names the PR only.
                imported.change.provenance = Provenance {
                    actor: "graph-history".to_owned(),
                    work_items: prs.iter().map(|pr| format!("pr:{pr}")).collect(),
                };
                let published = imported
                    .change
                    .publish()
                    .map_err(|e| fail(&format!("{commit}: {e}")))?;
                Some(to_hex(published.canonical_bytes()))
            }
        };
        revisions.push(Revision {
            revision: hex(&id),
            prs,
            metadata,
            change,
        });
    }
    let analyzer = analyzer.ok_or_else(|| fail("no revision had metadata"))?;
    let mut fixture = Fixture {
        manifest: Manifest {
            dataset: history.manifest.dataset.clone(),
            repository,
            history_sha256,
            analyzer,
            files: BTreeMap::new(),
        },
        packages,
        revisions,
        outputs: BTreeMap::new(),
    };
    fixture.outputs = outputs(&fixture)?.0;
    fixture.write(options.out)?;
    Ok(fixture)
}

/// Run the fixture's inputs and render its outputs, with the outcome.
pub fn outputs(fixture: &Fixture) -> Result<(BTreeMap<String, String>, run::Outcome), Error> {
    let outcome = run::run(&fixture.sample()?, CHECKPOINT)?;
    let text = report::render(
        &fixture.manifest.dataset,
        &fixture.manifest.repository,
        &outcome,
    );
    let files = BTreeMap::from([
        ("answers.jsonl".to_owned(), report::answers(&outcome)),
        ("report.txt".to_owned(), text),
    ]);
    Ok((files, outcome))
}

fn same_analyzer(kept: &mut Option<Analyzer>, seen: &Analyzer, commit: &str) -> Result<(), Error> {
    match kept {
        Some(kept) if kept != seen => Err(fail(&format!(
            "{commit}: analyzer changed from {:?} to {:?}",
            kept.version, seen.version
        ))),
        Some(_) => Ok(()),
        None => {
            *kept = Some(seen.clone());
            Ok(())
        }
    }
}

/// First-parent history of `reference`, oldest first.
fn mainline(clone: &Path, reference: &str) -> Result<Vec<String>, Error> {
    let out = git(
        clone,
        &["rev-list", "--first-parent", "--reverse", reference],
    )?;
    Ok(out.lines().map(str::to_owned).collect())
}

fn ensure_checkout(clone: &Path, checkout: &Path, start: &str) -> Result<(), Error> {
    if checkout.exists() {
        return Ok(());
    }
    let path = checkout
        .to_str()
        .ok_or_else(|| fail("non-UTF-8 checkout path"))?;
    git(
        clone,
        &["worktree", "add", "--quiet", "--detach", path, start],
    )
    .map(|_| ())
}

/// Cargo's raw output, run as `CargoMetadata` runs it.
fn raw_metadata(cargo: &Path, checkout: &Path) -> Result<String, Error> {
    let mut command = Command::new(cargo);
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy();
        if name.starts_with("CARGO_") && name != "CARGO_HOME" {
            command.env_remove(&key);
        }
    }
    for key in [
        "RUSTUP_TOOLCHAIN",
        "RUSTC",
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "RUSTFLAGS",
    ] {
        command.env_remove(key);
    }
    let output = command
        .current_dir(checkout)
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--offline",
            "--manifest-path",
        ])
        .arg(checkout.join("Cargo.toml"))
        .output()?;
    if !output.status.success() {
        return Err(fail(&String::from_utf8_lossy(&output.stderr)));
    }
    String::from_utf8(output.stdout).map_err(|_| fail("cargo metadata is not UTF-8"))
}

fn git(dir: &Path, args: &[&str]) -> Result<String, Error> {
    let mut command = Command::new("git");
    clear_ambient_env(&mut command);
    let output = command.arg("-C").arg(dir).args(args).output()?;
    if !output.status.success() {
        return Err(fail(&format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    String::from_utf8(output.stdout)
        .map(|text| text.trim().to_owned())
        .map_err(|_| fail("git output is not UTF-8"))
}

fn fail(message: &str) -> Error {
    Error::Capture(message.to_owned())
}
