//! Pure candidate planning over the read-only object port: no process, no writes.
use crate::Error;
use continuum_git::{ObjectFormat, ObjectKind, ObjectReader, reconstruct_tree_objects};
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
/// Intermediate trees exist only in memory and are served from `overlay`.
pub(crate) fn plan(
    reader: &mut dyn ObjectReader,
    target_tree: &GitObjectId,
    members: &[PublishedChange],
) -> Result<Plan, Error> {
    let mut overlay = Overlay {
        inner: reader,
        trees: BTreeMap::new(),
    };
    let mut tree = target_tree.clone();
    let mut entries = BTreeMap::new();
    for member in members {
        let modifications = member.manifest().modifications();
        let (next, trees) = reconstruct_tree_objects(&mut overlay, &tree, modifications)
            .map_err(|source| Error::apply(member.id(), source))?;
        overlay.trees.extend(trees);
        tree = next;
        for modification in modifications {
            entries.insert(modification.path.clone(), modification.after.clone());
        }
    }
    Ok(Plan { tree, entries })
}

/// Trees computed by earlier members, in front of the repository's objects.
struct Overlay<'a> {
    inner: &'a mut dyn ObjectReader,
    trees: BTreeMap<GitObjectId, Vec<u8>>,
}

impl ObjectReader for Overlay<'_> {
    fn format(&self) -> ObjectFormat {
        self.inner.format()
    }

    fn read(
        &mut self,
        id: &GitObjectId,
    ) -> Result<Option<(ObjectKind, Vec<u8>)>, continuum_git::Error> {
        match self.trees.get(id) {
            Some(bytes) => Ok(Some((ObjectKind::Tree, bytes.clone()))),
            None => self.inner.read(id),
        }
    }

    fn kind(&mut self, id: &GitObjectId) -> Result<Option<ObjectKind>, continuum_git::Error> {
        match self.trees.contains_key(id) {
            true => Ok(Some(ObjectKind::Tree)),
            false => self.inner.kind(id),
        }
    }
}
