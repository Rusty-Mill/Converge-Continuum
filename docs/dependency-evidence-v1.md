# Structural and file-level dependency evidence, v1

Implementation contract for Mill Board #901 (M2). It builds on
[Git import](git-import-v1.md) and does not amend an approved architectural
decision. It produces evidence and projects it into the [graph](graph-v1.md)
(#1826, below). Validation selection (#990) is out of scope: this crate selects
or runs nothing.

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
is empty, no ignored file exists except a top-level `target/`, no submodule holds
files (Git would otherwise enter it and could run what its configuration names),
and no index entry
is marked assume-unchanged or skip-worktree (which hide edits and sparse paths
from `git status`). An untracked or ignored `src/bin/*.rs` would change Cargo's
target discovery. It runs `cargo metadata --format-version 1 --no-deps --offline
--manifest-path Cargo.toml` and checks both `HEAD` and cleanliness again
afterwards (`CheckoutModified`), since a switch to another clean commit while
Cargo ran would otherwise pass.

Git runs with every ambient repository-scoped variable removed (`GIT_DIR`,
`GIT_WORK_TREE`, `GIT_INDEX_FILE`, the `-c` and `GIT_CONFIG_COUNT` config
variables and the rest of `continuum_git::clear_ambient_env`'s list), so a
hook's environment cannot redirect the checkout or hide changes from it.

Cargo runs with every inherited `CARGO_*` variable except `CARGO_HOME` removed, and with `RUSTUP_TOOLCHAIN`,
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
| `component_observations(repository, previous, snapshot)` | `continuum-deps/cargo-metadata` | each member's `Component`, and each member of `previous` that is gone | `ComponentOf` the repository and `Owns` its manifest and in-repository target sources (all `Observed`), plus `UsesComponent` per member dependency; none for a removed member |
| `ownership_observations(repository, evidence)` | `continuum-deps/attribution` | each changed `File`, at the result revision | `Owns` from every result-side member whose directory contains it, `Inferred`; none for a manifest, target source or build script |

- A `UsesComponent` edge is `Observed` when any declaration of that pair is
  unconditional, otherwise `Inferred`. `Unknown` evidence is never projected. Normal, dev and build kinds collapse into
  one edge, so the graph does not tell a dev edge apart. Propagation rules stay
  in `attribute`.
- Observations are stamped with the snapshot's revision. Source keys are stable,
  so observing a later revision replaces the earlier statement about the same
  subject. The analyzer version is therefore not part of the key and stays on
  the `Snapshot`.
- A member that `previous` had and `snapshot` lacks gets an observation with
  no edges, so its earlier statement is replaced rather than left standing.
  Pass the snapshot that produced the graph's current statements.
- Ownership is stated once per path, from the result side only, so base and
  result never compete for one `(source, subject)` key. Owners found on several
  entries for one path merge, keeping the strongest basis.
- A changed path without a result-side owner, including a deleted path, gets an
  observation with no edges. That records "no owner found" and replaces this
  source's earlier owner. It is not proof of no effect: workspace inputs,
  non-member path dependencies and unknown paths carry their impact in
  `Evidence`, not in the graph.
- Each `Owns` edge has one source. Manifests, target sources and build scripts
  are owned only through component statements, which are restated whenever
  metadata is observed, so a manifest edit that drops or moves a target also
  drops its ownership even though the target's source was not touched.
  Attribution states containment only. Containment of an untouched path is
  only as fresh as the last change that touched it: a member that moves or
  leaves keeps its inferred `Owns` of files it held until they are touched
  again. Consumers that need current containment recompute it from the
  component's directory.
- Every observation stays within one repository, and the graph's per-fact limit
  (`MAX_ITEMS` edges) applies: an oversized member or path fails with
  `Error::Graph` instead of being truncated.
- Absent metadata produces no observations from either source, so the last
  observed statements about components and file ownership stand until usable
  metadata replaces them.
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
retraction, retraction down to exactly the core change facts, replacement when
a later revision drops a dependency or a member, gated and `[patch]`-named
edges, absent metadata, a root package, single-repository subjects and
endpoints, a manifest edit that drops a target, and result-side file
ownership, including paths with no owner, deleted paths, duplicate entries,
`Unknown` status and absent result metadata keeping earlier ownership.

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
