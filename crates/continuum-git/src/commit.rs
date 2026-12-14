//! Git commit header parsing. Pure: no I/O.
use crate::{Error, ObjectFormat};
use continuum_kernel::GitObjectId;

/// The commit fields import needs, kept as exact bytes where Git stores bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit {
    pub tree: GitObjectId,
    /// Git parents in recorded order; the first is the import base.
    pub parents: Vec<GitObjectId>,
    /// Raw `author` header value: `Name <email> <seconds> <tz>`.
    pub author: Vec<u8>,
    /// Raw `committer` header value.
    pub committer: Vec<u8>,
}

impl Commit {
    pub(crate) fn parse(
        format: ObjectFormat,
        id: &GitObjectId,
        bytes: &[u8],
    ) -> Result<Self, Error> {
        let malformed = || Error::MalformedCommit(id.clone());
        let object = |hex: &[u8]| {
            std::str::from_utf8(hex)
                .ok()
                .and_then(|hex| GitObjectId::from_hex(format as u8, hex).ok())
                .ok_or_else(malformed)
        };
        let (mut tree, mut author, mut committer) = (None, None, None);
        let mut parents = Vec::new();
        // Headers end at the first blank line; a commit without one is malformed.
        let end = bytes
            .windows(2)
            .position(|w| w == b"\n\n")
            .ok_or_else(malformed)?;
        for line in bytes[..end].split(|b| *b == b'\n') {
            if line.starts_with(b" ") {
                continue; // Continuation of a multi-line header such as gpgsig.
            }
            let space = line.iter().position(|b| *b == b' ').ok_or_else(malformed)?;
            let (key, value) = (&line[..space], &line[space + 1..]);
            match key {
                b"tree" if tree.is_none() && parents.is_empty() => tree = Some(object(value)?),
                b"parent" if tree.is_some() && author.is_none() => parents.push(object(value)?),
                b"author" if tree.is_some() && author.is_none() => author = Some(value.to_vec()),
                b"committer" if author.is_some() && committer.is_none() => {
                    committer = Some(value.to_vec())
                }
                b"tree" | b"parent" | b"author" | b"committer" => return Err(malformed()),
                _ => {}
            }
        }
        Ok(Self {
            tree: tree.ok_or_else(malformed)?,
            parents,
            author: author.ok_or_else(malformed)?,
            committer: committer.ok_or_else(malformed)?,
        })
    }
}

/// `Name <email>` from an ident line, dropping the timestamp and zone, which are
/// observations rather than identity.
pub(crate) fn ident_without_time(ident: &[u8]) -> Option<&[u8]> {
    let close = ident.iter().rposition(|b| *b == b'>')?;
    Some(&ident[..=close])
}

#[cfg(test)]
mod tests {
    use super::*;

    const TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    const PARENT: &str = "1111111111111111111111111111111111111111";

    fn parse(text: &str) -> Result<Commit, Error> {
        let id = GitObjectId::Sha1([0; 20]);
        Commit::parse(ObjectFormat::Sha1, &id, text.as_bytes())
    }

    #[test]
    fn parses_headers_and_skips_signatures() {
        let text = format!(
            "tree {TREE}\nparent {PARENT}\nparent {TREE}\nauthor A <a@x> 1 +0000\n\
             committer C <c@x> 2 -0100\ngpgsig -----BEGIN-----\n sig\n -----END-----\n\nmsg\n"
        );
        let commit = parse(&text).ok();
        assert_eq!(commit.as_ref().map(|c| c.parents.len()), Some(2));
        assert_eq!(
            commit.as_ref().map(|c| c.author.clone()),
            Some(b"A <a@x> 1 +0000".to_vec())
        );
        assert_eq!(
            ident_without_time(b"A <a@x> 1 +0000"),
            Some(&b"A <a@x>"[..])
        );
    }

    #[test]
    fn rejects_malformed_commits() {
        let author = "author A <a@x> 1 +0000\ncommitter A <a@x> 1 +0000\n";
        for text in [
            format!("{author}\n"),
            format!("tree {TREE}\n{author}"),
            format!("tree {TREE}\ntree {TREE}\n{author}\n"),
            format!("tree {TREE}\n{author}parent {PARENT}\n\n"),
            format!("tree {}\n{author}\n", &TREE[1..]),
            format!("tree {}\n{author}\n", TREE.to_uppercase()),
            format!("tree {TREE}\nauthor A <a@x> 1 +0000\n\n"),
        ] {
            assert!(
                matches!(parse(&text), Err(Error::MalformedCommit(_))),
                "{text}"
            );
        }
    }
}
