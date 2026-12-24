# Port contracts, version 1

Implementation contract for Mill Board #913. It applies the v0.8 addendum
("System Interfaces, APIs, and Deployment"): five interface boundaries behind a
typed Rust core, and the API invariants on authorization, idempotency, explicit
identities and provenance, versioning, replay and separate integration authority.
It amends no approved decision.

## Scope

`continuum-ports` defines one synchronous, object-safe trait per boundary and the
vocabulary they share. It depends only on `continuum-kernel`. It is one modular
application's internal contract, not five services and not a wire format.

| Boundary | Trait | Operations |
| --- | --- | --- |
| Change | `ChangePort` | `publish`, `change` |
| Change | `TransactionPort` | `define` (versioned), `transaction` |
| Intelligence | `IntelligencePort` | `query` (impact, dependencies, conflicts) |
| Execution | `ExecutionPort` | `submit`, `job` |
| Integration | `IntegrationPort` | `assess`, `promote` |
| Event | `EventPort` | `append`, `read` (cursor replay) |

Left open, as the addendum leaves them: the authentication provider, the worker
transport, event ordering across streams, retention, cache invalidation, offline
reconciliation and every storage layout. Push subscriptions, worker capabilities,
resource usage and artifact listings are not in version 1; polling `read` with a
cursor is the minimal transport for subscriptions.

## Shared rules

**Authorization.** Every call takes an `AuthContext`: a `Principal` and exact
`(Permission, RepositoryId)` grants. The adapter that authenticated the caller
builds it; ports trust it and check every call. No grant is implied. A write
without its grant is `Forbidden` and records nothing. A lookup by identity
(`change`, `job`) that the caller may not read is `NotFound`, the same as absent,
so existence does not leak across repositories. `AssessIntegration` and `Promote`
are separate permissions: readiness never implies authority.

**Idempotency.** Every mutation takes an `IdempotencyKey` (1 to 128 bytes of
visible ASCII, the Change API's rule). Keys are scoped per principal and per
operation. The same key and request replays the first result, marked
`replayed`, even after newer writes. The same key with another request is
`IdempotencyConflict` and changes nothing. An `Invalid` request binds no key.

**Expected versions.** Versioned writes (`define`, `append`) take an
`ExpectedVersion`: `Absent` or `Exactly(v)`. There is no "any". A mismatch is
`VersionConflict { expected, actual }`. Versions start at 1 and have no gaps.
Promotion states its expected target revision instead; a moved target is
`StaleRevision { expected, actual }`.

**Order of checks.** Authorization, then the key, then the version or revision,
then domain readiness. So a replay succeeds after the state moves on, and an
unauthorized caller learns nothing from the other checks.

**Identity and provenance.** Changes keep their content-derived `ChangeId`.
Transactions are named per repository with versions. A `TransactionDefinition`
is the whole transaction manifest (#1847): target `Branch` and pinned `base`, the
ordered member changes, the `requires` set, `CheckName` checks, `PolicyRef`
policies and evidence that validated exactly that membership. Replacing
`requires` with another set drops the evidence; checks and policies keep it. A
read returns every field as defined. Integration groups list exact
`(TransactionId, Version)` members. Derived answers are `Answer<T>`: the
value, the `SourceRevision` it speaks for, `EvidenceRef` digests of immutable
evidence, and the contract version. A finished job's evidence never changes.

**Errors.** One `PortError` for every port. `Unavailable { applied }` separates a
failure that changed nothing (`Applied::No`) from one whose outcome is unknown
(`Applied::Unknown`); after the latter, reconcile by reading or by retrying with
the same key before issuing a new command, as the v1.0 recovery model requires.
`CursorExpired { oldest }` sends a replaying client to snapshot recovery.

**Versioning.** `CONTRACT` is 2.0. A port at `major.minor` serves a client that
needs the same major and an equal or older minor. 2.0 widened
`TransactionDefinition` from a change list to the manifest (#1847); a 1.0 client
could not state the new required fields, so the major moved. Event envelopes carry their own
`kind` and `schema`; payloads are opaque to the port.

## Compatibility suite

`continuum_ports::compat` drives a port only through its trait and returns the
first `Violation`, named by a stable check such as `integration.promote.stale`.
Run each suite against a fresh instance. Fixture needs are minimal: a repository
for Change and Event; for Transaction a repository and four distinct changes
published there (`TransactionFixture`), since a port may refuse unreadable
members; a query for Intelligence; a job spec for
Execution; and for Integration a ready group, a blocked group, the current target
and another revision.

`crates/continuum-ports/tests` runs every suite against in-memory reference
implementations, and runs faulty variants to show the suite catches leaked reads,
readiness treated as authority, unconditional appends and transaction reads that
lose a field.

## Adapters

`continuum-api` implements `ChangePort` for `ChangeApi` and passes the suite. It
maps the port key to a command-log key with `port_key`: `p1:` and the SHA-256 of
the principal and key, so principals never share a binding and `lookup` still
reconciles. Store and log failures during publish are `Applied::Unknown`; a
missing parent or dependency is `NotFound(Change)` and keeps its key, so the
same command succeeds once the reference is published. A read fails closed: an
object that is absent, unreadable, corrupt or names an unrepresentable repository
is `NotFound` to every caller, since its repository grant cannot be checked;
operators find damaged objects with `ChangeApi::verify` and `LocalChangeStore::scan`.

`continuum-transaction` implements `TransactionPort` for `Transactions` and passes
the suite (#1847). `Manifest::from_definition(repository, definition)` and
`Manifest::definition` convert losslessly; the repository is the call's. Define
checks authorization first, then the manifest rules (`Invalid`), then the store's
own order: key, expected version, readable member and required changes
(`NotFound` binds no key) and evidence reuse across memberships.

`continuum-intel` implements `IntelligencePort` for `Intelligence` and passes the
suite (#1837). The caller's scope is `Scope::granted(auth)`, the repositories it
holds `ReadIntelligence` on, never a caller-supplied list; `continuum-intel-mcp`
hosts build their `Scope` the same way. A query must name the snapshot's target
repository (another one is `Invalid`); a change outside the closure is
`NotFound`. One page at the hard caps is served, and `complete` is false when a
budget cut it, findings were withheld from the caller, a pair is classified
`Unknown`, or unknowns remain (for
example an unassessed interaction). Each conflict kind of a pair is one
`Finding::Conflict`; `ConflictClass` mirrors every `continuum_conflict::Kind`,
including `Unknown`. Deferred optionals, order steps and edge evidence have no
port finding in 1.0. Evidence is the closure identity, plus the assessment
identity when one is bound.

`continuum-journal` implements `EventPort` for `JournalEventPort` and passes the
suite (#1838); its stream, key and envelope mapping is in
[journal-v1.md](journal-v1.md).

`continuum-worker` implements `ExecutionPort` for `PoolPort` and passes the suite
(#1931): a task name resolves only through the host's catalog. Its rules, errors
and records are in [worker-v1.md](worker-v1.md#serving-executionport).

Not yet adapted: the integration domain.
