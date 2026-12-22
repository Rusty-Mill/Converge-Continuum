# Application attempts, schema 1

Implementation contract for Mill Board #906. It applies the v1.0 rule that a
published change is immutable and that every attempt to apply it onto an
integration base is a separate record with its own identity, expected base and
outcome. It amends no approved decision.

## Scope

`continuum-application` models attempts and their records; it does not apply
anything. The records are pure; only `Applications` does I/O, keeping them in
the shared journal (#1927). The applier is
`continuum-worktree` (#908), whose `Candidate` maps onto a `Report`. Out of
scope: promotion authorization and the
promotion operation (#910), and validation (M4).

## Lifecycle

```
Attempt::begin(closure, strategy, actor)      inputs fixed, identity known
  -> finish(observed_base, report)            consumed: immutable Application
       -> retry(policy, closure, actor)       new Attempt, new identity
```

An `Attempt` records:
- the repository,
- the exact `ClosureId`,
- the member change IDs in application (closure) order,
- the expected base, which is the closure's pinned target revision,
- the `Strategy` (name and tool version),
- the actor (`continuum_ports::Principal`),
- the attempt number (1 for a first attempt),
- `retry_of`, the attempt it retries.

`ApplicationId` is SHA-256 over these inputs, with the domain tag
`converge.continuum/application\0` and schema 1. Fields are length-prefixed. The
same inputs always give the same identity; a retry differs at least in attempt
number and causal link, so it never reuses one.

`finish` takes the authoritative base observed when applying and the applier's
`Report`:

| Report | Outcome |
| --- | --- |
| any, when the observed base differs from the expected one | `StaleBase { actual }`; the report is discarded |
| `Applied { tree, evidence }` | `Applied` with the candidate tree and evidence refs |
| `Conflicted(conflicts)` | `Conflicted`, sorted and de-duplicated; an empty list is refused |
| `Failed(reason)` | `Failed` |

An `Application` has no mutators: a finalized record never changes.

## Retries

`retry` builds a new attempt over a freshly resolved closure. It is refused when:
- the attempt applied (`AlreadyApplied`),
- the policy's `max_attempts` is reached (`AttemptsExhausted`),
- the new closure has other members or another repository (`MembersChanged`):
  source change IDs, and therefore their bytes, never change across retries,
- a stale or conflicted attempt is retried onto the same base (`SameBase`).
  A failed attempt may retry in place.

## Journal

`Applications` keeps finalized applications in the shared journal, one
`application.recorded` event (payload schema 1) per identity, on the stream
`application/<id hex>`. It borrows the journal for each call, like
`EvidenceStore` and `Authority`, so **the host that owns the journal writer
records an application once its attempt finishes**, whatever the outcome.
Nothing in this crate opens a journal.

`record` returns the event's sequence number, and:
- recording the same application again, also after a restart, writes nothing;
- another outcome for a recorded attempt is refused (`OutcomeConflict`): an
  attempt ends once;
- a retry is refused until the attempt it retries is recorded
  (`UnrecordedRetry`), so a lineage in the journal has no gaps;
- a record over the journal's 16 MiB body limit is refused whole.

The payload holds every input and the outcome, including the actor and the
failure reason. It has one encoding, given in `src/codec.rs`. On replay
the identity is computed again from the inputs. `load` accepts an event only if
it decodes, sits on the stream of that identity, is the first for it, and, for a
retry, follows a recorded attempt under the rules above (except
`max_attempts`, which is the caller's policy and is not recorded). Every other
event is listed in `rejected()` and does not stop the real one being recorded.

Limits: the closure is recorded by its ID, not its bytes. The identity covers the
inputs, not the outcome, so replay cannot tell a false outcome written by
someone with write access to the journal from a true one. Events carry no time.

`application.recorded` is a new kind on new streams; no existing event format
changed. A build without it skips the events and can append to the same journal
(checked with the build at 7f88e11).

## Not an application

An `Applied` outcome says only that the closure applied onto the expected base.
It grants no authority to promote, and it is not the state of a promotion. Both
belong to #910 and are recorded separately. A promotion must still re-check the
expected base atomically (`continuum_worktree::check_expected_base`).

## Mapping from the worktree adapter

From `continuum-worktree` as of PR #25:

| Adapter | Report |
| --- | --- |
| `Candidate.tree` | `Applied { tree, .. }` |
| `Candidate.git_version` | the `Strategy` tool version |
| `Error::Conflict { change, path, .. }` | `Conflicted` |
| any other `Error` | `Failed` |
| `check_expected_base` returns `Moved { actual }` | `finish(&actual, ..)` gives `StaleBase` |
