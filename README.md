<div align="center">

```text
                 _       _ ____  ____
     _ __ ___   (_)_ __ (_)  _ \| __ )
    | '_ ` _ \  | | '_ \| | | | |  _ \
    | | | | | | | | | | | | |_| | |_) |
    |_| |_| |_| |_|_| |_|_|____/|____/
```

### The X-Ray Relational Database Engine in Pure Rust

**Zero external dependencies · 4 KiB Slotted Pages · On-Disk B+ Trees · LRU Buffer Pool · WAL + CRC32 Crash Recovery**

[![CI](https://github.com/A-PerfectStranger/miniDB/actions/workflows/ci.yml/badge.svg)](https://github.com/A-PerfectStranger/miniDB/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/A-PerfectStranger/miniDB)](https://github.com/A-PerfectStranger/miniDB/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-2024%20%7C%200%20Deps-orange.svg)](Cargo.toml)

<br/>

![miniDB Interactive Terminal Demo](docs/demo.gif)

</div>

---

## Why miniDB?

**miniDB** is a single-file relational database engine written **100% from scratch in pure Rust** (`std` only — literally **zero crates** in `Cargo.toml`). Every layer is hand-crafted and transparent: SQL lexer, recursive-descent parser, query planner, zero-clone executor, 4 KiB slotted pages, on-disk B+ Trees, bounded LRU buffer pool, and CRC32-verified Write-Ahead Logging.

What makes **miniDB** unique is its built-in **Live X-Ray Mode**: directly from the SQL prompt, you can inspect the physical 4 KiB pages inside your `.db` file (`.pages`), render your on-disk B+ Tree structure in ASCII (`.btree`), and watch the LRU buffer pool hit rate in real time (`.stats`).

---

## Quick Install

### One-Command Install (Linux & macOS)

```bash
curl -fsSL https://raw.githubusercontent.com/A-PerfectStranger/miniDB/main/install.sh | sh
```

### Download Prebuilt Binaries

Download standalone binaries for Linux, macOS, and Windows from [**GitHub Releases**](https://github.com/A-PerfectStranger/miniDB/releases).

### Install via Cargo

```bash
cargo install --git https://github.com/A-PerfectStranger/miniDB
```

---

## Usage

```bash
# Open or create a persistent database interactively
minidb database.db

# Execute a .sql script file directly (no interactive prompts, proper exit codes)
minidb database.db schema.sql
minidb database.db -f queries.sql

# Open an ephemeral in-memory database (or run a standalone .sql script)
minidb
minidb demo.sql
```

---

## Key Features

- **Full Relational SQL**: `CREATE TABLE [IF NOT EXISTS]`, `ALTER TABLE ... ADD COLUMN` (instant O(1)), `CREATE/DROP INDEX`, `DROP TABLE [IF EXISTS]`, `INSERT`, `UPDATE`, `DELETE`, `SELECT [DISTINCT]`, `INNER JOIN` & `LEFT JOIN` (**Hash Join** `O(N + M)`), `WHERE` (`AND`, `OR`, `NOT`, `IS [NOT] NULL`, `LIKE`, `BETWEEN`), `GROUP BY`, `HAVING`, `COUNT`/`SUM`/`AVG`/`MIN`/`MAX`, `ORDER BY`, `LIMIT`, `EXPLAIN`, `SHOW TABLES`.
- **High-Speed Storage & Query Engine**:
  - **Zero-Allocation B+ Tree Search**: Binary search directly over raw `&[u8; 4096]` page slices with early-exit `LIMIT` pushdown.
  - **O(pages) `FastHeaderCount`**: Unfiltered `SELECT COUNT(*)` reads slotted-page headers without decoding a single row.
  - **Zero-Clone Expression Evaluation**: Uses `Cow<'_, Value>` to avoid per-row `String` heap allocations during filtering.
- **ACID Transactions & Crash Recovery**: `BEGIN [TRANSACTION]`, `COMMIT`, `ROLLBACK` with a **NO-STEAL** LRU buffer pool, sequential **Write-Ahead Log** (`.wal`) protected by **IEEE 802.3 CRC32** checksums, and automatic **REDO** recovery on reopen.
- **Live X-Ray Introspection**:
  - `.pages` — visual occupancy/fragmentation map of every 4 KiB page.
  - `.btree <table> <col>` — live ASCII tree view of on-disk B+ Tree internal & leaf nodes.
  - `.stats` — live storage footprint and LRU cache metrics (`hits`, `misses`, `evictions`).
- **Developer-Friendly REPL**: `.mode table | tsv | json | csv`, `.timer on | off`, `.read <file.sql>`, atomic `.import <file.csv> <table>`, `.export <table> <file.csv>`, and `.help`.

---

## Examples

### SQL, B+ Tree IndexScan & `EXPLAIN`

```sql
minidb > .mode table
minidb > .timer on

minidb > CREATE TABLE users (id INT PRIMARY KEY, name TEXT, age INT);
minidb > INSERT INTO users VALUES (1, 'Carlos', 22);
minidb > INSERT INTO users VALUES (2, 'Laura', 25);
minidb > INSERT INTO users VALUES (3, 'Mateo', 30);

minidb > CREATE INDEX idx_age ON users (age);
minidb > EXPLAIN SELECT * FROM users WHERE age BETWEEN 23 AND 30;
IndexScan(table=users, index=idx_age, range=[23, 30])

minidb > SELECT * FROM users WHERE age BETWEEN 23 AND 30 ORDER BY age DESC;
┌────┬───────┬─────┐
│ id │ name  │ age │
├────┼───────┼─────┤
│ 3  │ Mateo │ 30  │
│ 2  │ Laura │ 25  │
└────┴───────┴─────┘
```

