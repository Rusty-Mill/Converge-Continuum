//! The journal: one append-only file of chained, checksummed commit frames.
//!
//! Essential state (stream versions, command keys, referenced artifacts) is a
//! deterministic projection rebuilt from the file on every open; other
//! projections follow with [`Journal::replay`]. See `docs/journal-v1.md`.

use crate::{
    ArtifactId, CommandKey, Corruption, JournalError, StreamId,
    artifacts::{ArtifactError, ArtifactStore},
    codec::{self, Command, Commit, HEADER, MAX_BODY, RecordedEvent, TRAILER},
    ids::{Digest, hex},
};
use continuum_store::durable::{FsError, Linked, Staging, sync_dir};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const FORMAT: &[u8] = b"converge-continuum journal 1\n";
const ZERO: Digest = [0; 32];

/// A position between commits: the last journal sequence number included and the
/// chained digest of the history up to it. A projection stores the cursor it has
/// applied; replay from it fails with `Diverged` unless the journal still holds
/// exactly that history.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Cursor {
    pub seq: u64,
    pub digest: Digest,
}

impl Cursor {
    /// Before the first event.
    pub const START: Self = Self {
        seq: 0,
        digest: ZERO,
    };
}

/// Whether [`Journal::append`] wrote the command or found it already committed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Committed,
    /// Same key and identical request: the original positions, nothing written.
    Replayed,
}

/// Where a command's events landed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Receipt {
    pub outcome: Outcome,
    pub first_seq: u64,
    pub last_seq: u64,
    /// Stream version of the command's last event.
    pub version: u64,
    /// Cursor just after the command.
    pub cursor: Cursor,
}

/// What [`Journal::open`] did to reach a consistent state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Recovery {
    pub commits: usize,
    /// Bytes past the last verified frame (an interrupted append), moved here
    /// durably and cut from the journal. Never acknowledged, never deleted.
    pub quarantined: Option<PathBuf>,
}

/// Result of [`Journal::verify`]. Journal damage is an error, not a report entry.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IntegrityReport {
    pub head: Option<Cursor>,
    pub events: u64,
    /// Referenced by a committed event but absent.
    pub missing: Vec<ArtifactId>,
    /// Stored, but the bytes do not match the identity.
    pub corrupt: Vec<ArtifactId>,
    /// Stored and verified but referenced by no event: retention candidates.
    pub unreferenced: Vec<ArtifactId>,
    pub stray: Vec<PathBuf>,
    pub pending_staging: Vec<PathBuf>,
}

#[derive(Clone, Debug)]
struct Entry {
    offset: u64,
    body_len: usize,
    first_seq: u64,
    last_seq: u64,
    last_version: u64,
    digest: Digest,
}

/// Single-writer journal over a directory. A second open of the same directory,
/// in any process, fails with `Locked` while this one lives.
#[derive(Debug)]
pub struct Journal {
    root: PathBuf,
    file: File,
    _lock: WriterLock,
    artifacts: ArtifactStore,
    end: u64,
    head: Cursor,
    index: Vec<Entry>,
    streams: BTreeMap<StreamId, u64>,
    keys: HashMap<CommandKey, (Digest, usize)>,
    /// Commit indexes per stream, in order: the per-stream read index.
    stream_commits: HashMap<StreamId, Vec<usize>>,
    referenced: BTreeSet<ArtifactId>,
    poisoned: bool,
}

fn io_err(op: &'static str, path: &Path) -> impl FnOnce(io::Error) -> JournalError {
    let path = path.to_path_buf();
    move |source| JournalError::Io(FsError { op, path, source })
}

