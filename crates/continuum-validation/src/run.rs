//! The bounded runner: required checks in the exact candidate worktree.

use continuum_usage::{Metered, Unmeasured, Usage};
use continuum_worktree::CandidateWorktree;
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::evidence::{CheckResult, Evidence, FsArtifacts, Status};
use crate::inputs::{Check, Field, Inputs, Toolchain};
use crate::{Error, tree};

const RUNNER: &str = concat!("continuum-validation ", env!("CARGO_PKG_VERSION"));
const POLL: Duration = Duration::from_millis(5);
static NEXT: AtomicU64 = AtomicU64::new(0);

/// Validate `worktree` against `inputs`, storing logs in `artifacts`.
///
/// Before any check runs, the worktree's candidate, its lock file, the
/// toolchain probe and every tool probe must match `inputs`; otherwise nothing runs and the
/// mismatched [`Field`] is returned. Each check then runs with exactly the
/// bound environment, no stdin, and its own timeout and log limit. Setting
/// `cancel` stops the running check and the run; set before the first check
/// starts, it returns [`Error::Canceled`] and no evidence. Every log is durable
/// before the evidence is returned, and an I/O failure returns no evidence.
pub fn run(
    worktree: &CandidateWorktree,
    inputs: &Inputs,
    artifacts: &FsArtifacts,
    cancel: &AtomicBool,
) -> Result<Evidence, Error> {
    if let Some(field) = inputs.candidate_differs(worktree.candidate()) {
        return Err(Error::Mismatch(field));
    }
    let dir = worktree.path();
    if !tree::holds(dir, inputs.tree(), artifacts.staging())? {
        return Err(Error::Mismatch(Field::Tree));
    }
    verify_lock(dir, inputs)?;
    let tools = std::iter::once((inputs.toolchain(), Field::Toolchain))
        .chain(inputs.tools().iter().map(|tool| (tool, Field::Tools)));
    for (tool, field) in tools {
        verify_tool(dir, inputs, tool, field, artifacts, cancel)?;
        // Before the next process starts, so a probe cannot change the candidate.
        unchanged(dir, inputs, artifacts)?;
    }
    if cancel.load(Ordering::SeqCst) {
        return Err(Error::Canceled);
    }
    let started_ms = now_ms();
    let mut results = Vec::with_capacity(inputs.checks().len());
    for check in inputs.checks() {
        let result = run_check(dir, inputs, check, artifacts, cancel)?;
        // Before the next process starts, so each one sees the bound tree.
        unchanged(dir, inputs, artifacts)?;
        let stop = result.status == Status::Canceled;
        results.push(result);
        if stop {
            break;
        }
    }
    Ok(Evidence {
        inputs: inputs.clone(),
        results,
        runner: RUNNER.to_owned(),
        started_ms,
        finished_ms: now_ms(),
    })
}

/// A process that changed the candidate's files leaves the next one, and the
/// evidence, about another tree: stop with no evidence.
fn unchanged(dir: &Path, inputs: &Inputs, artifacts: &FsArtifacts) -> Result<(), Error> {
    match tree::holds(dir, inputs.tree(), artifacts.staging())? {
        true => Ok(()),
        false => Err(Error::TreeChanged),
    }
}

fn verify_lock(dir: &Path, inputs: &Inputs) -> Result<(), Error> {
    let path = dir.join(inputs.lock().path());
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(Error::Mismatch(Field::Lock)),
        Err(source) => return Err(Error::io("read lock file", &path, source)),
    };
    match <[u8; 32]>::from(Sha256::digest(&bytes)) == *inputs.lock().sha256() {
        true => Ok(()),
        false => Err(Error::Mismatch(Field::Lock)),
    }
}

/// Run `tool`'s probe; its trimmed stdout must equal the pinned version.
fn verify_tool(
    dir: &Path,
    inputs: &Inputs,
    tool: &Toolchain,
    field: Field,
    artifacts: &FsArtifacts,
    cancel: &AtomicBool,
) -> Result<(), Error> {
    let out = Output::create(artifacts.staging())?;
    let child = spawn(dir, inputs, tool.probe(), &out.file, Stdio::null())?;
    let (status, ..) = supervise(child, tool.probe(), &out, inputs.max_log_bytes(), cancel)?;
    let printed = out.finish(inputs.max_log_bytes())?;
    if status == Status::Canceled {
        return Err(Error::Canceled);
    }
    // `finish` keeps one byte past the limit, so a longer output is visible
    // here and never compared as a prefix.
    let matches = status == Status::Passed
        && printed.len() as u64 <= inputs.max_log_bytes()
        && String::from_utf8_lossy(&printed).trim() == tool.expected();
    match matches {
        true => Ok(()),
        false => Err(Error::Mismatch(field)),
    }
}

