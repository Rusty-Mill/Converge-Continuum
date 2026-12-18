//! [`Fetch`] adapter over the GitHub CLI: `gh api -X GET <path>`.
//!
//! Only GET is ever issued. Authentication is whatever `gh` already holds;
//! this adapter neither reads nor stores credentials.

use crate::capture::Fetch;
use std::process::Command;

/// Fetches through `gh api`.
pub struct GhCli;

impl Fetch for GhCli {
    fn get(&self, path: &str) -> Result<Vec<u8>, String> {
        let out = Command::new("gh")
            .args([
                "api",
                "-X",
                "GET",
                "-H",
                "Accept: application/vnd.github+json",
                path,
            ])
            .output()
            .map_err(|e| format!("could not run gh: {e}"))?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
        }
        Ok(out.stdout)
    }
}