impl Journal {
    /// Open or create the journal at `root` (whose parent must exist), verify the
    /// whole file, quarantine an interrupted tail, and rebuild essential state.
    pub fn open(root: impl Into<PathBuf>) -> Result<(Self, Recovery), JournalError> {
        let root = root.into();
        create_layout(&root)?;
        let lock = lock(&root.join("LOCK"))?;
        let path = root.join("journal");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(io_err("open journal", &path))?;
        sync_dir(&root)?;
        let mut journal = Self {
            artifacts: ArtifactStore::new(objects(&root), root.join("tmp")),
            root,
            file,
            _lock: lock,
            end: 0,
            head: Cursor::START,
            index: Vec::new(),
            streams: BTreeMap::new(),
            keys: HashMap::new(),
            stream_commits: HashMap::new(),
            referenced: BTreeSet::new(),
            poisoned: false,
        };
        let quarantined = journal.load()?;
        let commits = journal.index.len();
        Ok((
            journal,
            Recovery {
                commits,
                quarantined,
            },
        ))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The artifact directory. Store an artifact here before a commit references it.
    pub fn artifacts(&self) -> &ArtifactStore {
        &self.artifacts
    }

    /// Cursor after the last commit.
    pub fn head(&self) -> Cursor {
        self.head
    }

    /// Version of `stream`'s latest event; 0 when it has none.
    pub fn stream_version(&self, stream: &StreamId) -> u64 {
        self.streams.get(stream).copied().unwrap_or(0)
    }

    /// Up to `limit` events of `stream` with version above `after`, oldest first.
    /// Reads and re-verifies only that stream's frames.
    pub fn read_stream(
        &self,
        stream: &StreamId,
        after: u64,
        limit: usize,
    ) -> Result<Vec<RecordedEvent>, JournalError> {
        let Some(commits) = self.stream_commits.get(stream) else {
            return Ok(Vec::new());
        };
        let start = commits.partition_point(|&i| self.index[i].last_version <= after);
        let mut out = Vec::new();
        for &i in &commits[start..] {
            if out.len() >= limit {
                break;
            }
            let prev = i.checked_sub(1).map_or(ZERO, |p| self.index[p].digest);
            let commit = read_frame(&self.file, &self.path(), &self.index[i], &prev)?;
            out.extend(
                commit
                    .events()
                    .filter(|e| e.version > after)
                    .take(limit - out.len()),
            );
        }
        Ok(out)
    }

    /// The receipt of the command committed under `key`, if any.
    pub fn lookup(&self, key: &CommandKey) -> Option<Receipt> {
        self.keys
            .get(key)
            .map(|&(_, i)| self.receipt(i, Outcome::Replayed))
    }

    /// Artifacts referenced by committed events. Retention must keep all of them.
    pub fn referenced_artifacts(&self) -> &BTreeSet<ArtifactId> {
        &self.referenced
    }

    /// Append `cmd` atomically and durably, once per key.
    ///
    /// Order: bounds, then key (an identical retry returns `Replayed` even when
    /// the stream has moved on; a different request is `KeyConflict`), then the
    /// expected version, then every referenced artifact. Only then is the frame
    /// written and synced. A failed write poisons the journal: reopen to recover,
    /// then [`Journal::lookup`] the key, because the outcome is unknown.
    pub fn append(&mut self, cmd: Command) -> Result<Receipt, JournalError> {
        if self.poisoned {
            return Err(JournalError::Poisoned);
        }
        codec::check_bounds(&cmd).map_err(JournalError::Invalid)?;
        let fp = codec::fingerprint(&cmd);
        if let Some(&(bound, i)) = self.keys.get(&cmd.key) {
            if bound != fp {
                return Err(JournalError::KeyConflict { key: cmd.key });
            }
            return Ok(self.receipt(i, Outcome::Replayed));
        }
        let actual = self.stream_version(&cmd.stream);
        if !cmd.expected.admits(actual) {
            return Err(JournalError::VersionConflict {
                stream: cmd.stream,
                expected: cmd.expected,
                actual,
            });
        }
        for id in cmd.events.iter().flat_map(|e| &e.artifacts) {
            if !self.artifacts.require(id)? {
                return Err(JournalError::MissingArtifact { id: *id });
            }
        }
        let first_seq = self.head.seq + 1;
        if first_seq.checked_add(cmd.events.len() as u64).is_none() {
            return Err(JournalError::Invalid(codec::Malformed(
                "sequence exhausted",
            )));
        }
        let commit = Commit {
            first_seq,
            base_version: actual,
            command: cmd,
        };
        let body = codec::encode_body(&commit).map_err(JournalError::Invalid)?;
        let (bytes, digest) = codec::frame(&self.head.digest, &body);
        if let Err(e) = self.write_at_end(&bytes) {
            self.poisoned = true;
            return Err(e);
        }
        let offset = self.end;
        self.end += bytes.len() as u64;
        self.admit(commit, offset, body.len(), digest, fp);
        Ok(self.receipt(self.index.len() - 1, Outcome::Committed))
    }

    /// Deliver every event after `after`, in sequence order, to `apply`, and
    /// return the cursor reached. Frames are re-read and re-verified.
    pub fn replay<E>(
        &self,
        after: Cursor,
        mut apply: impl FnMut(&RecordedEvent) -> Result<(), E>,
    ) -> Result<Cursor, ReplayError<E>> {
        let start = self.resume_index(after)?;
        let mut cursor = after;
        for entry in &self.index[start..] {
            let commit = read_frame(&self.file, &self.path(), entry, &cursor.digest)?;
            for event in commit.events() {
                apply(&event).map_err(ReplayError::Apply)?;
            }
            cursor = Cursor {
                seq: entry.last_seq,
                digest: entry.digest,
            };
        }
        Ok(cursor)
    }

    /// Re-verify the whole journal and every referenced artifact. Reads only.
    pub fn verify(&self) -> Result<IntegrityReport, JournalError> {
        let mut events = 0;
        let head = self
            .replay(Cursor::START, |_| {
                events += 1;
                Ok::<(), std::convert::Infallible>(())
            })
            .map_err(|e| match e {
                ReplayError::Journal(e) => e,
                ReplayError::Apply(never) => match never {},
            })?;
        let mut report = IntegrityReport {
            head: (head.seq > 0).then_some(head),
            events,
            ..IntegrityReport::default()
        };
        for id in &self.referenced {
            match self.artifacts.get(id) {
                Ok(Some(_)) => {}
                Ok(None) => report.missing.push(*id),
                Err(ArtifactError::Corrupt { .. }) => report.corrupt.push(*id),
                Err(e) => return Err(e.into()),
            }
        }
        let scan = self.artifacts.scan()?;
        report.unreferenced = scan
            .verified
            .into_iter()
            .filter(|id| !self.referenced.contains(id))
            .collect();
        report.corrupt.extend(
            scan.corrupt
                .into_iter()
                .filter(|id| !self.referenced.contains(id)),
        );
        report.corrupt.sort();
        report.stray = scan.stray;
        let tmp = self.root.join("tmp");
        for entry in fs::read_dir(&tmp).map_err(io_err("list directory", &tmp))? {
            report
                .pending_staging
                .push(entry.map_err(io_err("list directory", &tmp))?.path());
        }
        report.pending_staging.sort();
        Ok(report)
    }

    fn path(&self) -> PathBuf {
        self.root.join("journal")
    }

    fn receipt(&self, i: usize, outcome: Outcome) -> Receipt {
        let e = &self.index[i];
        Receipt {
            outcome,
            first_seq: e.first_seq,
            last_seq: e.last_seq,
            version: e.last_version,
            cursor: Cursor {
                seq: e.last_seq,
                digest: e.digest,
            },
        }
    }

    fn resume_index(&self, after: Cursor) -> Result<usize, JournalError> {
        if after == Cursor::START {
            return Ok(0);
        }
        let i = self
            .index
            .binary_search_by_key(&after.seq, |e| e.last_seq)
            .map_err(|_| JournalError::Diverged { cursor: after })?;
        if self.index[i].digest != after.digest {
            return Err(JournalError::Diverged { cursor: after });
        }
        Ok(i + 1)
    }

    fn write_at_end(&mut self, bytes: &[u8]) -> Result<(), JournalError> {
        let path = self.path();
        self.file
            .seek(SeekFrom::Start(self.end))
            .and_then(|_| self.file.write_all(bytes))
            .and_then(|()| self.file.sync_all())
            .map_err(io_err("append journal", &path))
    }

    /// Apply a verified commit to the essential state.
    fn admit(&mut self, commit: Commit, offset: u64, body_len: usize, digest: Digest, fp: Digest) {
        let last_seq = commit.last_seq();
        let last_version = commit.base_version + commit.command.events.len() as u64;
        let Command {
            key,
            stream,
            events,
            ..
        } = commit.command;
        self.referenced
            .extend(events.iter().flat_map(|e| e.artifacts.iter().copied()));
        self.stream_commits
            .entry(stream.clone())
            .or_default()
            .push(self.index.len());
        self.streams.insert(stream, last_version);
        self.keys.insert(key, (fp, self.index.len()));
        self.index.push(Entry {
            offset,
            body_len,
            first_seq: commit.first_seq,
            last_seq,
            last_version,
            digest,
        });
        self.head = Cursor {
            seq: last_seq,
            digest,
        };
    }

    /// Verify every frame from the start; quarantine an incomplete or unverifiable
    /// final frame. Any damage before the final frame is `Corrupt`.
    fn load(&mut self) -> Result<Option<PathBuf>, JournalError> {
        let path = self.path();
        let len = self
            .file
            .metadata()
            .map_err(io_err("stat journal", &path))?
            .len();
        let file = self
            .file
            .try_clone()
            .map_err(io_err("read journal", &path))?;
        let mut reader = BufReader::new(file);
        reader
            .seek(SeekFrom::Start(0))
            .map_err(io_err("read journal", &path))?;
        let mut offset = 0u64;
        while offset < len {
            let Some((body, digest)) = next_frame(&mut reader, &path, offset, len, &self.head)?
            else {
                drop(reader);
                return self.quarantine_tail(offset, len).map(Some);
            };
            let corrupt = |reason| JournalError::Corrupt { offset, reason };
            let commit =
                codec::decode_body(&body).map_err(|m| corrupt(Corruption::Malformed(m)))?;
            self.check_continuity(&commit).map_err(corrupt)?;
            let fp = codec::fingerprint(&commit.command);
            self.admit(commit, offset, body.len(), digest, fp);
            offset += (HEADER + body.len() + TRAILER) as u64;
        }
        self.end = offset;
        Ok(None)
    }

    fn check_continuity(&self, commit: &Commit) -> Result<(), Corruption> {
        let expected = self.head.seq + 1;
        if commit.first_seq != expected {
            return Err(Corruption::SequenceGap {
                expected,
                found: commit.first_seq,
            });
        }
        let stream = &commit.command.stream;
        let version = self.stream_version(stream);
        if commit.base_version != version {
            return Err(Corruption::VersionGap {
                stream: stream.clone(),
                expected: version,
                found: commit.base_version,
            });
        }
        if self.keys.contains_key(&commit.command.key) {
            return Err(Corruption::DuplicateKey {
                key: commit.command.key.clone(),
            });
        }
        Ok(())
    }

    /// Copy the tail to `quarantine/` in fixed-size chunks (memory stays bounded
    /// however long the tail is) and sync it; only then cut it from the journal.
    fn quarantine_tail(&mut self, offset: u64, len: u64) -> Result<PathBuf, JournalError> {
        let staged = self.root.join("tmp").join(format!(
            "tail-{offset}-{}-{}.tmp",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let quarantine = self.root.join("quarantine");
        let target = match publish_tail(&self.file, offset, len, &staged, &quarantine) {
            Ok(target) => target,
            Err(e) => {
                // Remove only this attempt's own staging file. A quarantine file
                // that was already linked is a separate name and stays. The
                // publication error is the one to report; a staging file that
                // cannot be removed is listed by `verify` as pending staging.
                let _ = fs::remove_file(&staged);
                return Err(e);
            }
        };
        let path = self.path();
        self.file
            .set_len(offset)
            .and_then(|()| self.file.sync_all())
            .map_err(io_err("truncate journal tail", &path))?;
        self.end = offset;
        Ok(target)
    }
}

/// Stage bytes `[offset, len)` of `journal` in `staged`, fsync, hard-link them to
/// `quarantine/tail-<offset>-<sha256>` (an existing link must hold the same
/// bytes), sync `quarantine` and remove the staging name.
fn publish_tail(
    journal: &File,
    offset: u64,
    len: u64,
    staged: &Path,
    quarantine: &Path,
) -> Result<PathBuf, JournalError> {
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(staged)
        .map_err(io_err("create quarantine staging file", staged))?;
    let digest =
        copy_range(journal, offset, len, &mut out).map_err(io_err("copy journal tail", staged))?;
    out.sync_all()
        .map_err(io_err("sync quarantine staging file", staged))?;
    drop(out);
    let target = quarantine.join(format!("tail-{offset}-{}", hex(&digest)));
    match fs::hard_link(staged, &target) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let read = io_err("read quarantine", &target);
            let existing = File::open(&target).map_err(read)?;
            let size = len - offset;
            let same = existing.metadata().map(|m| m.len()).ok() == Some(size)
                && copy_range(&existing, 0, size, &mut io::sink())
                    .map_err(io_err("read quarantine", &target))?
                    == digest;
            if !same {
                return Err(io_err("quarantine journal tail", &target)(e));
            }
        }
        Err(e) => return Err(io_err("quarantine journal tail", &target)(e)),
    }
    sync_dir(quarantine)?;
    fs::remove_file(staged).map_err(io_err("remove quarantine staging file", staged))?;
    Ok(target)
}

/// Size of the buffer used to scan and copy a journal tail.
const CHUNK: usize = 64 * 1024;

/// Copy bytes `[from, to)` of `file` into `out` in [`CHUNK`]-sized pieces and
/// return their SHA-256.
fn copy_range(file: &File, from: u64, to: u64, out: &mut impl Write) -> io::Result<Digest> {
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; CHUNK];
    let mut at = from;
    while at < to {
        let n = CHUNK.min((to - at) as usize);
        read_exact_at(file, &mut buf[..n], at)?;
        hash.update(&buf[..n]);
        out.write_all(&buf[..n])?;
        at += n as u64;
    }
    Ok(hash.finalize().into())
}

