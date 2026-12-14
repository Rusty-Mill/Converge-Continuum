# Canonical change identity, schema 1

Implementation contract for Mill Board #893 and paired root integration #994.
This document specifies implementation choices permitted by the approved design;
it does not amend an approved architectural decision.

## Authority and boundaries

The cumulative [Change Model Specification v1.0](converge_continuum_change_model_spec_v1_0.docx)
governs this slice: “Agreed architectural invariants”, “Proposed change record”,
“Change Application and Rebase Independence”, v0.8 “System Interfaces, APIs, and
Deployment”, v0.9 “Persistence Architecture”, and v1.0 “Consistency and Recovery
Guarantees”. Later approved addenda govern earlier proposals. The
[architecture v3](converge_continuum_architecture_v3.docx) addendum and canonical
hierarchy agree that a change exists independently of transactions. The
[roadmap](converge_continuum_implementation_roadmap_draft.docx) M1 calls for stable
IDs, Git-backed exact source records and integrity tests.

`continuum-kernel` is an in-process domain library, not a service or replacement
Git engine. It has one direct dependency, RustCrypto `sha2`, rather than a custom
cryptographic implementation. Source content remains in Git. The manifest records
exact Git object references; it does not copy source into a new store. The initial
representation is an exact base commit/tree plus file transitions. A result tree
can be reconstructed and verified by the subsequent Git adapter.

This crate validates structural encoding and identity only. It does **not** prove
that a repository, commit, tree, blob, submodule commit, parent or dependency
exists, that an old state matches the base, or that all resulting paths form a
valid tree. These are adapter/dependency-resolution acceptance requirements, not
claims made by `publish`. There is no durable publication, authentication,
signature verification, dependency closure, application, transaction/group
implementation, event journal, promotion or live authority in this slice.
Publication here means creating a validated immutable value for those later
boundaries. Authoritative state transitions must still use append-only history;
a successful `publish` call grants no integration permission.

## Identity and immutable fields

`WorkingChange` is editable. `publish(&self)` validates a snapshot, sorts unordered
sets and returns an immutable `PublishedChange`; changing the working value or a
clone cannot alter an existing publication. Published fields are private and
accessible only by shared reference. The identity is SHA-256 of the **entire**
canonical byte string below, including its domain separator and algorithm/schema
tags. The ID itself is not embedded in the hashed manifest.

Identity-bound fields are exactly:

- Stable, opaque repository key; original base Git commit and tree object IDs.
- Path transitions, with complete before/after modes and object IDs.
- Published-change parent IDs for ancestry and declared dependencies
  with required/optional classification.
- Origin actor assertion and originating work-item references.

Parents express ancestry (derived-from), not application attempts, transaction
membership or ordering. Replacement and withdrawal are separate records; see
[lineage-v1.md](lineage-v1.md). Dependencies express declarations, not a
resolved closure. Duplicate references are rejected, including the same
dependency marked both required and optional. A parent may also be a
dependency: the relationships have different meanings. Graph existence/cycle checks belong to dependency resolution.

`Annotations` (workflow labels, notes and observed timestamps) never enter the
manifest. Origin is an immutable assertion bound by identity, not authenticated
proof or a signed attestation. Later reviews, timestamps, attestations and status
must be separate records. Correcting identity-bound provenance, source, base,
lineage or dependencies creates a different publication. Applying a publication
to a newer revision or regrouping transactions must keep the original publication
and reference its ID from a separate application/transaction record.

The display form is `cc-change:v1:sha256:<64 lowercase hex digits>`.
The embedded change-ID form is a big-endian u16 schema (1), u8 hash tag (1),
and 32 raw digest bytes. Unknown schema/hash tags fail closed: future formats
require explicit support, never reinterpretation of an existing ID.

## Canonical wire layout

All integers are unsigned, fixed-width, big endian; no padding, optional fields,
varints or trailing bytes. A `field` is a u32 byte length followed by that many
bytes. A `list` is a u32 item count followed by its items. There are no implicit
terminators or platform-native integer sizes.

| Order | Field | Encoding |
| --- | --- | --- |
| 1 | Domain | Exact 26 bytes `converge.continuum/change` followed by NUL |
| 2 | Schema | u16 = 1 |
| 3 | Change hash algorithm | u8 = 1 (SHA-256) |
| 4 | Repository key | UTF-8 field |
| 5 | Base revision | Git object ID |
| 6 | Base tree | Git object ID |
| 7 | Modifications | List of path field, before state, after state |
| 8 | Parents | List of embedded change IDs |
| 9 | Dependencies | List of embedded change ID then u8 kind (1 required, 2 optional) |
| 10 | Origin actor | UTF-8 field |
| 11 | Origin work items | List of UTF-8 fields |

