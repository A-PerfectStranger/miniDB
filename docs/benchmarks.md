# miniDB performance measurements

[English guide](../README.md) · [Guía en español](../README.es.md)

These measurements compare [the original implementation](https://github.com/A-PerfectStranger/miniDB/commit/a30b24906e5a192b7f52639002b12afc81b86a01) with the changes in this branch. The [workload](../examples/benchmark.rs) is unchanged. Each cell shows the **median elapsed time in milliseconds for the whole batch**. Lower is faster.

| Workload | Original | Updated |
| --- | ---: | ---: |
| Insert 10,000 rows in one transaction | 29.36 | 18.36 |
| Build an index on age | 13.89 | 5.29 |
| 500 equality queries, sequential scan | 572.45 | 407.15 |
| 500 equality queries, index scan | 14.31 | 12.52 |
| 200 range queries, sequential scan | 309.70 | 245.02 |
| 200 range queries, index scan | 13.44 | 13.00 |
| 1,000 unfiltered counts | 3.17 | 2.98 |
| 500 primary key lookups | 0.93 | 0.88 |
| 500 indexed queries with `LIMIT 5` | 1.13 | 1.08 |

## Method

On a Linux x86-64 cloud machine with Rust 1.101.0, we compiled both revisions using the repository's release profile. We alternated the two binaries for seven pairs of runs, starting each pair with the original. Each process created its own temporary database. The benchmark includes SQL parsing and execution, excludes compilation and checks the total number of rows returned by each pair of sequential and indexed scans.

The strongest changes were in index construction, bulk insertion and sequential scans. Individual timings varied. For example, the updated batch of 500 primary key lookups took between 0.80 and 10.30 ms. Differences of a few percent on these short runs are inconclusive. The test uses a warm cache and one client. Applications with larger working sets or frequent individual commits should measure their own workloads.

## Repeat the comparison

Use a separate checkout for each revision. In each checkout run

```sh
cargo build --release --locked --example benchmark
```

Alternate the two copies of `target/release/examples/benchmark` on the same machine. Keep the filesystem, Rust toolchain and build settings fixed. Compare medians for the same workload and check the output for timing units.
