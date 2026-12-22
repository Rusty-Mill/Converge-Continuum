# Resource usage of validation checks, version 1

Implementation contract for Mill Board #1928. Each check the validation runner
starts records the CPU time and peak memory it used. It amends no approved
decision. Nothing here enforces a limit, sandboxes a check, or enters the
validation key.

Code: `crates/continuum-usage` (measurement), `crates/continuum-validation`
(`CheckResult::usage` and the record), `crates/continuum-telemetry`
(`src/live.rs`). Related contracts: [validation-v1.md](validation-v1.md),
[validation-evidence-v1.md](validation-evidence-v1.md) and
[telemetry-v1.md](telemetry-v1.md).

## What is measured

| | Linux | Windows |
| --- | --- | --- |
| Source | `wait4` when the check is reaped | a job object the check is put in right after it starts |
| CPU | user and kernel time | user and kernel time |
| Processes | the check and every descendant that was waited for, directly or through its parent | every process in the job, waited for or not |
| Peak memory | `ProcessResident`: largest resident set of any **one** process | `JobCommitted`: most memory **all** processes had committed at once |

The two peaks count different things and are never compared or pooled. On
other platforms checks run as before and both values are missing.

## Missing values

A reading is a value above zero or a reason. The type cannot hold a measured
zero, and the record refuses one.

| Reason | Telemetry label | When |
| --- | --- | --- |
| `NotRun` | `not_run` | the run was canceled before the check started |
| `NotRecorded` | `not_recorded` | the record is schema 1, from before this contract |
| `Unsupported` | `unsupported_platform` | neither Linux nor Windows |
| `Killed` | `killed` | Linux: a signal ended the check, including the runner's own kill at a timeout, cancel or log limit. Descendants it had not waited for are uncounted, so the total would be too low |
| `BelowRunner` | `below_runner` | Linux, peak only: see below |
| `BelowResolution` | `below_resolution` | the system reported zero |
| `Refused` | `refused_by_os` | the system would not account for the check, for example because it ended before it could be put in the job |

**`BelowRunner`.** Until a new process execs, it runs on its parent's memory,
and Linux keeps that peak in the child's `ru_maxrss`. A small check started by
a runner that once held 300 MiB therefore reports about 300 MiB. The runner
reads its own peak (`VmHWM`) just after the spawn and accepts only a peak more
than an eighth above it; the margin covers the kernel's approximate counters.
Heavy checks such as builds clear this easily. Small ones do not, and are
reported as unknown.

## Dependencies

std reaps a child without its usage, so each platform needs raw system calls:

- `libc` on Linux, already locked through `sha2`, for `wait4`;
- `windows-sys` on Windows (new, with `windows-link`), Microsoft's bindings,
  for four job object functions. Hand-written declarations would avoid it at
  the price of maintaining the structure layouts here.

Both are bindings only. `continuum-usage` holds all the `unsafe`, so
`continuum-validation` still forbids it.

## Limits

- Linux: a descendant left running when the check exits normally, or one whose
  parent never waited for it, is not counted, and nothing marks that.
- Windows: a process the check starts before it is put in the job is not
  counted. That window is the time between two system calls. Descendants that
  outlive the check count up to the moment it is reaped.
- The toolchain and tool probes, preparing the worktree and hashing its tree
  are not checks and are not measured.
- Values are provenance. Two runs over equal inputs use different amounts, and
  no gate, reuse decision or scheduler reads them.

## Tests

`crates/continuum-usage/tests/usage.rs` measures real children of known size,
directly and through a grandchild, a failing child, a killed child and (Linux)
a child smaller than its runner. `continuum-validation` tests the readings of
real checks, the codec, and that schema 1 evidence is still reused.
`crates/continuum-telemetry/tests/usage.rs` follows a real run from the runner
through the journal to its observations.
