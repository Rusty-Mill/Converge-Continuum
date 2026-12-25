# Conservative affected-scope validation for Cargo, version 1

Implementation contract for Mill Board #990 (M4). It builds on dependency
evidence (#901, [dependency-evidence-v1.md](dependency-evidence-v1.md)), the
validation runner and gate (#909, [validation-v1.md](validation-v1.md)), the
evidence store (#989, [validation-evidence-v1.md](validation-evidence-v1.md))
and local workers (#925, [worker-v1.md](worker-v1.md)). It amends no approved
decision.

Code: `crates/continuum-affected`. Shared contract edits, in
`continuum-validation`: `Scope::Affected { plan }`, `Inputs::policy()` and
`EvidenceStore::latest`.

## Scope

In: a pure planner from one change's dependency evidence to the workspace
members whose checks must run, conservative fallbacks to the full workspace,
per-member checks, and a comparison of an affected run with a full run of the
same candidate, exercised on local workers.

Out: which plan a policy requires before promotion (the gate already compares
whatever inputs it is given), a scheduler for the periodic full run (the
caller widens a plan), Cargo analysis itself (#901), and any score that could
stand in for validation. No new third-party dependency (`sha2` is already the
workspace's hash crate).

## Authority

Git is the source authority and Mill Board the work authority; this crate adds
neither. A plan selects checks; it never decides readiness. Readiness is still
the #909 gate over complete, exact evidence, then authorization (#988) and
promotion (#910). A clean textual application, a graph score or an empty
selection is never sufficient: a change with nothing to select validates in
full.

## Plan

`plan(&continuum_deps::Evidence) -> Plan`. A plan is bound to the evidence's
pinned base and result revisions and carries the result-side member names.

Falls back to every member (`Selection::Full`) with the first reason in this
order:

| Fallback | When |
| --- | --- |
| `NoMetadata(side)` | Cargo metadata is absent at either revision |
| `MembersChanged` | the members differ by name or directory |
| `Unknown(side, path)` | a path no member owns (`continuum-deps` `Unknown`), such as a root `README.md` |
| `WorkspaceInput(side, path)` | root `Cargo.toml`, `Cargo.lock`, `rust-toolchain[.toml]`, `.cargo/config[.toml]` |
| `NoChange` | the change has no path, only declared notes, or nothing was selected |
| `Periodic` | the caller widened the plan for the periodic full comparison |

Otherwise it selects (`Selection::Affected`, never empty), keeping every reason
found per member:

| Why | Members |
| --- | --- |
| `Impacted(side, status)` | every `continuum-deps` impact: owners of changed manifests, target roots, build scripts, contained files and non-member path dependencies, plus reverse dependencies (normal and build edges transitively, a dev edge to the dependent only; feature- and platform-gated edges included) |
| `BuildScript` | every member with a build script, for every change: a build script may read any file, so containment cannot bound it |
| `BuildScriptDependent(member)` | reverse dependencies of those, by the same propagation |
| `UnanalyzedPath(path)` | every member declaring a path dependency that is not a member (excluded, vendored, or outside the repository: `None`), for every change: its targets and build script are not analyzed |
| `UnanalyzedPathDependent(member)` | reverse dependencies of those |

### Declared notes

`plan_ignoring(evidence, &Inert)` (Mill Board #2000) is `plan` with some files
left out. `Inert` lists folders of notes that no build and no test reads, such
as one change note per pull request. `plan` declares none.

- Only a Markdown file directly in a declared folder is left out, and only if no
  member owns it. A member's file, a target's source, a workspace input and a
  revision without metadata count whatever is declared.
- The operator declares folders, never the change being validated.
- Notes alone still validate every member (`NoChange`).
- A folder that holds a target's source, at either revision, is not left out.
- `Plan::ignored()` names the folders a plan relied on, and the digest binds them.
  It is empty for a full plan, which leaves nothing out.
- The declaration is a claim about the repository, and the planner cannot check
  it. The caller must see that a folder holds only notes, and can hide the ignored
  folders from the checks, as [shadow-v1.md](shadow-v1.md) does.

Manifest, feature and target edits reach the planner as a member's
`Cargo.toml` or a target source and select that member and its dependents.

`Plan::digest()` is SHA-256 over domain `converge.continuum/affected-plan\0`,
schema 2, both revisions, the members, the selected names and the ignored folders
(reasons are explanation, not identity). `Plan::scope()` is `Scope::Full` for a full plan,
so a fallback run is exactly the full run and shares its evidence, and
`Scope::Affected { plan: digest }` otherwise. The validation key binds the
scope, so affected evidence never satisfies a full requirement
(`Refusal::Mismatch(Field::Scope)`).

## Checks

`checks(plan, templates)` expands each `Template` (name, argv, timeout) into one
check per selected member, members sorted, templates in order: name
`<template>:<member>`, argv plus `-p <member>`. Feature and target variants are
separate templates (`--all-features`, `--no-default-features`, a
`--target`).

A plan with no result-side member roster (result metadata absent, so
`Full(NoMetadata(Result))`, or widened from one) has no full run to name:
`checks` refuses it with `ChecksError::ResultMetadataUnavailable` instead of
returning no checks. It never substitutes the base roster; the result's
metadata must be fixed first. Absent *base* metadata with a known result
roster still expands to the full run.

Each check builds one package, so Cargo (resolver 2 or later) resolves features
for that package alone in both runs: an affected check is byte-for-byte the
full run's check of the same name, and an affected run's checks are a subset
of the full run's. A policy that also wants a workspace-unified build adds that
check itself; it is outside any affected scope.

## Comparison

`compare(plan, affected, full, baseline)`. `full` must be a `Scope::Full` run
for the plan's base revision; `affected` must carry the plan's scope; both must
agree on every other input except checks (application, candidate, group, lock,
toolchain, tools, environment, policy, log limit) and every affected check must
be the full run's check of that name. All runs must be complete. `baseline` is
optional: a full run standing for the base. It must have exactly the full
run's checks, the same base revision and execution context (repository, lock,
toolchain, tools, environment, policy, log limit), and another candidate tree
than the full run (`Refusal::Baseline(field)`), so the full run cannot stand
for its own base. That the baseline's candidate is content-equivalent to the
base is the caller's statement: inputs bind the candidate tree, not the base
tree.

| Field | Meaning |
| --- | --- |
| `ran`, `skipped` | affected checks run; full checks not run (work saved) |
| `missed` | full-run checks that did not pass and were not run |
| `disagreed` | checks run in both with different outcomes: nondeterminism or an unbound input |
| `unchanged` | affected checks with the same outcome at baseline and in full: an upper bound on redundant work |

`sound()` is no miss and no disagreement. Refusals: `WrongPlan`, `NotFull`,
`Mismatch(field)`, `NotSubset(check)`, `BaselineChecks`, `Baseline(field)`,
`Incomplete`.

Failed evidence is read with `EvidenceStore::latest`, which returns the latest
complete, intact record for exact inputs whether or not it passed. It is never
used for reuse or readiness.

## Validation

`tests/plan.rs` also covers declared notes: what is and is not left out, that
nothing owned or shared can be hidden, and notes alone. The rest (hand-built
workspaces through real `continuum-deps` attribution): interface changes reaching reverse dependencies, dev edges
stopping at the dependent, manifest, binary-target, test-file and contained
edits, build-script edits, the build-script rule with and without build
scripts, consumers of excluded and out-of-repository path dependencies, each
workspace input, unknown paths, absent metadata on either side,
added and moved members, an empty change, the typed refusal for absent
result metadata (also after widening) and the full run kept for absent base
metadata, digest stability and binding
(revisions, selection), periodic widening, and check expansion.

`tests/workers.rs` (the periodic comparison fixture): a five-member Cargo
workspace (`kernel` <- `api` <- `cli`, `tool`, `codegen` whose build script
reads `tool/data.txt`) in a real Git repository with a Cargo-generated lock.
Plans come from real `cargo metadata` at both revisions; affected and full
runs execute `cargo check --offline --locked --all-targets -p <member>` on two
`LocalWorker`s through the `Pool`, and evidence is read from the journal.

| Case | Affected | Result |
| --- | --- | --- |
| `kernel` changes `value()` to `u64` | api, cli, codegen, kernel | api and cli fail in both; 4 run, 1 skipped, 0 missed, unchanged codegen and kernel |
| `tool/data.txt` breaks codegen's build script | codegen, tool | codegen fails in both; dependency evidence alone sees only tool, the build-script rule catches it; 2 run, 3 skipped, 0 missed |
| the kernel change planned as if only `tool` changed | codegen, tool | missed `check:api`, `check:cli`: the comparison reports an analysis miss |
| `Cargo.lock` edit, root `README.md` | full | `WorkspaceInput`, `Unknown`; binds as `Scope::Full` inputs with every member's check |
| root `Cargo.toml` broken | full, no roster | `NoMetadata(Result)`; `checks` refuses with `ResultMetadataUnavailable` |

## Limits

- Selection is only as sound as dependency evidence. `include_str!`, `#[path]`
  and other reads into another member's directory are seen as that member's
  containment, not the reader's; reads outside every member fall back to full.
  The periodic full comparison is the backstop and reports such misses.
- Every build-script member runs for every change: conservative, and the cost
  grows with the number of build scripts.
- A multi-change candidate is planned from evidence the caller derives for the
  combined change at a result revision; the plan binds that revision, not the
  candidate tree, so the caller pairs them.
- Platform-gated code is checked on the worker's host only, in both runs.
- Registry versions, `[patch]` targets and Cargo configuration outside the
  repository are not analyzed (dependency-evidence-v1 limits); lock and
  configuration edits inside the repository fall back to full.
