# Conflict and overlap classification, schema 1

Implementation contract for Mill Board #902 (M2). It applies the draft v0.3
"Conflict Detection and Resolution" taxonomy (independent, structural, semantic,
dependency) and its conflict assessment record. The application addendum's rule
"a clean application is not evidence of correctness" applies too. This contract
does not amend an approved decision. Draft v0.3's resolution, policy
classification and severity are not adopted: nothing here resolves, ranks,
merges or authorizes anything.

## Scope

`continuum-conflict` is an in-process library. `assess(store, target, roots,
evidence)` resolves the candidate's dependency closure with
[`continuum_closure`](dependency-closure-v1.md). It then classifies every pair
of closure members, using the exact path transitions of each published change
and the optional per-change dependency evidence from
[`continuum_deps`](dependency-evidence-v1.md). It only reads.

Out of scope:
- applying changes or merging, so there is no textual or hunk-level conflict detection;
- semantic analysis beyond component impact;
- persisting assessments (the event history, #985);
- graph projection (#900).

## Kinds

| Kind | Meaning |
| --- | --- |
| `Independent` | Concurrent, fully analyzed, no interaction detected. A planning signal, never proof |
| `StructuralDependency` | One change depends on the other, directly or transitively, within the closure |
| `Structural` | Concurrent changes overlap at path level |
| `Dependency` | The closure did not resolve: a required change is missing, incompatible or cyclic, or a root is unknown |
| `SemanticRisk` | Concurrent changes affect a shared component. A signal for validation, not a verdict |
| `Unknown` | Evidence for a change is missing or names an unattributed path |

A pair may carry several kinds. They are an unordered set, with no severity.
`Independent` is given only when no other kind applies. So a pair with disjoint
paths and missing or partial evidence is `Unknown`, not `Independent`.

## Findings

For each unordered pair of **concurrent** members (`first < second` by change ID):

- `OverlappingPath { path, identical }`: both change the same path. `identical`
  means the before and after states are equal. Even then it is `Structural`: two
  identical edits still mean double application.
- `NestedPath { file, nested }`: one change touches `file` and the other a path
  under `file/`, which is a file versus directory clash.
- `SharedComponent { package, first, second }`: both changes' evidence names
  the package as possibly affected. Each status is the strongest that change's
  evidence gives the package, over the base and result revisions. Workspace
  inputs (root `Cargo.toml`, `Cargo.lock`) impact every member, so they make
  every pair a semantic risk.

An **ordered** pair (one member in the other's dependency closure) is
`StructuralDependency` with no findings. Whether the dependent's transitions
apply on top of its dependency's result is the change-application step's job.

## Evidence

Evidence is optional per member. It must be about that change: its base
snapshot revision must equal the change's base revision, and its attributed paths
must be exactly the change's paths. Otherwise the result is `EvidenceMismatch`.
Evidence for a non-member is `UnrelatedEvidence`. Each participant records
`Gap::NoEvidence` or `Gap::UnattributedPaths` (`Evidence::has_unknown`) and the
base and result snapshots: the revisions and analyzer (tool, version, arguments)
the evidence came from.

## Failures and dependency conflicts

These closure errors become a finalized `Outcome::Unresolved` assessment of kind
`Dependency`: `UnknownRoot`, `MissingRequired`, `Incompatible` and `Cycle`.
Every other closure error is `AssessError::Closure`, with nothing assessed:
invalid roots, store I/O, corruption, a substituting adapter, or limits. More than
65,536 pairs, or an oversized field, is `LimitExceeded`.

## Assessment record

An `Assessment` has private fields and no setters. A reassessment is a new value,
and different inputs or results give a new identity. The identity is SHA-256 of
the record below, displayed as `cc-assessment:v1:sha256:<64 lowercase hex>`.
Encodings of integers, fields, lists, Git object IDs and embedded change IDs
match [canonical-change-v1.md](canonical-change-v1.md).

| Order | Field | Encoding |
| --- | --- | --- |
| 1 | Domain | Exact 30 bytes `converge.continuum/assessment` followed by NUL |
| 2 | Schema, hash | u16 = 1, u8 = 1 (SHA-256) |
| 3 | Target | repository field, revision Git object ID |
| 4 | Roots | list of embedded change IDs, sorted |
| 5 | Detector | name, version, method fields (`continuum-conflict`, crate version, `path-overlap+component-impact/1`) |
| 6 | Outcome | u8 1: closure digest (32 bytes), participants, pairs; u8 2: dependency conflict |

- **Participant:** change ID, then u8 0 for no evidence, or u8 1 followed by the
  base and result snapshots. Then the gap as u8: 0 none, 1 no evidence,
  2 unattributed paths.
- **Snapshot:** revision Git object ID, then either u8 1 with the analyzer
  (tool, version and args fields), or u8 2 with a reason field and an optional
  analyzer (u8 0, or u8 1 then the analyzer).
- **Pair:** first ID, second ID, relation (u8 1 concurrent, or u8 2 then the
  dependency and dependent IDs), then a list of findings.
- **Findings:** u8 1 path field and identical u8; u8 2 file and nested fields;
  u8 3 package field and two status bytes (1 unknown, 2 inferred, 3 observed).
- **Dependency conflict:** u8 1 root ID; u8 2 change and missing IDs; u8 3
  change ID and reason u8 (1 repository, 2 object format); u8 4 list of IDs.

Kinds are derived from findings and gaps and are not encoded. The workspace
contents are not encoded either: the findings they produced are, together with
the analyzer provenance. There is no decoder, because persistence belongs with
the evidence history.

## Policy choices made and left open

- Identical edits are still `Structural`. Open: whether a policy may treat them
  as deduplicable.
- Shared components come from Cargo impact only, with no symbol or test
  analysis. Open: richer semantic signals, and whether an inferred-only overlap
  deserves less attention. No weighting is applied.
- Evidence is per change, so a component that exists only at the other change's
  revisions is not shared (see the #6/#7 corpus case). Open: assessing against
  the candidate's combined result.
- There is no automatic resolution of any kind. Escalation, review routing and
  permissions belong to later policy.

## Validation

`tests/classify.rs` covers:
- independent, same-path (different and identical) and file/directory pairs;
- semantic risk inside one component and through a reverse dependency, with
  both statuses;
- ordered chains, including transitive ones;
- missing and unattributed evidence;
- every dependency-conflict outcome;
- invalid roots, unrelated and mismatched evidence;
- determinism under root permutation, identity binding of the analyzer, the
  target and the evidence, and stored changes left untouched.

`tests/history.rs` is the real-diff corpus: four concurrent PR pairs of this
repository at their first push before any sync with main. The exact Git
transitions are in `tests/fixtures/history.tsv`, and real minified
`cargo metadata --no-deps` output for every base and result revision is in
`tests/fixtures/metadata-*.json`, with absolute paths rewritten to `/repo`.

| Pair | Classified |
| --- | --- |
| #4 store and #5 git | `Structural` on `Cargo.toml` and `Cargo.lock`, plus `SemanticRisk` and `Unknown` |
| #6 API and #7 lineage | Disjoint paths; `SemanticRisk` (kernel) and `Unknown` |
| #8 conformance and #9 durable move | Disjoint paths; `SemanticRisk` (api, store) |
| #11 Git env and #12 closure | Disjoint paths; `SemanticRisk` through root manifests, and `Unknown` |

Without evidence, every corpus pair is `Unknown` and none is `Independent`.