fn run_check(
    dir: &Path,
    inputs: &Inputs,
    check: &Check,
    artifacts: &FsArtifacts,
    cancel: &AtomicBool,
) -> Result<CheckResult, Error> {
    let limit = inputs.max_log_bytes();
    let (status, bytes, elapsed_ms, usage) = match cancel.load(Ordering::SeqCst) {
        true => {
            let usage = Usage::unmeasured(Unmeasured::NotRun);
            (Status::Canceled, Vec::new(), 0, usage)
        }
        false => {
            let out = Output::create(artifacts.staging())?;
            let stderr = Stdio::from(out.file.try_clone().map_err(|e| out.error(e))?);
            let child = spawn(dir, inputs, check, &out.file, stderr)?;
            let (status, elapsed_ms, usage) = supervise(child, check, &out, limit, cancel)?;
            let bytes = out.finish(limit)?;
            (status, bytes, elapsed_ms, usage)
        }
    };
    // A log over the limit fails the check even if the process exited
    // between two polls; the stored log is cut at the limit.
    let over = bytes.len() as u64 > limit;
    let status = match (over, status) {
        (true, Status::Passed | Status::Failed { .. }) => Status::LogLimit,
        (_, status) => status,
    };
    let kept = &bytes[..bytes.len().min(limit as usize)];
    Ok(CheckResult {
        name: check.name().to_owned(),
        status,
        log: artifacts.publish(kept)?,
        elapsed_ms,
        usage,
    })
}

fn spawn(
    dir: &Path,
    inputs: &Inputs,
    check: &Check,
    stdout: &File,
    stderr: Stdio,
) -> Result<Metered, Error> {
    let spawn_error = |source| Error::Spawn {
        check: check.name().to_owned(),
        source,
    };
    let argv = check.argv();
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .current_dir(dir)
        .env_clear()
        .envs(inputs.environment().iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout.try_clone().map_err(spawn_error)?))
        .stderr(stderr);
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    Metered::spawn(&mut command).map_err(spawn_error)
}

/// Wait for `child` within its timeout, log limit and the cancel flag.
fn supervise(
    mut child: Metered,
    check: &Check,
    out: &Output,
    limit: u64,
    cancel: &AtomicBool,
) -> Result<(Status, u64, Usage), Error> {
    let started = Instant::now();
    let wait_error = |source| Error::Spawn {
        check: check.name().to_owned(),
        source,
    };
    let (status, usage) = loop {
        let exit = child.try_wait().map_err(wait_error)?;
        // The bounds apply whether or not the process has exited by this
        // poll: an exit seen late is not a pass within the timeout.
        let cut = if started.elapsed() >= check.timeout() {
            Some(Status::TimedOut)
        } else if cancel.load(Ordering::SeqCst) {
            Some(Status::Canceled)
        } else if out.len()? > limit {
            Some(Status::LogLimit)
        } else {
            None
        };
        if let Some(status) = cut {
            // The check's own process; its group is ended once it is reaped.
            let usage = match exit {
                Some((_, usage)) => usage,
                None => child.kill().map_err(wait_error)?,
            };
            break (status, usage);
        }
        if let Some((exit, usage)) = exit {
            let status = match exit.success() {
                true => Status::Passed,
                false => Status::Failed { code: exit.code() },
            };
            break (status, usage);
        }
        std::thread::sleep(POLL);
    };
    // Descendants left behind by the check are part of it: end them too.
    kill_group(child.id()).map_err(wait_error)?;
    Ok((status, started.elapsed().as_millis() as u64, usage))
}

/// SIGKILL the check's process group. A group that is already gone is fine.
#[cfg(unix)]
fn kill_group(pid: u32) -> io::Result<()> {
    Command::new("kill")
        .args(["-KILL", "--", &format!("-{pid}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(drop)
}

#[cfg(not(unix))]
fn kill_group(_pid: u32) -> io::Result<()> {
    Ok(())
}

/// A live log file in the staging directory, removed once read.
struct Output {
    path: PathBuf,
    file: File,
}

impl Output {
    fn create(staging: &Path) -> Result<Self, Error> {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = staging.join(format!("run-{}-{n}.log", std::process::id()));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| Error::io("create log", &path, e))?;
        Ok(Self { path, file })
    }

    fn error(&self, source: io::Error) -> Error {
        Error::io("log", &self.path, source)
    }

    fn len(&self) -> Result<u64, Error> {
        self.file
            .metadata()
            .map(|m| m.len())
            .map_err(|e| self.error(e))
    }

    /// Up to one byte past `limit`, so an overrun is visible; then remove.
    fn finish(self, limit: u64) -> Result<Vec<u8>, Error> {
        use std::io::{Read, Seek};
        let mut file = &self.file;
        file.rewind().map_err(|e| self.error(e))?;
        let mut bytes = Vec::new();
        file.take(limit.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|e| self.error(e))?;
        std::fs::remove_file(&self.path).map_err(|e| self.error(e))?;
        Ok(bytes)
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}