/// Read the frame at `offset`, or `None` when the rest of the file is an
/// interrupted append: a header prefix, unwritten (zero) bytes, a verified header
/// whose frame runs past the end, or a final full-length frame failing its digest.
fn next_frame(
    reader: &mut impl Read,
    path: &Path,
    offset: u64,
    len: u64,
    head: &Cursor,
) -> Result<Option<(Vec<u8>, Digest)>, JournalError> {
    let remaining = len - offset;
    if remaining < HEADER as u64 {
        return Ok(None);
    }
    let corrupt = |reason| JournalError::Corrupt { offset, reason };
    let mut header = [0u8; HEADER];
    reader
        .read_exact(&mut header)
        .map_err(io_err("read journal", path))?;
    let Some(body_len) = codec::parse_header(header) else {
        return if header == [0; HEADER] && rest_is_zero(reader, path)? {
            Ok(None)
        } else {
            Err(corrupt(Corruption::HeaderMismatch))
        };
    };
    let body_len = u64::from(body_len);
    let frame_len = HEADER as u64 + body_len + TRAILER as u64;
    if body_len > MAX_BODY as u64 {
        return Err(corrupt(Corruption::Oversized));
    }
    if frame_len > remaining {
        return Ok(None);
    }
    let mut body = vec![0u8; body_len as usize];
    let mut trailer = [0u8; TRAILER];
    reader
        .read_exact(&mut body)
        .and_then(|()| reader.read_exact(&mut trailer))
        .map_err(io_err("read journal", path))?;
    let digest = codec::frame_digest(&head.digest, &body);
    if digest == trailer {
        return Ok(Some((body, digest)));
    }
    if frame_len == remaining {
        return Ok(None);
    }
    Err(corrupt(Corruption::DigestMismatch))
}

