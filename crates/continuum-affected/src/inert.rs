//! Files declared to be read by no build and no test.

use continuum_kernel::GitPath;
use std::collections::BTreeSet;

const EXTENSION: &[u8] = b".md";

/// Folders of notes that nothing builds or tests from, such as one change note
/// per pull request. Declared by the operator, never by the change under
/// validation. The default declares nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Inert {
    folders: BTreeSet<String>,
}

/// A folder that cannot be declared: not a plain repository-relative path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidFolder(pub String);

impl std::fmt::Display for InvalidFolder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "not a repository-relative folder: {:?}", self.0)
    }
}

impl std::error::Error for InvalidFolder {}

impl Inert {
    /// Declare `folders`, each relative to the repository root with `/`
    /// separators. The root itself cannot be declared.
    pub fn new<'a>(folders: impl IntoIterator<Item = &'a str>) -> Result<Self, InvalidFolder> {
        let folders = folders
            .into_iter()
            .map(|folder| {
                let plain = GitPath::new(folder.as_bytes().to_vec()).is_ok()
                    && !folder.contains('\\')
                    && folder
                        .split('/')
                        .all(|part| !matches!(part, "" | "." | ".."));
                plain
                    .then(|| folder.to_owned())
                    .ok_or_else(|| InvalidFolder(folder.to_owned()))
            })
            .collect::<Result<_, _>>()?;
        Ok(Self { folders })
    }

    /// The declared folders, sorted.
    pub fn folders(&self) -> impl Iterator<Item = &str> {
        self.folders.iter().map(String::as_str)
    }

    /// The declared folders `keep` accepts.
    pub fn filtered(&self, keep: impl Fn(&str) -> bool) -> Self {
        Self {
            folders: self
                .folders()
                .filter(|f| keep(f))
                .map(str::to_owned)
                .collect(),
        }
    }

    /// The declared folder that `path` is a Markdown file directly in.
    pub fn covering(&self, path: &GitPath) -> Option<&str> {
        let path = path.as_bytes();
        let slash = path.iter().rposition(|b| *b == b'/')?;
        self.folders()
            .find(|f| path.ends_with(EXTENSION) && f.as_bytes() == &path[..slash])
    }
}
