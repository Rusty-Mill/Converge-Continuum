//! [`Fetch`] adapter that replays a capture offline from its kept raw responses.
//!
//! Each response is stored as `<sha256>.json` (see the CLI's `raw_dir`). A path
//! is served only if the source manifest pinned it, and only if the stored
//! bytes still hash to the pinned digest.

use crate::capture::Fetch;
use crate::dataset::{Page, sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

/// Serves pinned pages from a raw-response directory.
pub struct RawDir {
    dir: PathBuf,
    pinned: BTreeMap<String, String>,
}

impl RawDir {
    pub fn new(dir: PathBuf, pages: &[Page]) -> Self {
        let pinned = pages
            .iter()
            .map(|p| (p.path.clone(), p.sha256.clone()))
            .collect();
        RawDir { dir, pinned }
    }
}

impl Fetch for RawDir {
    fn get(&self, path: &str) -> Result<Vec<u8>, String> {
        let digest = self
            .pinned
            .get(path)
            .ok_or("not pinned by the source manifest")?;
        let file = self.dir.join(format!("{digest}.json"));
        let bytes = fs::read(&file).map_err(|e| format!("{}: {e}", file.display()))?;
        if sha256(&bytes) != *digest {
            return Err(format!(
                "{}: bytes no longer match the pinned digest",
                file.display()
            ));
        }
        Ok(bytes)
    }
}