fn rest_is_zero(reader: &mut impl Read, path: &Path) -> Result<bool, JournalError> {
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(io_err("read journal", path))?;
        if n == 0 {
            return Ok(true);
        }
        if buf[..n].iter().any(|&b| b != 0) {
            return Ok(false);
        }
    }
}

fn read_frame(
    file: &File,
    path: &Path,
    entry: &Entry,
    prev: &Digest,
) -> Result<Commit, JournalError> {
    let corrupt = |reason| JournalError::Corrupt {
        offset: entry.offset,
        reason,
    };
    let mut header = [0u8; HEADER];
    let mut rest = vec![0u8; entry.body_len + TRAILER];
    read_exact_at(file, &mut header, entry.offset)
        .and_then(|()| read_exact_at(file, &mut rest, entry.offset + HEADER as u64))
        .map_err(io_err("read journal", path))?;
    if codec::parse_header(header) != Some(entry.body_len as u32) {
        return Err(corrupt(Corruption::HeaderMismatch));
    }
    let (body, trailer) = rest.split_at(entry.body_len);
    let digest = codec::frame_digest(prev, body);
    if digest != trailer || digest != entry.digest {
        return Err(corrupt(Corruption::DigestMismatch));
    }
    let commit = codec::decode_body(body).map_err(|m| corrupt(Corruption::Malformed(m)))?;
    if commit.first_seq != entry.first_seq {
        return Err(corrupt(Corruption::SequenceGap {
            expected: entry.first_seq,
            found: commit.first_seq,
        }));
    }
    Ok(commit)
}

