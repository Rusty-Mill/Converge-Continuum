//! Exact tree diff and reconstruction over the read-only object port.
//!
//! Reconstruction recomputes every touched tree object in memory and hashes it;
//! untouched subtrees keep their original IDs. Nothing is written to Git.
use crate::tree::{self, Entry, EntryKind};
use crate::{Error, ObjectFormat, ObjectKind, ObjectReader, read_verified};
use continuum_kernel::{FileMode, FileState, GitObjectId, GitPath, Modification};
use std::collections::BTreeMap;

fn read_tree(reader: &mut dyn ObjectReader, id: &GitObjectId) -> Result<Vec<Entry>, Error> {
    let bytes = read_verified(reader, id, ObjectKind::Tree)?;
    tree::parse(reader.format(), id, &bytes)
}

/// Bytes of the regular (or executable) file at `path` under `tree`, or `None`
/// when no file is there: absent, a directory, a symlink or a gitlink.
pub fn read_file(
    reader: &mut dyn ObjectReader,
    tree: &GitObjectId,
    path: &GitPath,
) -> Result<Option<Vec<u8>>, Error> {
    let (dirs, name) = components(path);
    let mut tree = tree.clone();
    for dir in dirs {
        match child(reader, &tree, dir)? {
            Some(EntryKind::Tree(id)) => tree = id,
            _ => return Ok(None),
        }
    }
    match child(reader, &tree, name)? {
        Some(EntryKind::Leaf(FileState {
            mode: FileMode::Regular | FileMode::Executable,
            object,
        })) => read_verified(reader, &object, ObjectKind::Blob).map(Some),
        _ => Ok(None),
    }
}

fn child(
    reader: &mut dyn ObjectReader,
    tree: &GitObjectId,
    name: &[u8],
) -> Result<Option<EntryKind>, Error> {
    let entries = read_tree(reader, tree)?;
    Ok(entries.into_iter().find(|e| e.name == name).map(|e| e.kind))
}

fn join(prefix: &[u8], name: &[u8]) -> Vec<u8> {
    if prefix.is_empty() {
        return name.to_vec();
    }
    [prefix, b"/", name].concat()
}

fn push(
    out: &mut Vec<Modification>,
    path: &[u8],
    before: Option<FileState>,
    after: Option<FileState>,
) -> Result<(), Error> {
    out.push(Modification {
        path: GitPath::new(path)?,
        before,
        after,
    });
    Ok(())
}

/// Exact leaf transitions from `base` to `result`. Renames appear as delete +
/// add; a file/directory swap appears as the file's transition plus every leaf
/// under the directory. Output order is unspecified; publication sorts it.
pub fn diff_trees(
    reader: &mut dyn ObjectReader,
    base: &GitObjectId,
    result: &GitObjectId,
) -> Result<Vec<Modification>, Error> {
    let mut out = Vec::new();
    diff(reader, b"", Some(base), Some(result), &mut out)?;
    Ok(out)
}

fn diff(
    reader: &mut dyn ObjectReader,
    prefix: &[u8],
    before: Option<&GitObjectId>,
    after: Option<&GitObjectId>,
    out: &mut Vec<Modification>,
) -> Result<(), Error> {
    if before == after {
        return Ok(());
    }
    let mut pairs: BTreeMap<Vec<u8>, (Option<EntryKind>, Option<EntryKind>)> = BTreeMap::new();
    if let Some(id) = before {
        for entry in read_tree(reader, id)? {
            pairs.entry(entry.name).or_default().0 = Some(entry.kind);
        }
    }
    if let Some(id) = after {
        for entry in read_tree(reader, id)? {
            pairs.entry(entry.name).or_default().1 = Some(entry.kind);
        }
    }
    for (name, pair) in pairs {
        let path = join(prefix, &name);
        let (old_leaf, old_tree) = split(pair.0);
        let (new_leaf, new_tree) = split(pair.1);
        if old_leaf != new_leaf {
            push(out, &path, old_leaf, new_leaf)?;
        }
        diff(reader, &path, old_tree.as_ref(), new_tree.as_ref(), out)?;
    }
    Ok(())
}

fn split(kind: Option<EntryKind>) -> (Option<FileState>, Option<GitObjectId>) {
    match kind {
        None => (None, None),
        Some(EntryKind::Leaf(state)) => (Some(state), None),
        Some(EntryKind::Tree(id)) => (None, Some(id)),
    }
}

#[derive(Default)]
struct Dir {
    entries: BTreeMap<Vec<u8>, Child>,
}

enum Child {
    Leaf(FileState),
    /// An untouched subtree, kept by ID and never re-serialized.
    Stored(GitObjectId),
    Loaded(Dir),
}

fn load(reader: &mut dyn ObjectReader, id: &GitObjectId) -> Result<Dir, Error> {
    let mut dir = Dir::default();
    for entry in read_tree(reader, id)? {
        let child = match entry.kind {
            EntryKind::Leaf(state) => Child::Leaf(state),
            EntryKind::Tree(id) => Child::Stored(id),
        };
        dir.entries.insert(entry.name, child);
    }
    Ok(dir)
}

/// Split a validated path into its parent components and final name.
fn components(path: &GitPath) -> (Vec<&[u8]>, &[u8]) {
    let mut parts: Vec<&[u8]> = path.as_bytes().split(|b| *b == b'/').collect();
    let name = parts.pop().unwrap_or_default();
    (parts, name)
}

