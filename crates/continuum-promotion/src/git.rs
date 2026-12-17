//! Remote adapter over the `git` executable: `ls-remote` to read, and a push
//! whose lease is the compare-and-swap precondition.
//!
//! The update is `git push --porcelain --force-with-lease=<ref>:<expected>
//! <url> <new>:<ref>` with no `+` refspec. The lease makes Git refuse unless the
//! remote advertises exactly `expected`, and sends `expected` as the ref's old
//! value, which `receive-pack` checks again under the ref lock. Before pushing,
//! the adapter requires `new` to descend from `expected`, so the update is always
//! a fast-forward: the lease is a precondition, never a licence to rewrite.

use continuum_authority::Branch;
use continuum_git::{clear_ambient_env, hex};
use continuum_kernel::GitObjectId;
use continuum_ports::RepositoryId;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::remote::{Cas, Remote, RemoteError};

/// Transports whose push carries the old value checked under the ref lock.
/// Plain `http://`, remote helpers (`<helper>::`) and anything else are refused.
fn supported(url: &str) -> bool {
    let scheme = url.split_once("://").map(|(s, _)| s);
    match scheme {
        Some(s) => matches!(s, "file" | "ssh" | "git+ssh" | "https"),
        // Local paths and scp-like `user@host:path`, but not `helper::address`.
        None => !url.contains("::") && !url.is_empty(),
    }
}

/// One repository's remote, reached from a local repository holding the
/// candidate objects.
#[derive(Clone, Debug)]
pub struct GitRemote {
    repository: RepositoryId,
    local: PathBuf,
    url: String,
    timeout: Duration,
}

impl GitRemote {
    /// `local` is the repository the candidate commit is in; `url` the remote.
    /// A process that runs past `timeout` is killed and its outcome is unknown.
    pub fn new(repository: RepositoryId, local: &Path, url: &str, timeout: Duration) -> Self {
        Self {
            repository,
            local: local.to_path_buf(),
            url: url.to_owned(),
            timeout,
        }
    }

    fn git(&self) -> Command {
        let mut command = Command::new("git");
        clear_ambient_env(&mut command);
        command
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .arg("-C")
            .arg(&self.local)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn ancestor(&self, base: &GitObjectId, new: &GitObjectId) -> Result<bool, String> {
        let mut command = self.git();
        command.args(["merge-base", "--is-ancestor", &hex(base), &hex(new)]);
        match run(command, self.timeout)? {
            Done { code: Some(0), .. } => Ok(true),
            Done { code: Some(1), .. } => Ok(false),
            done => Err(format!("merge-base failed: {}", done.stderr.trim())),
        }
    }
}

struct Done {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// Run to completion, or kill at `timeout` (`Err` with "timed out").
fn run(mut command: Command, timeout: Duration) -> Result<Done, String> {
    let mut child = command.spawn().map_err(|e| format!("spawn git: {e}"))?;
    let stdout = drain(&mut child, true);
    let stderr = drain(&mut child, false);
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                // Best effort: the outcome is reported unknown whether or not the kill lands.
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("timed out after {timeout:?}"));
            }
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(e) => return Err(format!("wait for git: {e}")),
        }
    };
    Ok(Done {
        code: status.code(),
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    })
}

fn drain(child: &mut Child, stdout: bool) -> thread::JoinHandle<String> {
    let pipe: Option<Box<dyn Read + Send>> = if stdout {
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>)
    } else {
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>)
    };
    thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            // A read error leaves what was read; callers treat missing output as ambiguous.
            let _ = pipe.read_to_end(&mut bytes);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

/// The porcelain status of `reference` in `git push --porcelain` output:
/// `<flag>\t<from>:<to>\t<summary>`.
fn status_of<'a>(stdout: &'a str, reference: &str) -> Option<(char, &'a str)> {
    stdout.lines().find_map(|line| {
        let mut fields = line.splitn(3, '\t');
        let flag = fields.next()?.chars().next()?;
        let refs = fields.next()?;
        let summary = fields.next().unwrap_or("");
        let to = refs.rsplit_once(':').map(|(_, to)| to)?;
        (to == reference).then_some((flag, summary))
    })
}

