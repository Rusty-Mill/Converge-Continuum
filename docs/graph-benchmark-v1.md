# Graph correctness and update cost, v1

Mill Board #905 (M2). This is an acceptance suite and a benchmark for the core
graph index in `crates/continuum-graph` ([contract](graph-v1.md)) and the
impact queries over it in `crates/continuum-impact`
([contract](impact-queries-v1.md)). It runs
independently of any MCP or port delivery. It does not satisfy the historical
moving-mainline replay gate, which belongs to #992.

## Scope

This covers the core graph (apply, retract, re-observation, traversal and the
text dump) and the graph queries of #903 (`impact` and `related`). The
closure queries (`dependencies`, `order`) read a resolved closure, not the
graph, and are covered by #984's tests. Both crates share one workload
generator and one reporting module under `crates/continuum-graph/tests/support`;
`continuum-impact` includes them by path, so no crate gains a dependency.

## Workloads

`crates/continuum-graph/tests/support/workload.rs` generates deterministic
workloads from a shape and a seed with a fixed LCG. It needs no RNG
dependency.

- **Changes:** published changes. Nine in ten extend the previous change,
  which builds long ancestry chains. A third declare a required dependency on a
  random earlier change. Each touches up to three files, and actors and work
  items repeat.
- **Component observations:** one per component, with `ComponentOf`, `Owns` of
  every file, and `UsesComponent` to the next component (`Observed`) plus one
  chosen by the seed (`Inferred`). The ring makes the dependency graph cyclic.
- **Test observations:** one per component, covering the component
  (`Observed`) and its first file (`Inferred`).

| Shape | Components | Files per component | Changes |
| --- | --- | --- | --- |
| small | 20 | 10 | 200 |
| medium | 100 | 40 | 2,000 |
| large | 200 | 100 | 10,000 |

## Acceptance suite

`crates/continuum-graph/tests/scale.rs` runs on every `cargo test`. It uses the
small shape, and a 1,000-change batch for the large-batch case. It checks:

- **Cold versus incremental:** shuffled incremental apply adds every fact once
  and equals a cold rebuild, graph and text dump alike, across seeds.
- **Retract and reapply:** retracting half the facts equals a rebuild of the
  rest, and reapplying them in a new order restores the original graph.
- **Stale edges:** ten rounds of re-observation at new revisions, with new
  dependency choices, replace every observation. The result equals a rebuild
  of the final facts, and some first-round dependency edge is gone.
- **Optional enrichment:** retracting every observation leaves exactly the
  graph of the changes.
- **Cycles:** traversal over the cyclic `UsesComponent` graph terminates in
  every direction and reaches each component exactly once. Depth never
  decreases, and each node's edge joins it to a node one level earlier.
- **Deterministic ordering:** a bounded, truncated traversal gives identical
  results whatever order the facts were applied in, and it and the graph's
  text dump match digests pinned for seed 905 (64-bit FNV-1a), so a platform
  or toolchain that orders differently fails rather than agreeing with itself.
- **Large batch:** a 1,000-change, 4,000-file batch adds every fact, holds
  exactly the expected changes, components, tests and files, and rebuilds
  identically from reversed input.

`crates/continuum-impact/tests/scale.rs` checks the queries on the small shape:

- **Order independence:** `impact` and `related` for every tenth change give
  equal answers on a cold rebuild and on a shuffled incremental build.
- **Stale edges:** every observed step is `Current` at the observation's
  revision. After components are re-observed at a later revision, every
  component step (`Owns`, `UsesComponent`) is `Current` and every test step
  (`Covers`) is `Stale` at the earlier revision.
- **Cycles:** impact through the cyclic `UsesComponent` ring terminates, reports
  each node once and reaches every component.
- **Limits:** a tight node limit sets `truncated` on both queries and caps each
  answer at exactly the limit.

## Benchmark

```sh
cargo run --release --locked -p continuum-graph --example graph_bench -- small|medium|large
cargo run --release --locked -p continuum-impact --example impact_bench -- small|medium|large
```

The output is `key=value` lines: environment (OS, architecture, CPUs, profile,
`rustc`, `git describe --dirty`, seed, shape), workload size, wall time per
operation, and resident memory from `/proc/self/status` on Linux.

`graph_bench` checks every mutation against a cold rebuild of the facts it
should leave, reverse dependencies by count, and the bounded neighborhood
against a shuffled build and its node limit. `Graph::rebuild` is a sequential
`apply`, so cold rebuild and incremental apply run the same code and differ
only in input order. The timed build applies the fact list by reference, so
the input stays alive across both memory readings.