### `LEFT JOIN`, `GROUP BY`, `HAVING` & Aggregations

```sql
minidb > SELECT users.name, COUNT(orders.id), SUM(orders.amount), AVG(orders.amount)
   ...> FROM users LEFT JOIN orders ON users.id = orders.user_id
   ...> GROUP BY users.name
   ...> HAVING COUNT(orders.id) >= 1
   ...> ORDER BY users.name ASC;
```

### Live X-Ray Mode (`.pages`, `.btree`, `.stats`)

```text
minidb > .pages
=== miniDB Rayos X: Mapa de Páginas (5 × 4096 B) ===
P000 | Header  | MINIDB01 v1 | 4096B | pages=5 | kv=P0 | catalog=P2
P001 | B+Leaf  |   3/291 entradas | keys=[1..3] | next=P0 | Index 'pk_users_id' (users.id)
P002 | Slotted | [..........]   2% | slots=1/1 | libre=3929B | frag=65B | next=P0 | Catalog
P003 | Slotted | [..........]   2% | slots=3/3 | libre=3977B | frag=0B | next=P0 | Table 'users'
P004 | B+Leaf  |   3/291 entradas | keys=[22..30] | next=P0 | Index 'idx_age' (users.age)

minidb > .btree users age
=== miniDB Rayos X: Índice 'idx_age' en users.age ===
B+ Tree (root=P4, altura=1, páginas=1, entradas=3)
[P4 Hoja] [22, 25, 30] -> next:∅
```

---

## Benchmarks

Run the built-in zero-dependency benchmark suite in release mode:

```bash
cargo run --release --example benchmark
```

Measured on **10,000 rows persisted on disk** (Linux x86_64, Rust release with `lto = "fat"`, single **759 KiB** binary):

| Operation | Result | Notes |
|---|---|---|
| Bulk `INSERT` (10,000 rows, 1 WAL tx) | **71.1 ms** (**140,636 rows/s**) | 168 × 4 KiB pages |
| `SELECT COUNT(*)` (`FastHeaderCount`) | **7.4 µs / query** | Header-only O(pages) count |
| `CREATE INDEX` (10,000 rows) | **42.0 ms** | On-disk B+ Tree build |
| Equality ×500 (`WHERE age = X`) | **25.5 ms** vs 1.09 s SeqScan | **43.0× speedup** |
| Range ×200 (`age BETWEEN 30 AND 32`) | **28.2 ms** vs 547.6 ms SeqScan | **19.4× speedup** |
| Primary Key Lookup (`WHERE id = X`) | **3.6 µs / query** | Zero-alloc raw-page binary search |
| `IndexScan + LIMIT 5` | **4.7 µs / query** | Early-exit B+ Tree scan |
| Buffer Pool LRU Hit Rate | **99.99%** | 511,545 hits / 69 misses |

### Head-to-Head CLI Comparison vs `sqlite3` (10,000 rows)

| Workload | `miniDB v1.0.0` | `sqlite3` |
|---|---|---|
| CLI Load 10,000 rows + `CREATE INDEX` | 152.5 ms | 127.2 ms |
| CLI 202 queries (`COUNT(*)` + 200 PK lookups + `BETWEEN` range) | **6.6 ms** | 10.5 ms |

> *Honest note*: SQLite is a 25-year-old production powerhouse with superior varint storage compression and full SQL-92/MVCC coverage. miniDB focuses on clean, hackable, zero-dependency Rust internals while staying competitive—and even faster on lightweight indexed lookup and header-count workloads.

---

## Architecture

```mermaid
flowchart TD
    A[SQL / .sql / Dot-Command] --> B[Lexer]
    B --> C[Parser]
    C --> D[AST]
    D --> E[Planner & Optimizer]
    E --> F[Zero-Clone Executor]
    F --> G[TableStore & Catalog]
    G --> H[SlottedPage 4 KiB]
    G --> I[On-Disk B+ Tree]
    H --> J[Pager + LRU Buffer Pool + NO-STEAL]
    I --> J
    J --> K[WAL + CRC32]
    J --> L[.db File]
```

Read the complete binary format and subsystem deep-dive in [**docs/architecture.md**](docs/architecture.md).

---

## Testing & Quality

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

All **68 automated tests** (35 unit + 33 integration tests covering multi-process persistence, deep B+ Tree splits, LRU evictions, WAL crash recovery with torn-write simulation, joins, aggregates, CSV, and `.sql` scripts) run automatically on every push via [GitHub Actions](.github/workflows/ci.yml).

---

## Roadmap

- [ ] **MVCC & Concurrent Readers**: Snapshot isolation allowing non-blocking parallel reads alongside WAL writers.
- [ ] **Composite & `TEXT` B+ Tree Indexes**: Multi-column indexes `(a, b)` and lexicographical prefix indexing on `TEXT` columns.
- [ ] **Cost-Based Query Optimizer**: Table statistics (`ANALYZE`), selectivity estimation, and join order selection.
- [ ] **Subqueries & CTEs**: `IN (SELECT ...)`, scalar subqueries, and `WITH` common table expressions.
- [ ] **Compact Varint Row Encoding**: Reduce `.db` file footprint by encoding small integers with variable-length varints.
- [ ] **Interactive Crash-Recovery Simulator**: `.crash-sim` command to demonstrate WAL REDO recovery live inside the REPL.
- [ ] **Network Server Mode**: Optional PostgreSQL wire-protocol adapter for external SQL clients.

---

## License

Licensed under the [**MIT License**](LICENSE). Built with care in pure Rust.
