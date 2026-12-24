# Validation and evidence gate, schema 2

Implementation contract for Mill Board #909. It applies the specification's rule
that a candidate integrates only with complete, exact, durable validation
evidence, and that technical readiness is not authorization. It amends no
approved decision. It is built ahead of two of the card's prerequisites (see
[Provisional parts](#provisional-parts)).

## Scope

`continuum-validation` validates one candidate from `continuum-worktree`
([worktree-v1.md](worktree-v1.md)) for one applied attempt from
`continuum-application` ([application-v1.md](application-v1.md)). Out of scope:
- reusing or de-duplicating evidence across runs, and storing evidence records
  (#989, [validation-evidence-v1.md](validation-evidence-v1.md)),
- affected-scope selection (#990, [affected-scope-v1.md](affected-scope-v1.md)),
- promotion authorization (#988) and promotion (#910),
- planning which candidate to validate (#907).

## Inputs

`Inputs::bind(application, candidate, lock, requirements)` fixes every input.
It is refused with `NotApplied` unless the attempt's outcome is `Applied`, and
with `Mismatch(field)` unless the attempt and the candidate agree on repository,
expected base, closure, members (in order) and tree.

| Field | Bound value |
| --- | --- |
| `Application` | the `ApplicationId` of the applied attempt |
| `Repository`, `Base`, `Closure`, `Members`, `Tree` | the exact candidate |
| `Group` | the `GroupId` the candidate was materialized for, or none |
| `Lock` | path and SHA-256 of the dependency lock file in the candidate |
| `Toolchain` | a probe check and the exact trimmed stdout it must print |
| `Tools` | further probes pinned the same way (analyzers, test runners), in order |
| `Environment` | the complete process environment, sorted by name |
| `Policy` | the name and version of the policy the requirements come from |
| `Scope` | `Full`, or `Affected { plan }`: the digest of a #990 plan |
| `Checks` | name, argv and timeout of each required check, in order |
| `LogLimit` | the largest log one check may write |

`Inputs::in_group(provenance)` binds the group from a `continuum-group`
`Provenance`. It is refused with `Mismatch(Closure)` or `Mismatch(Members)`
unless the provenance names the bound closure and exactly the bound members in
order. A `GroupId` is content-addressed over every member's transaction ID,
version and manifest digest, so binding it binds the exact transaction and
group versions.

Build flags and configuration are not a separate field: they are part of a
check's argv or the environment, and both are bound.

`ValidationKey` is SHA-256 of the canonical encoding of these inputs: the
domain tag `converge.continuum/validation\0`, schema 2, then each field in
table order, length-prefixed (the group as a 0 byte, or a 1 byte and its 32
bytes). Schema 1 had no `Group` or `Tools`.
Equal keys mean equal inputs. Every field changes the key; the tests check each
one that has more than one value today.

## Running

`run(worktree, inputs, artifacts, cancel)` returns `Evidence` or an `Error`.

1. **Same candidate.** The worktree's candidate must match the inputs, otherwise
   `Mismatch(Repository | Base | Closure | Members | Tree)`. Nothing runs.
   The files are checked too, not only the record: Git compares the
   worktree's files as they are now (tracked and untracked, ignored files
   excepted) with the bound tree, and they must be the same, otherwise
   `Mismatch(Tree)`. This uses a private index, so nothing is written to the
   repository. A check may have left a repository of its own in the worktree,
   with configuration that names programs. So only Git commands that never
   enter a nested repository are used.
2. **Same lock.** The lock file in the worktree must exist and hash to the bound
   digest, otherwise `Mismatch(Lock)`.
3. **Same toolchain and tools.** Each probe, the toolchain's first, runs under
   the same rules as a check. Its trimmed stdout must equal the bound version,
   otherwise `Mismatch(Toolchain)` or `Mismatch(Tools)`. Output longer than the
   log limit never matches, so a prefix cannot pass.
4. **Checks.** Each check runs in the worktree root in order. The environment
   is cleared and only the bound one is set, so `PATH` and `HOME` must be bound
   if a check needs them. Stdin is closed. Stdout and stderr go to one log. The
   check runs in its own process group. Every 5 ms the runner tests the check's
   timeout, the cancel flag and the log size, and kills the process on any of
   them. The bounds also apply to an exit seen at a poll: a process that exited
   after its timeout, or after a cancel, is `TimedOut` or `Canceled`, never
   `Passed`. Once the check ends, its whole process group is killed, so a check
   leaves no process behind.
5. **Durable logs.** Each log, cut at the limit, is published by its SHA-256
   through `continuum_store::durable`: staged, fsynced, hard-linked without
   replacing anything, and the directory synced. If a file already exists under
   that digest, it is read back and must hold the same bytes, otherwise
   `CorruptArtifact`. Evidence is returned only after every log is durable. An
   I/O error returns no evidence.
6. **Unchanged candidate.** After each probe and after every check, before the
   next process starts, the worktree's tree is computed again. If a process
   changed the candidate's files, the run stops with `TreeChanged` and no
   evidence, so every check starts on the bound tree. This is a guarantee
   between processes. It is not a sandbox, and it proves nothing about writes
   a process makes and undoes while it runs.

A failed check does not stop the run, so every check is reported. A cancel
stops the run at the canceled check. Later checks then have no result. A cancel
set before the first check starts, including during the probe, is
`Error::Canceled` with no evidence.

| Status | Meaning |
| --- | --- |
| `Passed` | exited with success |
| `Failed { code }` | exited without success; `None` if ended by a signal |
| `TimedOut` | killed at its timeout |
| `Canceled` | killed, or not started, because of the cancel flag |
| `LogLimit` | wrote more than the limit; the log holds the first limit bytes |

`Evidence` holds the inputs, one `CheckResult` (name, status, log reference,
elapsed ms, CPU and memory usage) per check run, the runner's name and version, and start and finish
times in Unix ms. Its key is derived from its inputs, so the two cannot
disagree. The times and usage are provenance and are
bound into nothing ([resource-usage-v1.md](resource-usage-v1.md)). The same inputs
give equal inputs, statuses and log references in every run, as long as the
checks print the same bytes.

## The gate

`gate(required, evidence, artifacts)` is pure apart from reading logs through the
`Artifacts` port. It returns `Ready { key }` or the first `Refusal`, in this
order:

1. `NoEvidence`: no evidence was offered.
2. `Mismatch(field)`: the evidence is for other inputs. The first differing
   field is named in the table order above.
3. For each required check, in order:
   - `Missing`: no result (the run was canceled earlier),
   - `LogUnreadable`, `LogMissing` or `LogCorrupt`: the log cannot be read, is
     gone, or does not hold the bytes and length the evidence names,
   - `NotPassed { status }`: any status other than `Passed`.

Passing evidence for one change can never stand in for a group. A group's
candidate has another closure, members and tree, so its attempt has another
`ApplicationId`, and the gate refuses with `Mismatch(Application)`.

`Ready` is technical readiness only. It holds a key, not a capability. A
promotion still needs authorization (#988) and an atomic expected-base check
(`continuum_worktree::check_expected_base`, then #910).

## Provisional parts

- `Scope::Affected` binds a plan digest; what the plan selects is #990's
  ([affected-scope-v1.md](affected-scope-v1.md)).
- Recording and reuse are #989's: see
  [validation-evidence-v1.md](validation-evidence-v1.md).

## Limits

- Bounds are wall-clock time and log size. CPU time and memory
  (`continuum_ports::Limits`) are measured but not enforced. The checks are not sandboxed:
  they run as the caller's user and can reach the network and the file system.
- The process group is killed with `kill -KILL -- -<pid>` on Unix. A process
  that starts its own session or process group escapes this. On other
  platforms only the check's own process is killed.
- Ending the group after a normal exit happens just after the check's process
  is reaped. In that window the group ID could, in principle, be reused if no
  member of the group is left.
- Ignored files (per the candidate's `.gitignore`) are not compared with the
  tree, so build output such as `target/` may exist. An ignored file that a
  check reads as input is not bound.
- Logs are kept forever. Retention is not set here.