A Git object ID is u8 format 1 plus 20 raw bytes (Git SHA-1), or format 2
plus 32 raw bytes (Git SHA-256). These tags belong to the **Git object** namespace,
not the change hash namespace. Base commit, base tree and all file states use the
same Git format. Object kind is determined by position: base revision is a commit,
base tree a tree, file states are blobs except gitlinks (submodule commits).
The Git adapter must verify kinds and bytes. Hex input helpers accept only exact
length lowercase ASCII hex and an explicit format tag.

A state is u8 0 (absent), or u8 1 followed by mode tag and Git object ID.
Mode tags: 1 = regular `100644`, 2 = executable `100755`, 3 = symlink `120000`,
4 = gitlink `160000`. Unknown tags fail. A transition must have at least one
state, and before/after states must differ. Empty modification lists are rejected.
Mode-only transitions are valid. Binary content is an exact Git blob reference;
there is no text decoding or newline transformation. `blob_sha256` hashes Git's
`blob <decimal byte length>\0` prefix plus exact content bytes; it writes no object.

Sort modifications by unsigned path bytes, parents by embedded change ID,
dependencies by change ID then kind, and work items by unsigned UTF-8 bytes.
Reject duplicate paths, parents, dependency IDs or work items. The decoder accepts
only this canonical ordering: it parses, validates, re-encodes and compares the
bytes. It rejects aliases rather than silently normalizing them at read time.
Working-change publication deliberately accepts unordered sets and sorts them.

## Paths and rename policy

Paths are bytes relative to a Git tree, not host filesystem paths. Reject empty
paths, NUL, empty slash-separated components, and `.`/`..` components. Preserve
all other bytes exactly, including non-UTF-8 names, case, backslashes, colons,
tabs, newlines and distinct Unicode normalization forms. Do not map separators,
case-fold or normalize Unicode. This encoding does not authorize materializing
any path on a particular host; adapter workspace checks must handle platform
restrictions without silently changing source identity.

Renames are represented as delete + add (possibly the same blob). There is no
similarity heuristic or rename tag in schema 1. A file-to-directory transition
such as delete `a`, add `a/b` is representable. The Git adapter must reject
inconsistent before/after tree claims or impossible simultaneous file/directory
states after consulting the base tree. Derived rename detection and semantic
analysis cannot alter authoritative file transitions.

## Limits and malformed input

Schema 1 allows at most 16 MiB of encoded manifest, 1 MiB per byte/text field,
and 65,536 items per list. These are explicit format limits, not filesystem
limits. UTF-8 repository/actor/work-item fields must be nonempty and NUL-free;
no trimming or URL normalization occurs. Annotations are not serialized.

The decoder checks total size before parsing, field lengths/counts before reading
or allocating their contents, bounds every read and never reserves capacity from
an untrusted count. It rejects unsupported versions, invalid tags, invalid UTF-8,
duplicate entries, no-op transitions, mixed Git formats, truncation, trailing
bytes and noncanonical ordering. `verify(expected_id, bytes)` additionally rejects
an identity mismatch. Unknown future fields require a new schema; appending bytes
to schema 1 is invalid. Production code uses no `unwrap`/`expect` or unsafe code.

## Reference vectors and validation

`tests/fixtures/change-v1.hex` is a 231-byte independently assembled Python
`struct` vector, with expected change identity in `change-v1.id`. It includes a
non-UTF-8 newline-containing path, SHA-1 Git references, ancestry, required
dependency and immutable origin. `binary-blob-sha256.id` is a Python `hashlib`
reference for Git blob bytes `00 ff 0a 0d 80`. Regeneration is deliberately not a
test-time rewrite: changes to fixtures require review of this contract.

The tests cover set permutations, all identity-bound fields, annotation exclusion,
working/publication separation, strict round trips, all modes, rename and
file/directory transitions, binary framing, both Git object formats, real path
distinctions, duplicate/no-op/format failures, unsupported tags, every prefix
truncation, trailing bytes, identity mismatch, size/count limits and deterministic
malformed-input sweeps. Existing baseline CLI tests remain unchanged. No historical
cohort is recaptured and no performance improvement is claimed.