/// Walk to the directory holding `path`, loading stored subtrees on the way.
/// With `create`, missing directories are added; a file in the way conflicts.
fn parent_dir<'a>(
    reader: &mut dyn ObjectReader,
    root: &'a mut Dir,
    path: &GitPath,
    create: bool,
) -> Result<Option<&'a mut Dir>, Error> {
    let (parents, _) = components(path);
    let mut dir = root;
    for component in parents {
        if !dir.entries.contains_key(component) {
            if !create {
                return Ok(None);
            }
            dir.entries
                .insert(component.to_vec(), Child::Loaded(Dir::default()));
        }
        let Some(child) = dir.entries.get_mut(component) else {
            return Ok(None);
        };
        if let Child::Stored(id) = child {
            let id = id.clone();
            *child = Child::Loaded(load(reader, &id)?);
        }
        dir = match child {
            Child::Loaded(next) => next,
            Child::Leaf(_) if create => return Err(Error::PathConflict(path.clone())),
            Child::Leaf(_) | Child::Stored(_) => return Ok(None),
        };
    }
    Ok(Some(dir))
}

fn remove(
    reader: &mut dyn ObjectReader,
    root: &mut Dir,
    path: &GitPath,
    expected: &FileState,
) -> Result<(), Error> {
    let mismatch = || Error::BaseMismatch(path.clone());
    let dir = parent_dir(reader, root, path, false)?.ok_or_else(mismatch)?;
    let (_, name) = components(path);
    match dir.entries.get(name) {
        Some(Child::Leaf(state)) if state == expected => {
            dir.entries.remove(name);
            Ok(())
        }
        _ => Err(mismatch()),
    }
}

fn insert(
    reader: &mut dyn ObjectReader,
    root: &mut Dir,
    path: &GitPath,
    state: &FileState,
) -> Result<(), Error> {
    if state.mode != FileMode::Gitlink {
        // Gitlinks name commits in another repository; everything else must be a local blob.
        let kind = reader
            .kind(&state.object)?
            .ok_or_else(|| Error::MissingObject(state.object.clone()))?;
        if kind != ObjectKind::Blob {
            return Err(Error::WrongKind {
                object: state.object.clone(),
                expected: ObjectKind::Blob,
                actual: kind,
            });
        }
    }
    let dir =
        parent_dir(reader, root, path, true)?.ok_or_else(|| Error::PathConflict(path.clone()))?;
    let (_, name) = components(path);
    match dir.entries.get(name) {
        None => {
            dir.entries
                .insert(name.to_vec(), Child::Leaf(state.clone()));
            Ok(())
        }
        Some(Child::Leaf(_)) => Err(Error::BaseMismatch(path.clone())),
        Some(_) => Err(Error::PathConflict(path.clone())),
    }
}

/// Drop directories left empty by deletions; Git trees do not record them.
fn prune(dir: &mut Dir) {
    dir.entries.retain(|_, child| match child {
        Child::Loaded(sub) => {
            prune(sub);
            !sub.entries.is_empty()
        }
        _ => true,
    });
}

/// Hash `dir` bottom-up, recording every recomputed tree's bytes in `out`.
fn write(format: ObjectFormat, dir: &Dir, out: &mut BTreeMap<GitObjectId, Vec<u8>>) -> GitObjectId {
    let mut entries: Vec<Entry> = dir
        .entries
        .iter()
        .map(|(name, child)| Entry {
            name: name.clone(),
            kind: match child {
                Child::Leaf(state) => EntryKind::Leaf(state.clone()),
                Child::Stored(id) => EntryKind::Tree(id.clone()),
                Child::Loaded(sub) => EntryKind::Tree(write(format, sub, out)),
            },
        })
        .collect();
    let bytes = tree::serialize(&mut entries);
    let id = format.object_id(ObjectKind::Tree, &bytes);
    out.insert(id.clone(), bytes);
    id
}

/// Apply exact transitions to `base` and return the resulting tree ID.
///
/// Every `before` state must match the base exactly and every new path must be
/// free, so a change never silently applies to a tree it was not defined on.
pub fn reconstruct_tree(
    reader: &mut dyn ObjectReader,
    base: &GitObjectId,
    modifications: &[Modification],
) -> Result<GitObjectId, Error> {
    reconstruct_tree_objects(reader, base, modifications).map(|(id, _)| id)
}

/// Like [`reconstruct_tree`], but also return the bytes of every tree object it
/// recomputed, keyed by ID. A caller applying transitions in sequence serves
/// these from memory so the next step can read a tree Git has never stored.
pub fn reconstruct_tree_objects(
    reader: &mut dyn ObjectReader,
    base: &GitObjectId,
    modifications: &[Modification],
) -> Result<(GitObjectId, BTreeMap<GitObjectId, Vec<u8>>), Error> {
    let format = reader.format();
    format.check(base)?;
    for state in modifications
        .iter()
        .flat_map(|m| [&m.before, &m.after])
        .flatten()
    {
        format.check(&state.object)?;
    }
    let mut root = load(reader, base)?;
    // Removals first, so a file may become a directory and vice versa.
    for modification in modifications {
        if let Some(before) = &modification.before {
            remove(reader, &mut root, &modification.path, before)?;
        }
    }
    prune(&mut root);
    for modification in modifications {
        if let Some(after) = &modification.after {
            insert(reader, &mut root, &modification.path, after)?;
        }
    }
    let mut objects = BTreeMap::new();
    let id = write(format, &root, &mut objects);
    Ok((id, objects))
}

/// Prove that `modifications` turn `base` into exactly the pinned `expected` tree.
pub fn verify_result_tree(
    reader: &mut dyn ObjectReader,
    base: &GitObjectId,
    modifications: &[Modification],
    expected: &GitObjectId,
) -> Result<(), Error> {
    let actual = reconstruct_tree(reader, base, modifications)?;
    if &actual != expected {
        return Err(Error::ResultMismatch {
            expected: expected.clone(),
            actual,
        });
    }
    Ok(())
}
