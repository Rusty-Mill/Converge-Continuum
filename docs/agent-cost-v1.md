# Agent cost per change, version 1

Implementation contract for Mill Board #1929. It records what an agent says it
spent (model, tokens, money) to produce or rework one exact change, and reports
it in telemetry. It amends no approved decision.

Code: `crates/continuum-cost` (the report, its event and the recorder) and
`crates/continuum-telemetry` (`src/cost.rs`). Related contracts:
[telemetry-v1.md](telemetry-v1.md), [journal-v1.md](journal-v1.md) and
[canonical-change-v1.md](canonical-change-v1.md).

## Source and trust level

**The source is the agent's own report.** The agent, or the harness that runs
it, states its spend through the host. Its trust level is *reported*: the host
authenticated who said it, and nothing checked the numbers. No value from this
source is ever labelled measured.

Sources considered and not used:

| Source | Why not |
| --- | --- |
| Mill Board's spend record (`lel_spend`) | It holds `{id, spent, budget}` per claim of a board task: no model, no tokens and no change ID. Reading it needs the board's `inbox_read` capability, which agents do not hold |
| Agent session transcripts | They hold prompts and tool output, which must not enter the journal |
| Provider billing | Out of scope for the card, and not split by change |

A measured source, such as a gateway that all model calls pass through, would be
another event kind with its own metrics, so the two are never pooled.

## Report

| Field | Values |
| --- | --- |
| Change | a change ID. It is derived from content, so it names one exact revision |
| Purpose | `produce`, or `rework` of an earlier revision into this one |
| Model | a name from the host's list, or not known |
| Tokens | uncached input, output, cache read and cache write; each a number or not known. They are disjoint: an agent whose provider counts cached tokens as input subtracts them |
| Cost | millionths of a US dollar, or not known |

Each number is at most 10^12. A stated zero is a zero; "not known" is stored as
such. **Reports add up**, so an agent sends one per run and model and never
repeats spend that is already in another report.

## Recording

`Recorder::record(journal, changes, auth, key, report)` checks, in order:

1. Numbers in range and the model on the host's list, else `Invalid`.
2. The change exists and the caller may read it (`ReadChanges`), else
   `NotFound`, as for any unreadable change.
3. `AppendEvents` on the change's repository, else `Forbidden`.
4. The key: the same report again returns the first receipt with
   `replayed: true`; another report is `IdempotencyConflict`.

A refused report writes nothing. The reporter is the authenticated principal,
never a field of the report.

### Event

Kind `agent-cost.reported`, payload schema 1, stream `agent-cost/<change digest
hex>`. Big endian, strict, one encoding per report:

```
u16 length + reporter
u16 schema, u8 hash, 32-byte digest     change ID
u8 purpose                              1 produce, 2 rework
u8 length + model                       length 0: not known
5 x (u8 0 | u8 1 + u64)                 input, output, cache read, cache write, cost
```

It is a new kind on its own streams, so builds that predate it skip it. An
agent cannot write one through the `events_publish` tool: events published
there are always stored under the kind `port.event`.

## No prompts or secrets

The report has no free-text field. The one text an agent chooses that is
stored, the model name, must be on the list the host configured, and a refusal
does not repeat it. The idempotency key is stored only as a hash. What is left
is numbers, enumerations, a content hash and the authenticated principal's
name. `no_prompt_text_or_secret_reaches_the_journal` tries a prompt and a
token-like string in each and searches the journal's files for them.

## Telemetry

Five metrics, role `cost`: `reported_input_tokens`, `reported_output_tokens`,
`reported_cache_read_tokens`, `reported_cache_write_tokens` and
`reported_cost`. Values are `reported`, not `measured`. Each observation covers
one change, purpose and model, sums that group's reports and cites every event.

Missing is never zero:

| Label | When |
| --- | --- |
| `not_reported` | the change is a member of a journaled transaction and no agent reported on it, or no report in the group states this number |
| `partly_reported` | only some reports in the group state it, so a sum would read as a total |

A cost event that does not decode is listed in the snapshot's `rejected`.

## Limits

- Nothing calls the recorder yet. A host that runs agents must call it with the
  journal it holds; there is no MCP tool for it.
- An agent can understate, overstate or not report. The numbers are for reading,
  and nothing schedules, gates or bills on them.
- A published change that is in no transaction and has no report does not
  appear: publications are not journaled.
- A model that is not on the host's list must be reported as not known.
- Reports are final. There is no correction or retraction event.

## Tests

`crates/continuum-cost/tests/record.rs`: binding to change and reporter across a
reopen, retry and key reuse, each refusal writing nothing, no prompt or secret on
disk, and forged streams and schemas. Unit tests cover the encoding.
`crates/continuum-telemetry/tests/cost.rs` follows real changes and a real
transaction through reports to observations.
