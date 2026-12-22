# Validation evidence records and exact reuse, payload schema 2

Implementation contract for Mill Board #989. It applies the specification's
rules that validation evidence is immutable and bound to exact inputs, that
equivalent requests share one run, and that immutable artifacts are durable
before anything references them. It amends no approved decision.

Code: `crates/continuum-validation` (`src/store.rs`, `src/coalesce.rs`, and
the `Group` and `Tools` inputs in `src/inputs.rs`). Contract of the runner and
gate: [validation-v1.md](validation-v1.md). Storage:
[journal-v1.md](journal-v1.md).

## Scope

In: the equivalence key's remaining inputs (integration group, analyzer and
test tool versions), durable evidence records in the shared journal, exact
reuse of recorded evidence, and coalescing of equivalent requests in flight
in one process.

Out: a distributed cache or cross-process coalescing, retention or deletion
of evidence or logs, affected-scope selection (#990), and any equivalence
other than byte-identical inputs. No new third-party dependency.

## Equivalence

Two requests are equivalent only if their canonical input encodings are
byte-identical (see [validation-v1.md](validation-v1.md#inputs)): applied
attempt, repository, base, closure, members in order, tree, group, lock file
digest, toolchain, tools, complete environment, policy, scope, checks (name,
argv, timeout) and log limit. The `ValidationKey` is SHA-256 of that encoding.
Reuse compares the stored encoding byte for byte as well as the key, so it
does not rest on the hash alone. No input is normalized and nothing is
inferred to be "close enough".

## Records

`EvidenceStore` is a projection over the shared journal. Like
`continuum-authority`, it borrows the journal per call (`&Journal` to read,
`&mut Journal` to write), so one journal writer serves every projection; each
call first catches up by replay.

`record(journal, logs, evidence)`, in order:

1. The evidence is complete: one result per required check, in check order,
   and no `Canceled` status. Otherwise `Incomplete` and nothing is written. A
   canceled or cut-short run is evidence of nothing.
2. Each log is read from the run's artifact directory and must hold the bytes
   and length the evidence names (`LogMissing`, `LogCorrupt`,
   `LogUnreadable`).
3. Each log is stored in the journal's artifact store (publish-once, synced).
4. One event is appended: kind `validation.evidence`, payload schema 2, on
   stream `validation/<key hex>`, expected version Any, referencing every log
   artifact. The journal itself refuses the commit unless every referenced
   artifact is stored and verifies.

So no record exists before its logs are durable. The command key is `ve1:`
and SHA-256 of `converge.continuum/validation-record\0` and the payload:
recording the same evidence again is a journal replay and writes nothing.

Payload, big endian:

| Field | Encoding |
| --- | --- |
| Inputs | u32 length and the canonical input encoding |
| Runner | u16 length and text (name and version) |
| Started, finished | u64 Unix ms each |
| Results | u32 count, then per check: u16 length and name; status; 32-byte log SHA-256; u64 log length; u64 elapsed ms; 32-byte journal artifact ID; usage |

Status is a u8: 0 Passed, 1 Failed by a signal, 2 Failed followed by an i32
exit code, 3 TimedOut, 4 Canceled, 5 LogLimit.

Usage is a u8 peak kind (0 none, 1 ProcessResident, 2 JobCommitted), then a
reading of CPU microseconds and one of peak bytes. A reading is a 0 byte and a
u64 above zero, or one byte for the reason it is missing: 1 NotRun,
2 NotRecorded, 3 Unsupported, 4 Killed, 5 BelowRunner, 6 BelowResolution,
7 Refused ([resource-usage-v1.md](resource-usage-v1.md)). Schema 1 is the same
payload without usage. It is no longer written, but it is still read and
reused, with usage `NotRecorded`. A reader that knows only schema 1 rejects
schema 2 records and validates again.

Decoding is strict. On replay
an event is admitted only if its schema is 1 or 2, it decodes, its stream is the
key of its own inputs, and it references every log it names; any other
`validation.evidence` event is listed by `rejected()` and never used.

Each record keeps result, log digests and lengths, artifact IDs, the runner
and its start and finish times. The times and usage are
provenance; they are in the payload but not in the key.

`runs()` lists every admitted record with its sequence number and schema, for
reporting such as telemetry.

## Reuse

`reusable(journal, inputs)` returns the latest record for exactly `inputs`
that passed every required check and whose every log is present in the
journal and verifies, or `None`. Records that failed, timed out or hit the
log limit stay recorded but are not reused: a later request runs again.
Records with a missing or corrupt log are skipped. An I/O error is returned,
not treated as a miss.

`latest(journal, inputs)` returns the latest complete, intact record for
exactly `inputs` whether or not it passed, for reporting outcomes such as the
#990 comparison of affected and full runs. It is never a basis for reuse or
readiness.

`logs(journal)` reads recorded logs from the journal's artifacts for the gate.
A corrupt artifact reads as bytes that cannot verify, so the gate reports
`LogCorrupt`; an absent one is `LogMissing`. The view holds a read-only
artifact handle, not the journal, so it passes straight to
`Promotions::prepare`, which needs the journal mutably. It reads and verifies
from disk on every call and keeps no copy. It covers records the store had
caught up with when `logs` was called.

## Coalescing

`Coalescer` is an in-memory registry of keys being validated in this process.
`join(key)` returns `Lead` to the first caller and `Follow` to every other
caller until the leader ends. `Lead::finish(evidence)` hands recorded evidence
to every follower. Dropping a `Lead` without finishing (an error or a panic)
gives followers `None`, and they join again: they never receive a failed
leader's result as success.

`obtain(coalescer, journal, store, logs, inputs, run)`:

1. Join. A follower waits and returns `Shared(evidence)` if the leader
   finished, else joins again.
2. The leader reuses a passing, intact record: `Reused(evidence)`.
3. Otherwise it calls `run`. Evidence for other inputs is refused
   (`Mismatch(field)`) and not recorded. The evidence is recorded, and only
   then handed to followers: `Ran(evidence)`.

Waiters therefore share the leader's result whether it passed or failed;
later requests reuse only passing records. Locks are taken journal first,
then store, and neither is held while `run` runs.

## Restart

Nothing about in-flight runs is durable. After a restart the coalescer is
empty, and the store rebuilds from the journal, which holds only recorded,
complete evidence whose logs were durable before the commit. A run that was in
flight at the crash left no record, so the next request runs again. A crash
after the logs were stored but before the event leaves unreferenced
artifacts, which the journal's `verify()` reports; no evidence points at them.

## Tests

`tests/evidence.rs` uses real candidate worktrees, a real journal and real
processes:

- reuse across a restart, with results, digests, provenance and times equal,
  and the gate passing on journal-held logs;
- an independent negative case for every input with more than one value
  today: application, candidate (closure, members, tree), group and group
  version, lock, toolchain, tool version, environment, policy, build flag,
  command timeout, added test, log limit and affected scope;
- group binding refuses another closure or member order;
- a tool version mismatch runs nothing;
- failed evidence recorded but not reused; canceled evidence not recorded;
- missing or corrupt run logs: no event written; missing or corrupt journal
  logs: not reused and refused by the gate;
- duplicate record writes once;
- schema 1 evidence is still reused, and a payload under the wrong schema
  number is rejected;
- six concurrent equivalent requests run once and share one result; a later
  request reuses; other inputs run separately;
- a failed or canceled leader gives waiters nothing and they run again;
- a run returning evidence for other inputs is refused and not recorded.

## Limits

- Coalescing is per process. Two processes cannot open one journal (it is
  locked), so a second process cannot record into it anyway.
- No retention: records and logs are kept forever, as in the journal.
- Reuse trusts that a check's result depends only on the bound inputs. What
  the checks can reach but the inputs do not bind (network, ignored files,
  CPU and memory limits; see [validation-v1.md](validation-v1.md#limits)) can
  make two runs over equal inputs differ.
- A failure is never reused, so a deterministic failure runs again on each new
  request that is not in flight at the same time.
