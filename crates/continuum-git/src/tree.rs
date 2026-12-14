//! Exact Git tree object parsing and serialization. Pure: no I/O.
use crate::{Error, ObjectFormat};
use continuum_kernel::{FileMode, FileState, GitObjectId};
use std::cmp::Ordering;
use std::collections::BTreeSet;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EntryKind {
    Tree(GitObjectId),
    Leaf(FileState),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub name: Vec<u8>,
    pub kind: EntryKind,
}

impl Entry {
    fn is_tree(&self) -> bool {
        matches!(self.kind, EntryKind::Tree(_))
    }
}

fn mode_bytes(kind: &EntryKind) -> &'static [u8] {
    match kind {
        EntryKind::Tree(_) => b"40000",
        EntryKind::Leaf(state) => match state.mode {
            FileMode::Regular => b"100644",
            FileMode::Executable => b"100755",
            FileMode::Symlink => b"120000",
            FileMode::Gitlink => b"160000",
        },
    }
}

fn entry_kind(mode: &[u8], object: GitObjectId) -> Result<EntryKind, Error> {
    let mode = match mode {
        b"40000" => return Ok(EntryKind::Tree(object)),
        b"100644" => FileMode::Regular,
        b"100755" => FileMode::Executable,
        b"120000" => FileMode::Symlink,
        b"160000" => FileMode::Gitlink,
        other => return Err(Error::UnsupportedMode(other.to_vec())),
    };
    Ok(EntryKind::Leaf(FileState { mode, object }))
}

/// Git's tree order: names compare as bytes, with trees treated as `name/`.
pub(crate) fn git_order(a: &Entry, b: &Entry) -> Ordering {
    let suffix = |e: &Entry| if e.is_tree() { Some(b'/') } else { None };
    a.name
        .iter()
        .copied()
        .chain(suffix(a))
        .cmp(b.name.iter().copied().chain(suffix(b)))
}

fn valid_name(name: &[u8]) -> bool {
    !name.is_empty() && name != b"." && name != b".." && !name.contains(&b'/')
}

/// Parse a tree, rejecting anything Git would not write canonically: unknown
/// modes, invalid names, duplicates and entries out of Git order.
pub(crate) fn parse(
    format: ObjectFormat,
    id: &GitObjectId,
    bytes: &[u8],
) -> Result<Vec<Entry>, Error> {
    let malformed = || Error::MalformedTree(id.clone());
    let mut entries: Vec<Entry> = Vec::new();
    // Git order alone can admit a file `a` and a tree `a` apart (`a`, `a.b`, `a/`).
    let mut names: BTreeSet<Vec<u8>> = BTreeSet::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        let space = rest.iter().position(|b| *b == b' ').ok_or_else(malformed)?;
        let (mode, after_mode) = (&rest[..space], &rest[space + 1..]);
        let nul = after_mode
            .iter()
            .position(|b| *b == 0)
            .ok_or_else(malformed)?;
        let (name, after_name) = (&after_mode[..nul], &after_mode[nul + 1..]);
        if !valid_name(name) || after_name.len() < format.id_len() {
            return Err(malformed());
        }
        let (raw, tail) = after_name.split_at(format.id_len());
        let object = format.id_from_bytes(raw).ok_or_else(malformed)?;
        let entry = Entry {
            name: name.to_vec(),
            kind: entry_kind(mode, object)?,
        };
        let out_of_order = entries
            .last()
            .is_some_and(|previous| git_order(previous, &entry) != Ordering::Less);
        if out_of_order || !names.insert(entry.name.clone()) {
            return Err(malformed());
        }
        entries.push(entry);
        rest = tail;
    }
    Ok(entries)
}

/// Serialize entries in Git order. Callers guarantee unique names.
pub(crate) fn serialize(entries: &mut [Entry]) -> Vec<u8> {
    entries.sort_by(git_order);
    let mut bytes = Vec::new();
    for entry in entries.iter() {
        bytes.extend_from_slice(mode_bytes(&entry.kind));
        bytes.push(b' ');
        bytes.extend_from_slice(&entry.name);
        bytes.push(0);
        let object = match &entry.kind {
            EntryKind::Tree(id) => id,
            EntryKind::Leaf(state) => &state.object,
        };
        bytes.extend_from_slice(object.as_bytes());
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ObjectKind;

    fn id(byte: u8) -> GitObjectId {
        GitObjectId::Sha1([byte; 20])
    }
    fn leaf(name: &[u8]) -> Entry {
        Entry {
            name: name.to_vec(),
            kind: EntryKind::Leaf(FileState {
                mode: FileMode::Regular,
                object: id(1),
            }),
        }
    }
    fn tree(name: &[u8]) -> Entry {
        Entry {
            name: name.to_vec(),
            kind: EntryKind::Tree(id(2)),
        }
    }

    #[test]
    fn trees_sort_as_if_slash_terminated() {
        // Git order: "a.b" < "a/" (tree) < "a0"; a plain file "a" would sort first.
        let mut entries = vec![leaf(b"a0"), tree(b"a"), leaf(b"a.b")];
        let bytes = serialize(&mut entries);
        let names: Vec<_> = entries.iter().map(|e| e.name.clone()).collect();
        assert_eq!(names, [b"a.b".to_vec(), b"a".to_vec(), b"a0".to_vec()]);
        let tree_id = ObjectFormat::Sha1.object_id(ObjectKind::Tree, &bytes);
        assert_eq!(
            parse(ObjectFormat::Sha1, &tree_id, &bytes).ok(),
            Some(entries)
        );
    }

    #[test]
    fn rejects_noncanonical_trees() {
        let some = id(9);
        let mut ok = vec![leaf(b"a"), leaf(b"b")];
        let good = serialize(&mut ok);
        let mut swapped = good[good.len() / 2..].to_vec();
        swapped.extend_from_slice(&good[..good.len() / 2]);
        let mut duplicate = good[..good.len() / 2].to_vec();
        duplicate.extend_from_slice(&good[..good.len() / 2]);
        let mut split = vec![leaf(b"a"), leaf(b"a.b")];
        let mut split = serialize(&mut split);
        split.extend_from_slice(&serialize(&mut [tree(b"a")]));
        let cases: Vec<Vec<u8>> = vec![
            split,
            swapped,
            duplicate,
            good[..good.len() - 1].to_vec(),
            b"100644 \0aaaaaaaaaaaaaaaaaaaa".to_vec(),
            b"100644 a/b\0aaaaaaaaaaaaaaaaaaaa".to_vec(),
            b"100644 ..\0aaaaaaaaaaaaaaaaaaaa".to_vec(),
            b"100644 a".to_vec(),
        ];
        for case in cases {
            assert!(matches!(
                parse(ObjectFormat::Sha1, &some, &case),
                Err(Error::MalformedTree(_))
            ));
        }
        assert!(matches!(
            parse(ObjectFormat::Sha1, &some, b"100664 a\0aaaaaaaaaaaaaaaaaaaa"),
            Err(Error::UnsupportedMode(_))
        ));
    }
}
