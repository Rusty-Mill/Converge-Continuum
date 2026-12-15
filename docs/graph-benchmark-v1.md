# Graph correctness and update cost, v1

Mill Board #905 (M2). This is an acceptance suite and a benchmark for the core
graph index in `crates/continuum-graph` ([contract](graph-v1.md)). It runs
independently of any MCP or port delivery. It does not satisfy the historical
moving-mainline replay gate, which belongs to #992.

## Scope

This covers the core graph: apply, retract, re-observation, traversal and the
text dump. The impact and integration-order queries of #903 were not on main
when this was written, so they are not benchmarked here. Adding them is a
follow-up that reuses the same workloads.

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

`tests/scale.rs` runs on every `cargo test`. It uses the small shape, and a
1,000-change batch for the large-batch case. It checks:

- **Cold versus incremental:** shuffled incremental apply equals a cold rebuild,
  graph and text dump alike, across seeds.
- **Retract and reapply:** retracting half the facts equals a rebuild of the
  rest, and reapplying them in a new order restores the original graph.
- **Stale edges:** ten rounds of re-observation at new revisions, with new
  dependency choices, replace every observation. The result equals a rebuild
  of the final facts, every edge keeps an origin, and every origin is a
  present fact.
- **Optional enrichment:** retracting every observation leaves exactly the
  graph of the changes.
- **Cycles:** traversal over the cyclic `UsesComponent` graph terminates in
  every direction and reaches each component exactly once. Depth never
  decreases, and each node is explained by the edge that reached it.
- **Deterministic ordering:** a bounded, truncated traversal gives identical
  results whatever order the facts were applied in.
- **Large batch:** a 1,000-change, 4,000-file batch rebuilds identically from
  reversed input.

## Benchmark

```sh
cargo run --release --locked -p continuum-graph --example bench -- small|medium|large
```

The output is `key=value` lines: environment (OS, architecture, CPUs, profile,
`rustc`, Git head, seed), workload size, wall time per operation, and resident
memory from `/proc/self/status` on Linux. Each timed result is checked against
a cold rebuild, and the run exits non-zero if one differs.

### Results

These are single runs, so treat them as indicative rather than statistical.
They used the release profile, rustc 1.99.1, Linux x86_64 with 4 CPUs, a
shared cloud container, at main ba81b6c with seed 905.

| Measure | small | medium | large |
| --- | --- | --- | --- |
| Facts (changes + observations) | 240 | 2,200 | 10,400 |
| Nodes / edges | 698 / 2,130 | 8,258 / 24,068 | 40,458 / 118,907 |
| Cold rebuild | 9.4 ms | 110 ms | 639 ms |
| Incremental apply, shuffled | 7.0 ms | 104 ms | 801 ms |
| Per fact, incremental | 29 µs | 47 µs | 77 µs |
| Re-observe every component (replace) | 1.3 ms | 21 ms | 136 ms |
| Per re-observation | 63 µs | 215 µs | 678 µs |
| Retract every observation | 0.5 ms | 9.2 ms | 46 ms |
| Reverse dependencies, unbounded | 0.04 ms | 0.5 ms | 3.2 ms |
| Neighborhood, depth 4, at most 10,000 nodes | 1.2 ms | 28 ms | 29 ms (truncated) |
| Text dump | 5.4 ms (0.7 MB) | 61 ms (8 MB) | 311 ms (40 MB) |
| Resident growth from the rebuild | 7 MiB | 80 MiB | 395 MiB |
| Process peak | 36 MiB | 390 MiB | 1.9 GiB |

The process peak includes the benchmark's own copies: the fact list, a
shuffled copy, several graph clones used for checks, and the dump strings. The
cost of the graph itself is the growth from the rebuild, about 3.4 KiB per
edge at the large shape.

## Findings and limits

- **Memory:** this is the main cost. Every edge stores its full endpoint
  `NodeId`s in the edge map and in both adjacency maps, plus the fact's own
  assertion, and keys are owned `String`s. Interning node identities would cut
  this substantially. That is a design change to #900's index, so it is only
  noted here.
- **Per-fact cost:** this grows slowly with size (BTreeMap depth and clone
  cost), and incremental apply stays close to cold rebuild. A re-observation
  costs in proportion to the edges it replaces, about 100 here, because
  replacement retracts and reinserts the whole statement.
- **Traversal:** it is cheap. A bounded neighborhood is capped by its node limit,
  and `truncated` reports when the limit binds.
- **Text dump:** it is linear but large (about 340 bytes per edge). It is
  meant for fixtures, not storage.
- **Not covered:** queries from #903, persistence and checkpoints (#985),
  concurrent access, and real repository history. The workloads are
  synthetic. Timings come from one run on a shared container, with no warmup
  or repetition statistics, and memory is reported only on Linux.
