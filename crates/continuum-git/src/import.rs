//! Import one Git commit as an exact, reconstructible working change.
use crate::commit::{Commit, ident_without_time};
use crate::{Error, ObjectKind, ObjectReader, diff_trees, read_verified, verify_result_tree};
use continuum_kernel::{Annotations, GitBase, GitObjectId, Provenance, WorkingChange};

/// Source facts about the imported commit. Not identity-bound: Git remains the
/// authority for them, and they are kept so later records can cite the source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceRecord {
    pub commit: GitObjectId,
    /// The commit's own tree: the pinned, verified reconstruction result.
    pub result_tree: GitObjectId,
    /// Every Git parent in recorded order; the first is the change's base.
    pub parents: Vec<GitObjectId>,
    /// Raw `author` and `committer` header values, timestamps included.
    pub author: Vec<u8>,
    pub committer: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportedChange {
    /// Ready to `publish()`; lineage and dependencies are left for the caller.
    pub change: WorkingChange,
    pub source: SourceRecord,
}

/// Read `id` as a commit, verified against its ID, and parse its headers.
pub fn read_commit(reader: &mut dyn ObjectReader, id: &GitObjectId) -> Result<Commit, Error> {
    let bytes = read_verified(reader, id, ObjectKind::Commit)?;
    Commit::parse(reader.format(), id, &bytes)
}

/// Import `commit` against its first parent.
///
/// The transitions are derived from the two trees and then re-applied to the
/// base; import fails unless that reproduces the commit's tree exactly. Merge
/// commits import as their first-parent change; all parents stay in `source`.
/// The author `Name <email>` becomes the identity-bound origin actor; Git
/// carries no work-item references, so the caller supplies them.
pub fn import_commit(
    reader: &mut dyn ObjectReader,
    repository: &str,
    commit: &GitObjectId,
    work_items: &[String],
) -> Result<ImportedChange, Error> {
    let source = read_commit(reader, commit)?;
    let base_revision = source
        .parents
        .first()
        .ok_or_else(|| Error::RootCommit(commit.clone()))?
        .clone();
    let base_tree = read_commit(reader, &base_revision)?.tree;
    let modifications = diff_trees(reader, &base_tree, &source.tree)?;
    if modifications.is_empty() {
        return Err(Error::NoChanges(commit.clone()));
    }
    verify_result_tree(reader, &base_tree, &modifications, &source.tree)?;
    let actor = ident_without_time(&source.author)
        .and_then(|ident| String::from_utf8(ident.to_vec()).ok())
        .ok_or_else(|| Error::NonUtf8Ident(commit.clone()))?;
    let change = WorkingChange {
        base: GitBase {
            repository: repository.to_owned(),
            revision: base_revision,
            tree: base_tree,
        },
        modifications,
        parents: Vec::new(),
        dependencies: Vec::new(),
        provenance: Provenance {
            actor,
            work_items: work_items.to_vec(),
        },
        annotations: Annotations::default(),
    };
    Ok(ImportedChange {
        change,
        source: SourceRecord {
            commit: commit.clone(),
            result_tree: source.tree,
            parents: source.parents,
            author: source.author,
            committer: source.committer,
        },
    })
}
