//! Fixture repositories built with Git plumbing only, so exact modes, symlinks
//! and path bytes do not depend on the host filesystem.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

/// Repository-scoped variables an enclosing hook, worktree or `git -c` caller
/// may export; cleared so fixture writes land only in the fixture's own
/// directory, with only the fixture's config. Keep in step with `AMBIENT_ENV`
/// in `src/cli.rs`.
const AMBIENT_ENV: [&str; 15] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_PREFIX",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_INDEX_FILE",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_GRAFT_FILE",
    "GIT_SHALLOW_FILE",
    "GIT_REPLACE_REF_BASE",
    "GIT_NAMESPACE",
];

pub struct Repo {
    pub dir: PathBuf,
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// One leaf for [`Repo::tree`]: mode, object hex and raw path bytes.
pub struct Leaf {
    pub mode: &'static str,
    pub object: String,
    pub path: Vec<u8>,
}

impl Repo {
    pub fn new(format: &str) -> Self {
        let name = format!(
            "continuum-git-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        );
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        let repo = Self { dir };
        let format = format!("--object-format={format}");
        repo.git(&["init", "--quiet", "--bare", &format, "."], b"");
        repo
    }

    pub fn path(&self) -> &Path {
        &self.dir
    }

    pub fn git(&self, args: &[&str], input: &[u8]) -> String {
        let stdout = self.git_bytes(args, input);
        String::from_utf8(stdout)
            .expect("utf-8")
            .trim_end()
            .to_owned()
    }

    pub fn git_bytes(&self, args: &[&str], input: &[u8]) -> Vec<u8> {
        std::fs::create_dir_all(&self.dir).expect("fixture dir");
        let mut command = Command::new("git");
        for name in AMBIENT_ENV {
            command.env_remove(name);
        }
        let mut child = command
            .current_dir(&self.dir)
            .args(["-c", "commit.gpgSign=false"])
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", self.dir.join("no-global-config"))
            .env("GIT_AUTHOR_NAME", "Ada Agent")
            .env("GIT_AUTHOR_EMAIL", "ada@example.invalid")
            .env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .env("GIT_COMMITTER_NAME", "Cy Committer")
            .env("GIT_COMMITTER_EMAIL", "cy@example.invalid")
            .env("GIT_COMMITTER_DATE", "1700000100 +0100")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn git");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(input)
            .expect("write stdin");
        let output = child.wait_with_output().expect("git output");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    pub fn blob(&self, bytes: &[u8]) -> String {
        self.git(&["hash-object", "-w", "--no-filters", "--stdin"], bytes)
    }

    /// Write nested trees for `leaves` with `mktree -z` and return the root.
    pub fn tree(&self, leaves: &[Leaf]) -> String {
        let mut own = Vec::new();
        let mut children: BTreeMap<Vec<u8>, Vec<Leaf>> = BTreeMap::new();
        for leaf in leaves {
            match leaf.path.iter().position(|b| *b == b'/') {
                None => own.push((leaf.mode, leaf.object.clone(), leaf.path.clone())),
                Some(slash) => children
                    .entry(leaf.path[..slash].to_vec())
                    .or_default()
                    .push(Leaf {
                        mode: leaf.mode,
                        object: leaf.object.clone(),
                        path: leaf.path[slash + 1..].to_vec(),
                    }),
            }
        }
        for (name, leaves) in children {
            own.push(("040000", self.tree(&leaves), name));
        }
        let mut input = Vec::new();
        for (mode, object, name) in own {
            let kind = match mode {
                "040000" => "tree",
                "160000" => "commit",
                _ => "blob",
            };
            input.extend_from_slice(format!("{mode} {kind} {object}\t").as_bytes());
            input.extend_from_slice(&name);
            input.push(0);
        }
        self.git(&["mktree", "-z"], &input)
    }

    pub fn commit(&self, tree: &str, parents: &[&str], message: &str) -> String {
        let mut args = vec!["commit-tree", tree, "-m", message];
        for parent in parents {
            args.extend(["-p", parent]);
        }
        self.git(&args, b"")
    }

    /// Refs and every stored object, to prove a run changed neither.
    pub fn snapshot(&self) -> (String, String) {
        (
            self.git(&["for-each-ref"], b""),
            self.git(&["cat-file", "--batch-all-objects", "--batch-check"], b""),
        )
    }
}

pub fn leaf(mode: &'static str, object: &str, path: &[u8]) -> Leaf {
    Leaf {
        mode,
        object: object.to_owned(),
        path: path.to_vec(),
    }
}
