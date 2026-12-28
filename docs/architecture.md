# miniDB Architecture

`miniDB` is a single-file, zero-dependency relational database engine written in pure Rust (`std` only). Every subsystem—from the SQL tokenizer to the 4 KiB page manager, on-disk B+ Trees, LRU buffer pool, and CRC32 Write-Ahead Log—is implemented from scratch.

---

## High-Level Pipeline

```mermaid
flowchart TD
    A[SQL Query / .sql Script / Dot-Command] --> B[Lexer]
    B --> C[Recursive Descent Parser]
    C --> D[AST Statement]
    D --> E[Planner & Optimizer]
    E -->|FastHeaderCount| F[Executor]
    E -->|SeqScan / IndexScan / HashJoin / Aggregate| F
    F --> G[TableStore & Catalog]
    G --> H[SlottedPage 4 KiB]
    G --> I[On-Disk B+ Tree]
    H --> J[Pager + LRU Buffer Pool + NO-STEAL]
    I --> J
    J --> K[Write-Ahead Log .wal + CRC32]
    J --> L[Database File .db]
```

---

## Binary On-Disk Layout

### 1. Database Header (Page 0 — 4096 bytes)

All multi-byte integers are encoded in explicit **Little-Endian**.

| Offset | Size | Field | Description |
|---|---|---|---|
| `0..8` | 8 B | `magic` | `"MINIDB01"` file signature |
| `8..12` | 4 B | `version` | Binary format version (`1`) |
| `12..16` | 4 B | `page_size` | Fixed page size (`4096`) |
| `16..20` | 4 B | `page_count` | Total pages in `.db` (including Page 0) |
| `20..24` | 4 B | `first_data_page` | Head page of KV chain (`0` = empty) |
| `24..28` | 4 B | `catalog_page` | Head page of SQL table catalog (`0` = empty) |

### 2. Slotted Page (Page Type `1` — 4096 bytes)

Variable-length rows and catalog entries are stored using a PostgreSQL/SQLite-style **Slotted Page**:

```text
+-------------------------------------------------------------------+
| Header (16 B): type=1 | reserved | next_page | slot_count |       |
|                free_start | free_end | live_count                 |
+-------------------------------------------------------------------+
| Slot Directory (4 B each: offset u16, length u16)  --> grows down |
+-------------------------------------------------------------------+
|                        <-- FREE SPACE -->                         |
+-------------------------------------------------------------------+
| Variable-length Row payloads (packed from end)     <-- grows up   |
+-------------------------------------------------------------------+
```

- **Stable `RecordId { page_id, slot_id }`**: In-place page compaction defragments dead tombstones without ever changing a live record's `slot_id`, keeping all B+ Tree pointers valid.
- **O(1) `ALTER TABLE ADD COLUMN`**: Appends the new column to the catalog schema only; existing rows transparently pad missing trailing columns with `Value::Null` on read.
- **O(pages) `FastHeaderCount`**: Unfiltered `SELECT COUNT(*)` sums `live_count` from page headers without deserializing any row payloads.

### 3. On-Disk B+ Tree (Page Types `2` Leaf & `3` Internal)

- **Composite `IndexKey`**: `(key: i64, page_id: u32, slot_id: u16)` (14 bytes). Including `RecordId` makes every key unique, enabling the same B+ Tree implementation to back both unique `PRIMARY KEY`s and non-unique secondary indexes (`CREATE INDEX`).
- **Fanout per 4 KiB page**:
  - **Leaf node**: up to **291** entries + doubly linked `prev_leaf` / `next_leaf` pointers for range scans (`BETWEEN`, `>`, `<`, `>=`, `<=`).
  - **Internal node**: up to **226** separator keys (**227** child page pointers). A height-3 tree can address **15M+ rows** in 3 page reads.
- **Zero-Allocation Search**: `find_leaf_page` and `search_range_limited` perform binary search directly over raw `&[u8; 4096]` page slices in the LRU buffer pool without heap allocations, with early-exit `LIMIT` pushdown.

### 4. Buffer Pool LRU & NO-STEAL Transactions

- **Bounded LRU Cache**: Tracks access recency (`last_used` logical clock) and cache metrics (`hits`, `misses`, `evictions`, `dirty_evictions`). Page 0 remains pinned.
- **NO-STEAL Policy**: While inside an explicit `BEGIN ...` transaction, dirty pages are never evicted to `.db` and `flush_all()` defers disk writes until `COMMIT`. `ROLLBACK` simply discards uncommitted dirty pages and reloads metadata from the clean snapshot.

### 5. Write-Ahead Log (`.db.wal`) & Crash Recovery

Every commit writes sequentially to `<database>.db.wal` before touching `.db`:

```text
WAL Header (12 B): "MWAL0001" | version u32
Record:            type u8 | lsn u64 | tx_id u64 | payload_len u32 | payload | crc32 u32
```

- **Checksums**: Every record ends with a pure-Rust **IEEE 802.3 CRC32** checksum (`0xEDB88320`) to detect torn writes or bit flips.
- **REDO Recovery**: On `Database::open`, `Wal::recover_into_db_file` verifies every record's CRC32, ignores any truncated/corrupt tail, replays all `PageImage`s of transactions with a valid `COMMIT` into `.db`, discards uncommitted transactions, calls `sync_data()`, and checkpoints the WAL.

---

## Module Map

```text
src/
├── main.rs                 # CLI: interactive REPL & direct .sql script execution
├── lib.rs                  # Public library crate
├── error.rs                # Structured DbError enum
├── repl.rs                 # Multiline REPL, dot-commands, output modes & timer
├── command.rs              # Phase 1–2 KV command parser
├── lexer.rs                # Hand-written SQL tokenizer
├── parser.rs               # Recursive descent parser & AST
├── planner.rs              # Logical/physical planner (FastCount, IndexScan, HashJoin, Aggregate)
├── executor.rs             # Zero-clone (Cow<Value>) execution engine & .sql splitter
├── inspect.rs              # Live X-Ray engine (.pages, .btree, .stats)
├── csv.rs                  # RFC 4180 atomic CSV importer & exporter
├── storage/
│   ├── mod.rs              # Unified Database facade
│   ├── pager.rs            # 4 KiB Pager, LRU Buffer Pool, NO-STEAL WAL flush
│   ├── slotted_page.rs     # Slotted Page layout, tombstones & compaction
│   ├── row.rs              # Binary Little-Endian Row / Value / KvRecord codec
│   ├── table.rs            # Persistent catalog & table storage
│   └── disk_kv.rs          # Standalone persistent KV store
├── index/
│   └── btree.rs            # Zero-alloc on-disk B+ Tree
└── transactions/
    └── wal.rs              # WAL writer, IEEE CRC32, and REDO crash recovery
```
