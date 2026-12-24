# Git import and exact reconstruction, v1

Implementation contract for Mill Board #897. It builds on the
[canonical change contract](canonical-change-v1.md) and does not amend an approved
architectural decision.

## Authority and boundaries

Git stays the source authority. The [Change Model Specification v1.0](converge_continuum_change_model_spec_v1_0.docx)
says to "use Git objects/trees and adapters for reconstruction; do not build a
replacement storage engine", and that a change may be an exact base tree and
result tree "with a derived patch for review". The roadmap M1 asks for Git-backed
source objects and exact change reconstruction.

`continuum-git` therefore only reads. It runs `git rev-parse` and one long-lived
`git cat-file --batch-command`; it never updates a ref and never writes an object.
Result trees are recomputed in memory and compared by ID. Tests snapshot every ref
and every stored object before and after an import and require them unchanged.

## Layout

| Module | Role | I/O |
| --- | --- | --- |
| `tree` | Parse and serialize Git tree objects exactly | none |
| `commit` | Parse commit headers (tree, parents, author, committer) | none |
| `reconstruct` | Tree diff, exact reconstruction and result verification | via port |
| `import` | Commit to `WorkingChange` plus `SourceRecord` | via port |
| `cli` | `GitCli`, the read-only `ObjectReader` adapter over `git` | process |

`ObjectReader` is the port: object format, `read` (kind and bytes) and `kind`.
Every read goes through `read_verified`, which checks the expected kind and that
the bytes hash to the requested ID (`<kind> <len>\0<bytes>`, SHA-1 or SHA-256), so
corruption fails closed. `GitCli` also sets `GIT_NO_REPLACE_OBJECTS=1` so a
replace ref cannot substitute bytes, and `GIT_NO_LAZY_FETCH=1`. Because a
partial clone can fetch missing objects on read and write packs, and older Git
ignores that variable, `GitCli::open` refuses any repository configured with
`extensions.partialClone` or a `remote.*.promisor`. Import never reads blob contents: blobs are
pinned by ID, and the adapter only checks that a new non-gitlink object exists
and is a blob. Gitlinks name commits in another repository and are not checked.
`read_file(reader, tree, path)` is the one content read: the verified bytes of a
regular or executable file in a tree, or `None` for anything else at that path.

## Import

`import_commit(reader, repository_key, commit, work_items)`:

1. Reads and verifies the commit; its tree is the pinned **result tree**.
2. Takes the first parent as the base revision and its tree as the **base tree**.
   Root commits are rejected (`RootCommit`): schema 1 requires a base.
3. Diffs the two trees recursively into exact leaf transitions (path bytes,
   before/after mode and object). Renames are delete + add, and a file/directory
   swap is the file's transition plus every leaf under the directory, as the
   canonical contract requires. A commit whose tree equals its base is rejected
   (`NoChanges`).
4. Re-applies those transitions to the base tree and requires the recomputed tree
   to equal the result tree byte for byte (`ResultMismatch` otherwise).
5. Returns a `WorkingChange` and a `SourceRecord`.

Merge commits import as their first-parent change. Every Git parent stays in
`SourceRecord.parents`, in recorded order.

## Provenance

The identity-bound origin actor is the Git author's `Name <email>` (UTF-8 only,
otherwise `NonUtf8Ident`). The author timestamp is an observation, not identity,
so it is left out. Git carries no work-item references, so the caller supplies
them. `SourceRecord` keeps the commit ID, result tree, all parents and the raw
`author` and `committer` values with timestamps. It is not identity-bound: Git is
the authority for those facts, and later records cite them.

Change identity is content-bound, not commit-bound. Two commits that make the
same transitions from the same base by the same author share one change ID; a
GitHub merge commit and the PR head commit it merged often do. The `SourceRecord`
tells them apart.

## Reconstruction rules

`reconstruct_tree(reader, base_tree, modifications)` loads only the subtrees on
touched paths; untouched subtrees keep their stored IDs. It applies all removals
first, so a file can become a directory and the reverse. Then:

- Every `before` state must match the base exactly, mode and object
  (`BaseMismatch`).
- A new path must be free. An existing file there is `BaseMismatch`; a
  remaining directory there, or a file where a directory is needed, is
  `PathConflict`.
- Directories left empty by removals are dropped, as Git does not record them.
- Tree entries serialize in Git order (a tree sorts as `name/`) with Git's mode
  strings (`40000`, `100644`, `100755`, `120000`, `160000`).

Input order does not matter. Trees Git would not write canonically (unknown or
legacy modes such as `100664`, unsorted entries, a name used twice even when the
two entries are not adjacent, invalid names) are
rejected rather than normalized, because normalizing would change the bytes.

## Review patches

A review patch is derived output, for example `git diff <base_tree> <result_tree>`.
It is never the authority and this crate does not produce one. The pinned base
tree, transitions and result tree are the authority.

## Validation

`tests/import.rs` builds SHA-1 and SHA-256 fixture repositories with Git plumbing
only (`hash-object`, `mktree -z`, `commit-tree`), so modes, symlinks and path bytes
do not depend on the host filesystem. The scenario is a representative crate edit
plus additions, deletions, nested directory removal, binary content, CRLF, an
empty blob, executable to regular, symlink retarget, symlink to file, gitlink
update, rename as delete + add, file to directory, directory to file, case
variants, NFC and NFD forms, backslash, newline, tab, colon, a leading space and
non-UTF-8 bytes. Git's own `diff-tree -r --raw --no-renames` is the independent
oracle for the transitions. Reconstruction must reproduce the commit's tree from
reversed input, the change IDs are pinned in `tests/fixtures/*.id`, and the
repository is unchanged after import. Negative tests cover root, empty, merge,
wrong-kind, missing and wrong-format commits, base mismatches, path conflicts,
missing or non-blob objects, result mismatch, and corrupt bytes for each
commit and tree read.

The pinned IDs are regression values produced by this implementation. The
transitions inside them are checked against Git independently; the canonical
encoding itself is checked by the kernel's independent vectors.

## Limits

No Rusty Mill history is reachable from this repository's CI, so representative
shapes are synthesized. Root commits, non-UTF-8 author idents and legacy tree
modes are rejected rather than approximated. There is no change application to a
newer revision (M2), no persistence (#894) and no promotion.
