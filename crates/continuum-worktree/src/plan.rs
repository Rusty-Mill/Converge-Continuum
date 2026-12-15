//! Pure candidate planning over the read-only object port: no process, no writes.
use crate::Error;
use continuum_git::{ObjectReader, reconstruct_tree};
use continuum_kernel::{FileState, GitObjectId, GitPath, PublishedChange};
use std::collections::BTreeMap;

/// The exact candidate a closure produces on a target tree.
#[derive(Debug)]
pub(crate) struct Plan {
    /// Candidate tree ID, computed in memory.
    pub(crate) tree: GitObjectId,
    /// Final state of every touched path: `None` removes it.
    pub(crate) entries: BTreeMap<GitPath, Option<FileState>>,
}

/// Apply each member, in closure order, to the tree the previous one produced.
///
/// Every member's `before` states must match that tree exactly, so a change
/// applies to a newer mainline only where the paths it touches are unchanged.
pub(crate) fn plan(
    reader: &mut dyn ObjectReader,
    target_tree: &GitObjectId,
    members: &[PublishedChange],
) -> Result<Plan, Error> {
    let mut tree = target_tree.clone();
    let mut entries = BTreeMap::new();
    for member in members {
        let modifications = member.manifest().modifications();
        tree = reconstruct_tree(reader, &tree, modifications)
            .map_err(|source| Error::apply(member.id(), source))?;
        for modification in modifications {
            entries.insert(modification.path.clone(), modification.after.clone());
        }
    }
    Ok(Plan { tree, entries })
}
