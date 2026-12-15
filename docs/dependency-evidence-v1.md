# Structural and file-level dependency evidence, v1

Implementation contract for Mill Board #901 (M2). It builds on
[Git import](git-import-v1.md) and does not amend an approved architectural
decision. Graph projection (#900) and validation selection (#990) are out of
scope: this crate produces evidence, and selects or runs nothing.

## Authority

Git stays the source authority and Cargo is the analyzer. Evidence is derived
and disposable: it can be recomputed from the pinned revisions at any time. Every
fact keeps the revision it is about, the analyzer (`cargo`, its `--version`
line and exact arguments) and a status:

| Status | Meaning |
| --- | --- |
| `Observed` | Stated directly by Cargo's output for that revision |
| `Inferred` | A conservative hint: containment, a workspace-wide input, a propagated impact, or an edge gated by a feature or platform |
| `Unknown` | Nothing links the fact to a package. Not proof of no effect |

## Layout

| Module | Role | I/O |
| --- | --- | --- |
| `model` | Workspace, packages, targets, declarations, edges, status | none |
| `metadata` | Parse `cargo metadata --format-version 1 --no-deps` | none |
| `attribute` | Map path transitions to members; propagate impact | none |
| `cargo` | `CargoMetadata`, the adapter over `git` and `cargo` | process |

## Observation

`CargoMetadata::observe(checkout, revision)` resolves the repository root, then
requires `HEAD` to be `revision` (`RevisionMismatch`) and `git status --porcelain
--untracked-files=all` to be empty (`DirtyCheckout`), because an untracked
`src/bin/*.rs` would change Cargo's target discovery. It runs `cargo metadata
--format-version 1 --no-deps --offline --manifest-path Cargo.toml` and checks the
checkout again afterwards (`CheckoutModified`).

`--no-deps` reads only manifests in the checkout: no registry index, no network,
no lockfile write. Declarations keep their requirement, kind, `optional`,
platform `cfg`, features and source, but registry versions are not resolved.

Metadata is `Absent` with a reason, not an error, when the revision has no root
`Cargo.toml`, Cargo rejects the manifest, or the root manifest belongs to a
workspace outside the repository. An absent snapshot makes every path at that
revision `Unknown`.

## Attribution

`attribute(base, result, modifications)` takes the exact transitions of a change
(for example from `continuum_git::import_commit`). A path's `before` state is
attributed against the base snapshot and its `after` state against the result,
so a deleted crate, an added crate and a rename (delete + add) are each seen at
the revision where the path exists. Contents are never read: binary files,
symlinks, gitlinks and non-UTF-8 paths are attributed by path bytes alone.

| Path | Class | Status | Impacts |
| --- | --- | --- | --- |
| Root `Cargo.toml`, `Cargo.lock`, `rust-toolchain[.toml]`, `.cargo/config[.toml]` | `WorkspaceInput` | Inferred | every member |
| A member's `Cargo.toml` | `Manifest` | Observed | that member |
| A `custom-build` target source | `BuildScript` | Observed | that member |
| Any other target source | `TargetRoot` | Observed | that member |
| Under a member directory | `Contained` | Inferred | that member |
| Outside every member | `Unowned` | Unknown | none |
| Revision without metadata | `NoMetadata` | Unknown | none |

The owner is the member with the longest directory containing the path, so a
nested member claims its own files and a root package claims the rest. A
`Contained` file may not be compiled at all; containment over-approximates.

## Reverse dependencies

Member-to-member edges come from path declarations whose directory is a member.
An unconditional declaration is an `Observed` edge; an optional or
platform-gated one is `Inferred`. Several declarations of one kind between the
same pair keep the strongest status.

Impact propagates from directly affected members to their dependents. Normal and
build edges propagate transitively. A dev edge reaches the dependent's tests and
examples only, so it does not propagate further. A propagated impact is always
`Inferred` and names the dependency, edge kind and edge status. Each impact lists
every reason found, and its status is the strongest of them.

Output is sorted (paths by side then bytes, impacts by side then package) and
does not depend on input order.

## Validation

`tests/attribute.rs` parses real `cargo metadata` output for this repository at
66575ba and checks members, targets and edges, kernel edits reaching every
reverse dependency, dev edges stopping, workspace inputs, renames, path-only
handling of binary, symlink, gitlink and non-UTF-8 paths, absent metadata, nested
and root packages, gated edges, determinism and malformed input. False-positive
tests require docs, the README and the baseline CLI's fixtures to impact nothing
beyond their owner.

`tests/cargo.rs` builds a Rusty Mill-shaped workspace (glob members, build
script, feature-gated optional dependency, `cfg(windows)` dependency, dev-only
test kit) in a real Git repository, imports a commit with `continuum-git`, runs
the real `cargo` at both revisions and traces every changed path. It also covers
a wrong revision, untracked and modified files, a missing and a broken manifest,
and requires the checkout unchanged with no lockfile written.

## Limits

No Rusty Mill history is reachable from CI, so the sample is synthesized. The
workspace must be at the repository root. Registry versions from `Cargo.lock`,
`include`/`exclude`, `#[path]` modules, `include_str!` and other reads outside a
member directory are not analyzed: a lockfile change is a workspace-wide hint,
and a file outside every member is `Unknown`. Evidence is not yet emitted into
the #900 graph; a later adapter maps it to graph observations.
