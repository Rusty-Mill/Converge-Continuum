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
requires `HEAD` to be `revision` (`RevisionMismatch`) and the work tree to hold
exactly `HEAD` (`DirtyCheckout`): `git status --porcelain --untracked-files=all`
is empty, no ignored file exists except a top-level `target/`, and no index entry
is marked assume-unchanged or skip-worktree (which hide edits and sparse paths
from `git status`). An untracked or ignored `src/bin/*.rs` would change Cargo's
target discovery. It runs `cargo metadata --format-version 1 --no-deps --offline
--manifest-path Cargo.toml` and checks both `HEAD` and cleanliness again
afterwards (`CheckoutModified`), since a switch to another clean commit while
Cargo ran would otherwise pass.

Git runs with `GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE` and the other
repository-redirecting variables removed. Cargo runs with every inherited
`CARGO_*` variable except `CARGO_HOME` removed, and with `RUSTUP_TOOLCHAIN`,
`RUSTC`, `RUSTC_WRAPPER`, `RUSTC_WORKSPACE_WRAPPER` and `RUSTFLAGS` removed.

`--no-deps` reads only manifests in the checkout: no registry index, no network,
no lockfile write. Declarations keep their requirement, kind, `optional`,
platform `cfg`, features and source, but registry versions are not resolved.

Metadata is `Absent` with a reason, not an error, when the revision has no root
`Cargo.toml`, Cargo rejects the manifest, or the root manifest belongs to a
workspace outside the repository. When Cargo ran, the absent snapshot keeps the
analyzer, because a rejection can come from the analyzer (an older Cargo and a
newer edition). An absent snapshot makes every path at that revision `Unknown`.

Cargo reports target paths unnormalized (`a/../shared/tool.rs`); they are
normalized lexically, and a path that leaves the repository matches nothing.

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
| A `custom-build` target source, wherever it is | `BuildScript` | Observed | that member |
| Any other target source, wherever it is | `TargetRoot` | Observed | that member |
| Under a non-member path dependency (excluded or vendored) | `PathDependency` | Inferred | every member declaring it |
| Under a member directory | `Contained` | Inferred | that member |
| Outside every member | `Unowned` | Unknown | none |
| Revision without metadata | `NoMetadata` | Unknown | none |

A path gets one entry per member it belongs to. Every member with a target
whose source is exactly the path claims it, since Cargo names it even outside
the member's directory and two members may share one source; the directory
owner is added when it is not among them. Otherwise the owner is the longest
containing directory, member or non-member path dependency, so a nested member
claims its own files and a root package claims the rest. A `Contained` file may
not be compiled at all; containment over-approximates. Test, bench and example
targets are not told apart from library code, so their edits propagate like
library edits: a deliberate over-approximation.

An `Unknown` path is not proof of no effect. `Evidence::has_unknown` reports
one, and a consumer must then treat the change as possibly affecting anything.

## Reverse dependencies

Member-to-member edges come from path declarations whose directory is a member.
An unconditional declaration is an `Observed` edge; an optional or
platform-gated one is `Inferred`. A registry or Git declaration with a member's
name is an `Inferred` edge, because `[patch]` or `[replace]` may redirect it to
the member and `--no-deps` does not report that. Several declarations of one kind between the
same pair keep the strongest status.

Impact propagates from directly affected members to their dependents. Normal and
build edges propagate transitively. A dev edge reaches the dependent's tests and
examples only, so it does not propagate further. A propagated impact is always
`Inferred` and names the dependency, edge kind and edge status. Each impact lists
every reason found, and its status is the strongest of them.

Output is sorted (paths by side then bytes, impacts by side then package) and
does not depend on input order.

## Graph projection

Mill Board #1826. The `graph` module maps evidence to [graph](graph-v1.md)
observations. It is a pure function: the graph stays a disposable projection.

| Function | Source key | Subject | Edges |
| --- | --- | --- | --- |
| `component_observations(repository, snapshot)` | `continuum-deps/cargo-metadata` | each member's `Component` | `ComponentOf` the repository and `Owns` its manifest and in-repository target sources (all `Observed`), plus `UsesComponent` per member dependency |
| `ownership_observations(repository, evidence, side)` | `continuum-deps/attribution` | each changed `File` on that side | `Owns` from every owning member: `Observed` for a manifest or target source, `Inferred` for containment |

- A `UsesComponent` edge is `Observed` when any declaration of that pair is
  unconditional, otherwise `Inferred`. Normal, dev and build kinds collapse into
  one edge, so the graph does not tell a dev edge apart. Propagation rules stay
  in `attribute`.
- Observations are stamped with the snapshot's revision. Source keys are stable,
  so observing a later revision replaces the earlier statement about the same
  subject. The analyzer version is therefore not part of the key and stays on
  the `Snapshot`.
- A changed path without an owner gets an observation with no edges. That records
  "no owner found" and invalidates an earlier owner. It is not proof of no
  effect: workspace inputs, non-member path dependencies and unknown paths
  carry their impact in `Evidence`, not in the graph.
- Absent metadata produces no component observations, so the last observed
  statement about each component stands until a later snapshot replaces it.
- Change-scoped impact is not projected; reverse dependencies are a graph
  traversal over incoming `UsesComponent` edges.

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
and requires the checkout unchanged with no lockfile written. Further cases: a
`[[bin]]` outside its member, a vendored excluded path dependency, a
`[patch]`-redirected member, ignored files, a skip-worktree entry, and the
analyzer kept on a rejected manifest.

`tests/graph.rs` projects the same fixture and checks component edges and bases,
reverse dependencies as a traversal, order-independent rebuild and full
retraction, replacement when a later revision drops a dependency, gated and
`[patch]`-named edges, absent metadata, and per-side file ownership, including
paths with no owner and paths deleted at the base revision.

## Limits

No Rusty Mill history is reachable from CI, so the sample is synthesized. The
workspace must be at the repository root. Registry versions from `Cargo.lock`,
Cargo configuration from `.cargo/config.toml` in parent directories of the
checkout and in `CARGO_HOME` is honoured but not recorded, and through the rustup
proxy a checkout's `rust-toolchain.toml` selects the toolchain (the recorded
`--version` shows which). Target paths are compared as bytes, so on a
case-insensitive file system a manifest path in another case degrades to
`Contained`. `include`/`exclude`, `#[path]` modules, `include_str!` and other reads outside a
member directory are not analyzed: a lockfile change is a workspace-wide hint,
and a file outside every member is `Unknown`.