/// Positional read: never moves the shared file cursor, so concurrent replays
/// on one `Journal` cannot interleave each other's seeks.
#[cfg(unix)]
fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn read_exact_at(_: &File, _: &mut [u8], _: u64) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

fn objects(root: &Path) -> PathBuf {
    root.join("artifacts").join("sha256")
}

fn create_layout(root: &Path) -> Result<(), JournalError> {
    let parent = match root.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    if !parent.is_dir() {
        return Err(io_err("open journal parent", &parent)(
            io::ErrorKind::NotFound.into(),
        ));
    }
    match fs::create_dir(root) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => {
            return Err(io_err("create directory", root)(e));
        }
        _ => {}
    }
    for dir in [objects(root), root.join("tmp"), root.join("quarantine")] {
        fs::create_dir_all(&dir).map_err(io_err("create directory", &dir))?;
    }
    for dir in [&objects(root), &root.join("artifacts"), root, &parent] {
        sync_dir(dir)?;
    }
    sync_dir(&root.join("tmp"))?;
    sync_dir(&root.join("quarantine"))?;
    let marker = root.join("FORMAT");
    let staging = Staging::new(root.join("tmp"), "create journal format marker");
    if staging.publish(&marker, FORMAT)? == Linked::Exists
        && fs::read(&marker).map_err(io_err("read format marker", &marker))? != FORMAT
    {
        return Err(JournalError::UnsupportedLayout {
            path: root.to_path_buf(),
        });
    }
    Ok(())
}