`impact_bench` times `impact` and `related` for 100 changes spread over the
workload, at an interactive bound (depth 8, at most 256 nodes) and effectively
unbounded (depth 64). Every answer is checked for build-order independence,
and every unbounded `impact` must reach every component, which the ring
guarantees. A failed check exits non-zero instead of reporting a time.

Neither bench runs in CI, which only builds them; their checks run when someone
runs them. The acceptance suites above are what CI enforces.

### Results

These are single runs, so treat them as indicative rather than statistical.
They used the release profile, rustc 1.99.1, Linux x86_64 with 4 CPUs, a
shared cloud container, with seed 905, on clean trees. The build rows and
memory are from 70d4b32; the other rows are from d547bfa (the operations they
time are unchanged since).

| Measure | small | medium | large |
| --- | --- | --- | --- |
| Facts (changes + observations) | 240 | 2,200 | 10,400 |
| Nodes / edges | 698 / 2,130 | 8,258 / 24,068 | 40,458 / 118,907 |
| Cold rebuild (in-order apply) | 7.1 ms | 128 ms | 687 ms |
| Incremental apply, shuffled | 4.9 ms | 89 ms | 729 ms |
| Per fact, incremental | 21 µs | 40 µs | 70 µs |
| Re-observe every component (replace) | 2.3 ms | 32 ms | 161 ms |
| Per re-observation | 114 µs | 320 µs | 805 µs |
| Retract every observation | 0.9 ms | 13 ms | 61 ms |
| Reverse dependencies, unbounded | 0.06 ms | 0.8 ms | 4.6 ms |
| Neighborhood, depth 4, at most 10,000 nodes | 2.1 ms (all 698) | 44 ms (all 8,258) | 41 ms (truncated) |
| Text dump | 8.4 ms (0.7 MB) | 88 ms (8 MB) | 439 ms (40 MB) |
| Resident growth during the build | 6.8 MiB | 80 MiB | 395 MiB |
| Process peak | 36 MiB | 390 MiB | 1.9 GiB |

| Query (per call, 100 samples) | small | medium | large |
| --- | --- | --- | --- |
| `impact`, depth 8 / 256 nodes | 0.24 ms (7 truncated) | 1.3 ms (98 truncated) | 2.1 ms (100 truncated) |
| `impact`, unbounded | 0.36 ms | 2.0 ms | 4.3 ms |
| Mean interfaces reached, unbounded (dependents excluded) | 42 | 203 | 403 |
| `related`, depth 8 / 256 nodes | 0.31 ms | 0.86 ms | 1.7 ms (100 truncated) |
| `related`, unbounded | 0.29 ms | 0.99 ms | 3.3 ms |
| Mean related changes, unbounded | 75 | 177 | 444 |

Means are rounded down. The process peak includes the benchmark's own copies:
the fact list, the timed input, a shuffled copy, several graph clones used for
checks, and the dump strings. The growth during the build, with the input held,
is the closest figure to the graph's own size: about 3.4 KiB per edge at the
large shape. It is resident memory, so it also counts allocator slack, and it
is an estimate, not an exact footprint.

## Findings and limits

- **Memory:** this is the main cost. Every edge stores its full endpoint
  `NodeId`s in the edge map and in both adjacency maps, plus the fact's own
  assertion, and keys are owned `String`s. Interning node identities would cut
  this substantially. That is a design change to #900's index, so it is only
  noted here.
- **Per-fact cost:** this grows with size in these runs (BTreeMap depth and
  clone cost). In-order and shuffled builds run the same code; which is faster
  varied between runs, so the difference is not a finding. A
  re-observation costs in proportion to the edges it replaces (about 13, 43
  and 100 per component at the three shapes), because replacement retracts
  and reinserts the whole statement.
- **Traversal:** it is cheap. A bounded neighborhood is capped by its node limit,
  and `truncated` reports when the limit binds.
- **Queries:** on these workloads a query took a few milliseconds at the large
  shape. That is an observation about these runs, not a cost model: graph size
  and answer size both grow between shapes, and `related` builds its whole
  candidate set before applying `max_nodes`, so a capped answer does not cap
  its cost. At the large shape the interactive bound truncated every answer;
  callers that need the complete answer must raise the limits, and `truncated`
  tells them so.
- **Text dump:** it is linear but large (about 340 bytes per edge). It is
  meant for fixtures, not storage.
- **Not covered:** persistence and checkpoints (#985), concurrent access, and
  real repository history. The workloads are synthetic. Timings come from one
  run on a shared container, with no warmup or repetition statistics, and
  memory is reported only on Linux. The shared support modules are included by
  `#[path]`, so an includer of `report.rs` also declares `mod workload`.
