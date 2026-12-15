# Application attempts, schema 1

Implementation contract for Mill Board #906. It applies the v1.0 rule that a
published change is immutable and that every attempt to apply it onto an
integration base is a separate record with its own identity, expected base and
outcome. It amends no approved decision.

## Scope

`continuum-application` is a pure domain crate with no I/O. It models attempts
and their records; it does not apply anything. The applier is
`continuum-worktree` (#908), whose `Candidate` maps onto a `Report`. Out of
scope: persistence in the journal (#985), promotion authorization and the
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
