//! Publish-once files: stage, fsync, hard-link without replacing, sync the directory.
//!
//! The single implementation of the protocol in `docs/change-store-v1.md`, shared by
//! the change store and the Change API's command log. Callers map [`FsError`] into
//! their own error type.

use std::{
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    process,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_STAGING_ATTEMPTS: u32 = 16;

/// Filesystem failure: the operation, the path it touched and the OS error.
#[derive(Debug)]
pub struct FsError {
    pub op: &'static str,
    pub path: PathBuf,
    pub source: io::Error,
}

impl fmt::Display for FsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}: {}", self.op, self.path.display(), self.source)
    }
}

impl std::error::Error for FsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

fn fs_err(op: &'static str, path: &Path) -> impl FnOnce(io::Error) -> FsError {
    let path = path.to_path_buf();
    move |source| FsError { op, path, source }
}

/// Result of [`Staging::publish`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Linked {
    /// This call linked the target: it holds exactly the published bytes, synced.
    Created,
    /// The target already existed and was kept unchanged. Its bytes are NOT
    /// verified and may differ from the ones passed in, or be damaged; the caller
    /// must read and check them before relying on them.
    Exists,
}

/// Private staging directory whose files become targets only by hard link.
#[derive(Debug)]
pub struct Staging {
    dir: PathBuf,
    link_op: &'static str,
    counter: AtomicU64,
}

impl Staging {
    /// Stage in `dir`, which the caller creates. `link_op` names link failures,
    /// e.g. `"link object"`.
    pub fn new(dir: PathBuf, link_op: &'static str) -> Self {
        Self {
            dir,
            link_op,
            counter: AtomicU64::new(0),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Durably write `bytes`, link them to `target` and sync its directory.
    /// An existing target is never replaced. A bare relative `target` such as
    /// `record` lives in, and syncs, the current directory.
    pub fn publish(&self, target: &Path, bytes: &[u8]) -> Result<Linked, FsError> {
        let (staged, mut file) = self.create()?;
        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(fs_err("write staging file", &staged))?;
        drop(file);
        let linked = match fs::hard_link(&staged, target) {
            Ok(()) => Linked::Created,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Linked::Exists,
            Err(e) => {
                // The link error is the one to report; a leftover staging file
                // is harmless because nothing reads staging files as targets.
                let _ = fs::remove_file(&staged);
                return Err(fs_err(self.link_op, target)(e));
            }
        };
        if let Some(parent) = parent_dir(target) {
            sync_dir(parent)?;
        }
        fs::remove_file(&staged).map_err(fs_err("remove staging file", &staged))?;
        Ok(linked)
    }

    fn create(&self) -> Result<(PathBuf, File), FsError> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        for _ in 0..MAX_STAGING_ATTEMPTS {
            let n = self.counter.fetch_add(1, Ordering::Relaxed);
            let path = self.dir.join(format!("{}-{nanos}-{n}.tmp", process::id()));
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => return Ok((path, file)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(fs_err("create staging file", &path)(e)),
            }
        }
        Err(fs_err("create staging file", &self.dir)(
            io::ErrorKind::AlreadyExists.into(),
        ))
    }
}

/// Directory holding `path`: `.` for a bare relative name, whose `parent()` is empty.
fn parent_dir(path: &Path) -> Option<&Path> {
    match path.parent() {
        Some(p) if p.as_os_str().is_empty() => Some(Path::new(".")),
        parent => parent,
    }
}

/// Persist directory entries (new links and subdirectories) across power loss.
#[cfg(unix)]
pub fn sync_dir(dir: &Path) -> Result<(), FsError> {
    File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(fs_err("sync directory", dir))
}

/// Flush a directory handle (`FlushFileBuffers`). Opening a directory needs
/// `FILE_FLAG_BACKUP_SEMANTICS`; flushing needs write access. Fails closed.
#[cfg(windows)]
pub fn sync_dir(dir: &Path) -> Result<(), FsError> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(dir)
        .and_then(|d| d.sync_all())
        .map_err(fs_err("sync directory", dir))
}

/// No known directory barrier: refuse rather than claim durability.
#[cfg(not(any(unix, windows)))]
pub fn sync_dir(dir: &Path) -> Result<(), FsError> {
    Err(fs_err("sync directory", dir)(
        io::ErrorKind::Unsupported.into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("durable-{name}-{}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("tmp")).expect("create temp dir");
        dir
    }

    #[test]
    fn publish_creates_then_keeps_existing_target() {
        let dir = temp_dir("keep");
        let staging = Staging::new(dir.join("tmp"), "link test");
        let target = dir.join("record");
        assert_eq!(
            staging.publish(&target, b"first").expect("first"),
            Linked::Created
        );
        assert_eq!(
            staging.publish(&target, b"second").expect("second"),
            Linked::Exists
        );
        assert_eq!(fs::read(&target).expect("read"), b"first");
        assert_eq!(fs::read_dir(staging.dir()).expect("list").count(), 0);
        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn link_failure_names_link_op_and_cleans_staging() {
        let dir = temp_dir("fail");
        let staging = Staging::new(dir.join("tmp"), "link test");
        let target = dir.join("missing").join("record");
        let err = staging.publish(&target, b"x").expect_err("parent missing");
        assert_eq!(err.op, "link test");
        assert_eq!(err.path, target);
        assert_eq!(fs::read_dir(staging.dir()).expect("list").count(), 0);
        fs::remove_dir_all(dir).expect("cleanup");
    }

    const RELATIVE_CHILD_ENV: &str = "CONTINUUM_DURABLE_RELATIVE_CHILD";

    #[test]
    fn parent_dir_of_bare_name_is_current_dir() {
        assert_eq!(parent_dir(Path::new("record")), Some(Path::new(".")));
        assert_eq!(parent_dir(Path::new("a/record")), Some(Path::new("a")));
    }

    /// Runs `relative_target_child` in a child process inside a disposable
    /// directory, so this process's working directory never changes.
    #[test]
    fn bare_relative_target_publishes_and_syncs() {
        let dir = temp_dir("relative");
        let exe = std::env::current_exe().expect("test binary path");
        let status = std::process::Command::new(exe)
            .args(["--exact", "durable::tests::relative_target_child"])
            .args(["--ignored", "--test-threads=1"])
            .current_dir(&dir)
            .env(RELATIVE_CHILD_ENV, "1")
            .status()
            .expect("spawn child test");
        assert!(status.success(), "child test failed: {status}");
        assert_eq!(fs::read(dir.join("record")).expect("read"), b"relative");
        assert_eq!(fs::read_dir(dir.join("tmp")).expect("list").count(), 0);
        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    #[ignore = "run only by bare_relative_target_publishes_and_syncs"]
    fn relative_target_child() {
        if std::env::var_os(RELATIVE_CHILD_ENV).is_none() {
            return;
        }
        let staging = Staging::new(PathBuf::from("tmp"), "link test");
        let linked = staging.publish(Path::new("record"), b"relative");
        assert_eq!(
            linked.expect("publish bare relative target"),
            Linked::Created
        );
    }

    #[test]
    fn missing_staging_dir_is_reported() {
        let dir = temp_dir("nostage");
        let staging = Staging::new(dir.join("absent"), "link test");
        let err = staging
            .publish(&dir.join("record"), b"x")
            .expect_err("no dir");
        assert_eq!(err.op, "create staging file");
        fs::remove_dir_all(dir).expect("cleanup");
    }
}