fn parse_oid(format: u8, text: &str) -> Result<GitObjectId, RemoteError> {
    GitObjectId::from_hex(format, text).map_err(|_| RemoteError(format!("bad object id {text}")))
}

impl Remote for GitRemote {
    fn repository(&self) -> &RepositoryId {
        &self.repository
    }

    fn read(&mut self, branch: &Branch) -> Result<Option<GitObjectId>, RemoteError> {
        if !supported(&self.url) {
            return Err(RemoteError("unsupported transport".into()));
        }
        let reference = format!("refs/heads/{branch}");
        let mut command = self.git();
        command.args(["ls-remote", "--refs", "--", &self.url, &reference]);
        let done = run(command, self.timeout).map_err(RemoteError)?;
        if done.code != Some(0) {
            return Err(RemoteError(format!("ls-remote: {}", done.stderr.trim())));
        }
        // ls-remote matches patterns by suffix; keep only the exact ref.
        let mut found = None;
        for line in done.stdout.lines() {
            let Some((oid, name)) = line.split_once('\t') else {
                return Err(RemoteError(format!("ls-remote: bad line {line:?}")));
            };
            if name == reference {
                let format = if oid.len() == 64 { 2 } else { 1 };
                found = Some(parse_oid(format, oid)?);
            }
        }
        Ok(found)
    }

    fn compare_and_swap(
        &mut self,
        branch: &Branch,
        expected: &GitObjectId,
        new: &GitObjectId,
    ) -> Cas {
        if !supported(&self.url) {
            return Cas::NotSent("transport cannot guarantee compare-and-swap".into());
        }
        match self.ancestor(expected, new) {
            Ok(true) => {}
            Ok(false) => return Cas::NotSent("candidate does not descend from the base".into()),
            Err(why) => return Cas::NotSent(why),
        }
        let reference = format!("refs/heads/{branch}");
        let mut command = self.git();
        command.args([
            "push",
            "--porcelain",
            "--no-verify",
            &format!("--force-with-lease={reference}:{}", hex(expected)),
            "--",
            &self.url,
            &format!("{}:{reference}", hex(new)),
        ]);
        let done = match run(command, self.timeout) {
            Ok(done) => done,
            Err(why) => return Cas::Unknown(why),
        };
        match status_of(&done.stdout, &reference) {
            Some((' ' | '*' | '+', _)) => Cas::Updated,
            Some(('!' | '=', summary)) => Cas::Rejected(summary.to_owned()),
            _ => Cas::Unknown(format!(
                "no status for {reference} (exit {:?}): {}",
                done.code,
                done.stderr.trim()
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_transports_with_a_locked_old_value_check_are_supported() {
        for url in [
            "/srv/repo.git",
            "file:///srv/repo.git",
            "ssh://h/r",
            "git@h:r",
            "https://h/r",
        ] {
            assert!(supported(url), "{url}");
        }
        for url in ["http://h/r", "ext::sh -c x", "foo::bar", "", "ftp://h/r"] {
            assert!(!supported(url), "{url}");
        }
    }

    #[test]
    fn porcelain_status_is_matched_on_the_exact_destination_ref() {
        let out = "To /r\n!\tabc:refs/heads/main\t[rejected] (stale info)\n \tabc:refs/heads/main2\tx..y\nDone\n";
        assert_eq!(
            status_of(out, "refs/heads/main"),
            Some(('!', "[rejected] (stale info)"))
        );
        assert_eq!(status_of(out, "refs/heads/main2").map(|s| s.0), Some(' '));
        assert_eq!(status_of(out, "refs/heads/other"), None);
    }
}
