# Guarded worktree candidate, schema 1

Implementation contract for Mill Board #908. It applies the specification's
resolution pipeline steps 13–16: pin a target authoritative revision, attempt
exact application, and create a candidate tree for validation. It also records
the candidate fields the validation-evidence section asks for (candidate tree
digest, change closure, base revision). It does not promote, and it does not
amend an approved decision.

## Scope

`continuum-worktree` turns a resolved `Closure` ([dependency-closure-v1.md](dependency-closure-v1.md))
into a candidate in a disposable Git worktree. Out of scope:
- promotion and conditional ref updates (#910),
- the application-attempt record with its identity, retry policy and outcome (#906),
- persistence in the event journal (#985),
- running validation, which is M4.

## Operation

`prepare(repo, scratch, closure)` returns a `CandidateWorktree` or an `Error`.
Both paths are made absolute against the caller's current directory first,
because every `git` command runs with `-C <repo>`: a relative scratch path
would otherwise land inside the repository's work tree.

1. **Pin.** The base is the closure target's revision, read through `GitCli`
   ([git-import-v1.md](git-import-v1.md)) after its partial-clone refusal and
   ambient-environment clearing. The repository's object format must match.
2. **Plan in memory.** Each member, in closure order, is applied with
   `reconstruct_tree` to the tree the previous member produced. Every `before`
   state must match that tree exactly, and every new path must be free. A change
   therefore applies to a newer mainline only where the paths it touches are
   unchanged there; nothing is merged or guessed. Planning reads only: the
   trees an earlier member produced may exist nowhere in Git, so
   `reconstruct_tree_objects` returns their bytes and later members read them
   from an in-memory overlay in front of the repository.
3. **Isolate.** Only once the whole closure applies, Git registers a new worktree:
   `git worktree add --detach --no-checkout <scratch>/candidate-<tree>-<pid>-<n> <base>`.
   It is detached, so no branch is created or moved, and Git refuses an existing,
   non-empty directory.
4. **Materialize and verify.** The worktree's own index is set to the base tree
   plus the planned entries (`read-tree`, `update-index -z --index-info`, with
   removals first). `write-tree` must equal the planned tree, otherwise the
   result is `TreeMismatch`. Then `checkout-index --all` writes the files with
   `core.autocrlf=false`. On any failure after step 3, the worktree is removed
   before the error returns.

`Candidate` is the immutable record:
- the repository key,
- `base_revision` and `base_tree`,
- the closure ID,
- `applied`, the member change IDs in application order,
- the candidate `tree`,
- the `git --version` used.

The same closure on the same repository always yields an equal `Candidate`; only
the worktree path differs.

`CandidateWorktree::remove` unregisters the worktree and deletes its directory
(`git worktree remove --force`). Drop does the same as a fallback, but it cannot
report a failure.

`git worktree add` and `remove` read every registered worktree's administrative
files without locking, so one can fail on another's half-written or half-deleted
registration (`failed to read .git/worktrees/<other>/commondir`). Both therefore
run under an exclusive OS file lock on `<git-common-dir>/continuum-worktree.lock`:
candidates of one repository can be prepared and removed concurrently, from any
thread or process using this crate. Only these two commands hold it; planning and
materializing still run in parallel.

`check_expected_base(repo, reference, candidate)` resolves a ref such as
`refs/heads/main` and returns `Current` or `Moved { actual }`. It is the
precondition a promotion must re-check atomically. It is not the promotion, and
it writes nothing.

## What is and is not written

The adapter writes only:
- the worktree's administrative files under `<git-dir>/worktrees/<name>/`, including its own detached `HEAD` and index,
- the empty lock file `<git-common-dir>/continuum-worktree.lock`, which is never deleted,
- tree objects that `write-tree` creates,
- the files in the worktree.

`plan_candidate(repo, closure)` runs steps 1 and 2 only and returns the same
`Candidate` without a worktree. It writes nothing, not even tree objects.

It writes no ref: `for-each-ref`, the main `HEAD`, the main index and the work
tree status are unchanged, and the tests assert this. The new tree objects are
unreferenced, so ordinary `git gc` reclaims them once the worktree is gone.

## Failures

| Error | Meaning |
| --- | --- |
| `FormatMismatch` | Repository object format differs from the closure target |
| `Conflict { change, path, kind }` | `BaseMismatch` (a `before` state differs) or `PathConflict` (file versus directory) |
| `MissingObject { change, object }` | A member names a blob the repository does not hold |
| `Apply { change, source }` | Any other failure applying a member (wrong kind, corruption) |
| `Read(..)` | Reading the repository failed |
| `Command { args, stderr }` | A `git` process failed, for example a scratch directory that cannot be created |
| `TreeMismatch` | Git's tree for the worktree index differs from the planned tree |
| `Io(..)` | Spawning or talking to `git` failed |

No worktree exists after `FormatMismatch`, `Conflict`, `MissingObject`, `Apply`
or a failed `worktree add`. A missing required dependency never reaches the
adapter: `continuum-closure` refuses to resolve it (`MissingRequired`).

## Limits

- Files follow the candidate tree's own `.gitattributes` on checkout, filters
  included, as a normal checkout would. Line-ending conversion from the user's
  config (`core.autocrlf`) is off. The authoritative candidate is the tree ID,
  not the files.
- On Windows, Git's default `core.symlinks=false` and `core.fileMode=false` apply
  to the files: symlinks are written as plain files and modes are not set. The
  tree, and therefore the `Candidate`, is the same on every platform.
- If a process dies before `remove`, its registration is left behind. Once the
  directory is gone, `git worktree prune` clears it.
- The lock only excludes this crate. A `git worktree add` or `remove` run by
  anything else at the same moment can still make a call fail with `Command`.
- The calling process holds the lock, not its `git` child. If the caller dies
  mid-command, the lock is released while that child may still be changing the
  registrations, so a crash can still expose another caller to the race. This
  is not tested.
- Application is exact, path-level application. Textual merging of a path that
  both the change and the newer mainline touched is not attempted; it is a
  `Conflict`.
