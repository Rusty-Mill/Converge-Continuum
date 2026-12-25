//! Shadow real pull requests, or report on what was recorded.

use continuum_history::gh::GhCli;
use continuum_shadow::Inert;
use continuum_shadow::engine::{Engine, Settings, rules, settled};
use continuum_shadow::mirror::Mirror;
use continuum_shadow::record::Record;
use continuum_shadow::sandbox::Isolation;
use continuum_shadow::{intake, record, report};
use std::error::Error;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const USAGE: &str = "usage:
  continuum-shadow open   <owner/repo> <branch> <work_dir> <toolchain_bin> <records.jsonl> [seed_target_dir]
  continuum-shadow merged <count> <owner/repo> <branch> <work_dir> <toolchain_bin> <records.jsonl> [seed_target_dir]
  continuum-shadow report <workspace_root> <records.jsonl>...
`open` shadows every open pull request on the branch as it is now; `merged` the
last <count> merged ones on the tip they were queued against. A pull request
already recorded at the same head is skipped, so a stopped run can be resumed.";

/// Validations at once. One, so each has the whole machine and its time is
/// not another's contention.
const SLOTS: u32 = 1;
/// Folders of notes that nothing in a repository builds or tests from, by
/// repository. Add one only after the search in `docs/shadow-v1.md`.
const NOTES: [(&str, &[&str]); 1] = [("Rusty-Mill/rusty_mill", &["changes"])];
const CHECK_TIMEOUT: Duration = Duration::from_secs(45 * 60);

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args[..] {
        ["open", ref rest @ ..] if (5..=6).contains(&rest.len()) => shadow(None, rest),
        ["merged", count, ref rest @ ..] if (5..=6).contains(&rest.len()) => count
            .parse()
            .map_err(Into::into)
            .and_then(|n| shadow(Some(n), rest)),
        ["report", root, ref files @ ..] if !files.is_empty() => summarize(root, files),
        _ => Err(USAGE.into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("continuum-shadow: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `merged`: how many merged pull requests to shadow; `None` for open ones.
fn shadow(merged: Option<usize>, args: &[&str]) -> Result<(), Box<dyn Error>> {
    let (repo, branch, work) = (args[0], args[1], std::path::absolute(args[2])?);
    let records = Path::new(args[4]);
    let inert = notes(repo)?;
    let done = record::load(records)?;
    comparable(&done, &rules(&inert))?;
    let mut subjects = match merged {
        Some(count) => intake::merged(&GhCli, repo, branch, count)?,
        None => intake::open(&GhCli, repo, branch)?,
    };
    subjects.retain(|s| {
        !done
            .iter()
            .any(|r| settled(r) && r.pr == s.pr && r.head == s.head && r.live == s.base.is_none())
    });
    eprintln!("{} pull requests to shadow", subjects.len());

    let remote = format!("https://github.com/{repo}");
    let mirror = Mirror::open(&work.join("mirror.git"), &remote, branch)?;
    mirror.tip()?;
    // Each run has its own journal: a killed run's leases would block this one.
    let started = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let settings = Settings {
        repository: repo.to_owned(),
        work: work.join(format!("run-{started}")),
        home: work.join("home"),
        toolchain: std::path::absolute(args[3])?,
        seed: args.get(5).map(std::path::absolute).transpose()?,
        isolation: Isolation::Sandbox,
        inert,
        slots: SLOTS,
        timeout: CHECK_TIMEOUT,
        branch: None,
    };
    Engine::new(&mirror, settings)?.run(subjects, |r| {
        eprintln!(
            "#{} round {}: {:?} (prepare {} ms, run {} ms)",
            r.pr, r.round, r.decision, r.prepare_ms, r.run_ms
        );
        record::append(records, r)
    })?;
    Ok(())
}

/// Refuse to add to records made under other rules: a pull request in them
/// would be skipped as if it had been decided under these.
fn comparable(done: &[Record], rules: &str) -> Result<(), String> {
    match done.iter().find(|r| r.rules.as_deref() != Some(rules)) {
        None => Ok(()),
        Some(r) => Err(format!(
            "#{} was recorded under other rules ({}, now {rules}): start a new records file",
            r.pr,
            r.rules.as_deref().unwrap_or("not recorded"),
        )),
    }
}

/// What is declared for `repo`; nothing for a repository not listed.
fn notes(repo: &str) -> Result<Inert, Box<dyn Error>> {
    let listed = NOTES.iter().filter(|(name, _)| *name == repo);
    Ok(Inert::new(
        listed.flat_map(|(_, folders)| folders.iter().copied()),
    )?)
}

fn summarize(root: &str, files: &[&str]) -> Result<(), Box<dyn Error>> {
    let mut records = Vec::new();
    for file in files {
        let path = PathBuf::from(file);
        if !path.is_file() {
            return Err(format!("{file}: no such file").into());
        }
        records.extend(record::load(&path)?);
    }
    let m5 = continuum_report::Report::build(Path::new(root))?;
    print!("{}", report::render(&records, &m5));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_made_under_other_rules_are_not_resumed() {
        let old = include_str!("../fixtures/2026-12-24/live.jsonl");
        let line = old.lines().next().expect("a record");
        let mut record =
            Record::from_json(&serde_json::from_str(line).expect("JSON")).expect("old");
        assert_eq!(record.rules, None);
        let now = rules(&notes("Rusty-Mill/rusty_mill").expect("folders"));
        assert!(comparable(&[], &now).is_ok());
        assert!(comparable(&[record.clone()], &now).is_err());
        record.rules = Some(rules(&notes("o/other").expect("none")));
        assert!(comparable(&[record.clone()], &now).is_err());
        record.rules = Some(now.clone());
        assert!(comparable(&[record], &now).is_ok());
    }
}
