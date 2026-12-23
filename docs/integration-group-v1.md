# Integration groups, schema 1

Implementation contract for Mill Board #987. It applies the Change Model
Specification v1.0 rule that "an integration group references exact
transaction-manifest versions and defines candidate order or compatible
combination", validated as one complete candidate against a pinned
authoritative base, with one repository as the initial atomicity boundary, and
architecture v3's "transactions and integration groups reference changes; they
never mutate a published change". It amends no approved decision.

Crate: `crates/continuum-group`. It depends on `continuum-transaction`
([transaction-v1.md](transaction-v1.md)), `continuum-journal`
([journal-v1.md](journal-v1.md)), `continuum-closure`
([dependency-closure-v1.md](dependency-closure-v1.md)), `continuum-worktree`
([worktree-v1.md](worktree-v1.md)), `continuum-git`, `continuum-store`,
`continuum-ports` and `continuum-kernel`, and edits none of them.

## Scope

In: the group record and its identity, the checks that tie a group to its
dependency closure, re-checking that a group is still current, and
materializing its complete candidate in an isolated worktree.

Out: planning which group to build (#907), running validation (#909) and
storing evidence (#989), authorization (#988), integration intent and
promotion (#910), cross-repository atomicity.

## Group

`Group::assemble(combination, versions)` builds a group from recorded
`TransactionVersion`s. It refuses, with `GroupError`:

| Error | Rule |
| --- | --- |
| `MemberCount` | 1 to 256 members (the Integration port's `MAX_GROUP_MEMBERS`) |
| `DuplicateTransaction` | each transaction once |
| `DigestMismatch` | each manifest hashes to its recorded digest |
| `MixedTarget` | every member has the first member's repository, branch and base |
| `DuplicateChange` | no change is carried by two members |
| `Uncarried` | every change a member `requires` is carried by some member |

`Combination` is `Ordered` (members in the given order; they may touch the
same paths, in that order) or `Compatible` (members are order-independent:
they are sorted by transaction ID, and no path may be touched by two members).

A group holds the pins, one per member: transaction ID, version and manifest
digest. Its carried changes are the members' changes in declared order: pins in
order, each manifest's changes in its own order. `checks()` and `policies()`
are the union of the members': the checks are what the combined candidate must
pass. `definition()` is the Integration port's `GroupDefinition`.

A group is immutable, and there is no group name or version counter: any change
of a member, its version or, for `Ordered`, the order is a different group.

## Identity

`GroupId` is SHA-256 of `converge.continuum/integration-group\0` and:

```
u16 schema (1) | u8 combination (1 Ordered, 2 Compatible)
text repository | text branch | u8 format (1 SHA-1, 2 SHA-256) + base bytes
u32 n + n × (text transaction ID, u64 version, 32-byte manifest digest)
```

Big endian; `text` is a u16 length and UTF-8 bytes. Pins appear in group order.
It is displayed as `cc-group:v1:sha256:<hex>`. A unit test checks the encoding
against the layout assembled by hand.

Membership, base and order are already bound by the pinned manifest digests and
the pin order, so the identity does not repeat the change list.

## Closure and order

`Group::check_closure(closure)` ties a group to its dependency closure:
- the closure is for the group's repository and base, with exactly the carried
  changes as roots, else `ClosureMismatch`;
- every closure member is carried, else `Uncarried`: a group carries its whole
  required closure, so nothing is integrated without a transaction;
- the declared order is honoured by the closure order.

The candidate is built in closure order, the one order that
`continuum-application` and `continuum-validation` bind. Under exact path-level
application, the candidate tree depends only on the relative order of changes
that touch the same path. So the declared order holds when, for every path, the
changes that touch it come in declared order, and no change is declared before a
change it depends on. A violation is `OrderViolation { earlier, later }`; the
group is refused, never reordered. A `Compatible` group checks this within each
member, refuses a path touched by two members (`NotCompatible`), and may have
dependencies across members.

Two changes that touch the same path without a dependency between them are
ordered by change ID in the closure. If that contradicts the declared order the
group is refused; the remedy is to declare the dependency.

## Resolve and materialize

`resolve(auth, transactions, store, repo, group)` reads only. In order:

1. Authorization: `AssessIntegration` on the repository, else `Port(Forbidden)`.
   Transaction reads also need `ReadChanges`.
2. Current versions: each pin must still be its transaction's latest version,
   else `StaleTransaction { pinned, latest }`. A newer version means the
   membership or decisions changed, so the old group is out of date.
3. Recorded versions: the latest records must assemble into this exact group,
   else `PinMismatch`: the rebuilt group must equal this one in every field, not only its ID.
   `assemble` itself refuses a record whose manifest does not hash to its digest
   (`DigestMismatch`), so a group cannot carry a manifest other than the one it pins.
4. Base: the branch in `repo` must still name the base, else `StaleBase { actual }`.
5. Closure: `continuum_closure::resolve` of the carried changes at the base,
   then `check_closure`.

`materialize(..., scratch, group)` resolves, then calls
`continuum_worktree::prepare` on the closure. Its `GroupCandidate` holds the
worktree and `Provenance`: the group ID, the closure ID and each applied change,
in application order, with the pin that carries it. `candidate()` is the
worktree's `Candidate` (base, applied order, tree). Nothing is materialized
unless every step passes. As the adapter guarantees, no ref is written and the
source changes are only read.

## Persistence and the shared journal

`Groups` keeps groups in the shared journal (#1927), one `group.recorded` event
(payload schema 1) per identity, on the stream `group/<id hex>`. It borrows the
journal for each call, like `EvidenceStore` and `Authority`, so **the host that
owns the journal writer records a group before it uses one**. `Transactions`
still owns its own journal; nothing here writes to that one.

Recording a group again, also after a restart, writes nothing. The payload is
the combination and, in pin order, each transaction ID, version and canonical
manifest (layout in `src/store.rs`). The manifests are included so that replay
assembles the group again under every rule of `assemble` and gets an equal
group, changes, checks and policies included, without reading the transaction
journal. `load` accepts an event only if it decodes, assembles, sits on the
stream of the resulting identity and is the first for it. Every other event is
listed in `rejected()` and does not stop the real one being recorded.

A record says that a group was formed, not that it is current: `resolve` still
decides that. It carries no time and no outcome. A group whose manifests exceed
the journal's 16 MiB body limit is refused whole.

`group.recorded` is a new kind on new streams; no existing event format changed.
A build without it skips the events and can append to the same journal (checked
with the build at 7f88e11).

## Limits

- One repository and one branch per group.
- Dependencies already integrated in the base are not detected: a group must
  carry its whole required closure. A required change that is already in the
  base fails to apply (`Worktree(Conflict)`).
- `Compatible` is checked by exact path, not by content: two members that edit
  different files of one crate are compatible here even if their combination
  fails a build. Combined validation catches that, and is required for every
  group.

## Validation

`tests/group.rs`, against real Git (the worktree crate's fixture), the local
change store and real transactions:
- members that each pass a check alone, and fail it combined;
- deterministic candidates and provenance, and input order ignored by `Compatible`;
- identity changed by membership, version, order and combination;
- a superseded version and a moved base, both refused before any worktree exists;
- exact provenance of each applied change and its pin;
- source change bytes, transaction histories, refs, `HEAD`, the index and the
  work tree left unchanged;
- uncarried declared and undeclared requirements;
- order against a dependency and a shared path in a `Compatible` group;
- one target, distinct changes and distinct transactions;
- hand-built records and manifests that do not match their digest refused,
  `AssessIntegration` required, and the port view.

`tests/store.rs`: once per identity, equal rebuild after reopening, and forged
events refused.

`src/group.rs` unit test: the identity encoding against the hand-assembled layout.