/// The writer's exclusive OS lock, released when dropped.
///
/// Closing the file is not enough on Unix: the lock belongs to the open file
/// description, and a child process that another thread is spawning holds a copy
/// of the descriptor until its `exec`. Until then the lock would outlive the
/// journal, and a reopen would fail with `Locked`.
#[derive(Debug)]
struct WriterLock(File);

impl Drop for WriterLock {
    fn drop(&mut self) {
        // On failure the lock still goes with the last copy of the descriptor.
        let _ = self.0.unlock();
    }
}

fn lock(path: &Path) -> Result<WriterLock, JournalError> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(io_err("open lock", path))?;
    match file.try_lock() {
        Ok(()) => Ok(WriterLock(file)),
        Err(TryLockError::WouldBlock) => Err(JournalError::Locked {
            path: path.to_path_buf(),
        }),
        Err(TryLockError::Error(e)) => Err(io_err("lock journal", path)(e)),
    }
}

/// Failure of [`Journal::replay`]: the journal's, or the projection's own.
#[derive(Debug)]
pub enum ReplayError<E> {
    Journal(JournalError),
    Apply(E),
}

impl<E> From<JournalError> for ReplayError<E> {
    fn from(e: JournalError) -> Self {
        Self::Journal(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EventKind, ExpectedVersion, NewEvent};

    fn command(key: &str, stream: &str) -> Command {
        Command {
            key: CommandKey::new(key).expect("key"),
            stream: StreamId::new(stream).expect("stream"),
            expected: ExpectedVersion::Any,
            events: vec![NewEvent {
                kind: EventKind::new("e").expect("kind"),
                schema: 1,
                artifacts: vec![],
                payload: vec![],
            }],
        }
    }

    /// Write correctly chained frames for `commits`, as a buggy or hostile writer
    /// could, so only the continuity checks can reject them. Two extra valid
    /// frames follow, so the damage is never the final frame.
    fn forged(name: &str, commits: &[(u64, u64, &str, &str)]) -> Result<Journal, JournalError> {
        let dir =
            std::env::temp_dir().join(format!("journal-forged-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        let root = dir.join("j");
        drop(Journal::open(&root).expect("create"));
        let mut prev = ZERO;
        let mut bytes = Vec::new();
        for &(first_seq, base_version, key, stream) in commits {
            let commit = Commit {
                first_seq,
                base_version,
                command: command(key, stream),
            };
            let body = codec::encode_body(&commit).expect("encode");
            let (frame, digest) = codec::frame(&prev, &body);
            bytes.extend_from_slice(&frame);
            prev = digest;
        }
        fs::write(root.join("journal"), bytes).expect("write");
        let result = Journal::open(&root).map(|(j, _)| j);
        let _ = fs::remove_dir_all(&dir);
        result
    }

    fn reason(result: Result<Journal, JournalError>) -> Corruption {
        match result {
            Err(JournalError::Corrupt { reason, .. }) => reason,
            other => panic!("expected corruption, got {other:?}"),
        }
    }

    /// A child process being spawned holds a copy of the lock's descriptor until
    /// its `exec`; the clone stands in for it.
    #[test]
    fn dropping_the_journal_unlocks_it_while_a_copy_of_the_lock_is_open() {
        let dir = std::env::temp_dir().join(format!("journal-lock-copy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        let root = dir.join("j");
        let journal = Journal::open(&root).expect("create").0;
        let copy = journal._lock.0.try_clone().expect("clone");
        assert!(matches!(
            Journal::open(&root),
            Err(JournalError::Locked { .. })
        ));
        drop(journal);
        let reopened = Journal::open(&root).map(|_| ());
        drop(copy);
        let _ = fs::remove_dir_all(&dir);
        reopened.expect("reopen");
    }

    #[test]
    fn forged_history_that_is_continuous_opens() {
        let j = forged(
            "ok",
            &[(1, 0, "a", "s"), (2, 1, "b", "s"), (3, 0, "c", "t")],
        );
        assert_eq!(j.expect("open").head().seq, 3);
    }

    #[test]
    fn sequence_gap_is_corruption() {
        let r = forged(
            "seq",
            &[(1, 0, "a", "s"), (3, 1, "b", "s"), (4, 0, "c", "t")],
        );
        assert_eq!(
            reason(r),
            Corruption::SequenceGap {
                expected: 2,
                found: 3
            }
        );
    }

    #[test]
    fn stream_version_gap_is_corruption() {
        let r = forged(
            "ver",
            &[(1, 0, "a", "s"), (2, 2, "b", "s"), (3, 0, "c", "t")],
        );
        assert!(matches!(
            reason(r),
            Corruption::VersionGap {
                expected: 1,
                found: 2,
                ..
            }
        ));
    }

    #[test]
    fn duplicate_key_is_corruption() {
        let r = forged(
            "key",
            &[(1, 0, "a", "s"), (2, 0, "a", "t"), (3, 0, "c", "u")],
        );
        assert!(matches!(reason(r), Corruption::DuplicateKey { .. }));
    }
}
