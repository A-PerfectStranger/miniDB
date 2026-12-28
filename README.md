<div align="center">

<pre>
             _       _ ____  ____&#32;&#32;
 _ __ ___   (_)_ __ (_)  _ \| __ )&#32;
| '_ ` _ \  | | '_ \| | | | |  _ \&#32;
| | | | | | | | | | | | |_| | |_) |
|_| |_| |_| |_|_| |_|_|____/|____/&#32;
</pre>

[Español](README.es.md) · [Architecture](docs/architecture.md) · [Releases](https://github.com/A-PerfectStranger/miniDB/releases) · [MIT license](LICENSE)

[![CI](https://github.com/A-PerfectStranger/miniDB/actions/workflows/ci.yml/badge.svg)](https://github.com/A-PerfectStranger/miniDB/actions/workflows/ci.yml)

</div>

**Run a SQL query, inspect its plan, then look inside the index it used.** miniDB is a local relational database and interactive shell built with the Rust standard library. Use it to study how a query turns into reads and writes on 4 KiB pages.

![miniDB displays the users table, compares SeqScan and IndexScan, and shows the age index keys](docs/demo.gif)

## Try it from source

Install [Rust 1.89 or newer](https://rustup.rs/) and Git. From a directory you control, run

```sh
git clone https://github.com/A-PerfectStranger/miniDB.git
cd miniDB
cargo run --release --locked
```

This starts an in-memory session. Paste the following SQL into the prompt. End each statement with a semicolon.

```sql
CREATE TABLE users (id INT PRIMARY KEY, name TEXT, age INT);
BEGIN;
INSERT INTO users VALUES (1, 'Carlos', 22);
INSERT INTO users VALUES (2, 'Laura', 25);
INSERT INTO users VALUES (3, 'Mateo', 30);
COMMIT;
EXPLAIN SELECT name FROM users WHERE age BETWEEN 23 AND 30;
CREATE INDEX idx_age ON users (age);
EXPLAIN SELECT name FROM users WHERE age BETWEEN 23 AND 30;
SELECT name, age FROM users WHERE age BETWEEN 23 AND 30 ORDER BY age DESC;
```

The first plan scans the table. After `CREATE INDEX`, the same query uses the B+ tree to find the age range.

```text
SeqScan(table=users) -> Filter
IndexScan(table=users, index=idx_age, range=[23, 30])
```

The final query returns Mateo (30), then Laura (25). In the same session, try these commands one per line, without semicolons.

| Command | What to look for |
| --- | --- |
| `.btree users age` | The leaf contains the sorted keys 22, 25 and 30. |
| `.pages` | Find the table, catalog and two indexes. The integer primary key has its own index. |
| `.stats` | Check page counts, cache hits, misses and evictions. |
| `.mode table` | Run the last query again with table borders. Other modes are `tsv` (default), `csv` and `json`. |
| `.timer on` | Time subsequent statements. Use `.timer off` to stop. |
| `.help` | List supported syntax and commands. The shell messages are in Spanish. |
| `EXIT` | Close the session. In-memory data disappears. |

## Save data and run scripts

Install the current checkout with `cargo install --path . --locked`. Run these commands from your system shell.

```sh
minidb                           # Interactive, in memory
minidb demo.db                   # Open or create a local database
minidb demo.sql                  # Run a SQL script in memory
minidb demo.db -f demo.sql       # Run a script against demo.db
```

You can save the SQL example above as `demo.sql` and run it against a fresh database. Scripts accept SQL and `--` comments. A failed script exits with a nonzero status. Earlier commits remain in the database. Use `BEGIN` and `COMMIT` to group related changes. In an interactive session, use `ROLLBACK` after an error in an open transaction.

| Inside the shell | Behavior |
| --- | --- |
| `.read demo.sql` | Execute SQL in the current session. |
| `.export users users.csv` | Create a new file with a header. Existing paths are refused. |
| `.import users.csv users` | Load into an existing table in column order. A matching header is optional. Import starts its own transaction only if none is active. |

Dot-command paths cannot contain spaces. CSV import treats empty fields and the word `NULL` as SQL nulls. Use database backups to preserve those distinctions.

<details>
<summary>Install a released binary</summary>

Choose a matching archive and SHA-256 digest from [GitHub Releases](https://github.com/A-PerfectStranger/miniDB/releases). The latest release may predate this checkout.

On Linux or macOS, review [install.sh](install.sh) in this checkout and run `sh install.sh` where a matching archive is available. It checks the release digest before installing into `~/.local/bin`. Set `MINIDB_VERSION` to a release tag, `MINIDB_INSTALL_DIR` to change the destination, or `MINIDB_SHA256` to pin a digest obtained independently. A checksum hosted alongside the binary relies on the same release account.

</details>

## What the engine supports

- **Schema and writes** — `INT`, `TEXT`, `BOOL`, `NULL`, primary keys, `CREATE TABLE`, `ALTER TABLE ... ADD COLUMN`, `INSERT`, `UPDATE`, `DELETE`, `DROP TABLE` and `SHOW TABLES`.
- **Queries** — `DISTINCT`, comparisons, `AND`, `OR`, `NOT`, `IS NULL`, `LIKE`, `BETWEEN`, inner and left joins, `GROUP BY`, `HAVING`, `COUNT`, `SUM`, `AVG`, `MIN`, `MAX`, `ORDER BY` and `LIMIT`.
- **Indexes** — `CREATE INDEX` and `DROP INDEX` for single integer columns. Use `EXPLAIN` to see the selected plan. Eligible scans stop once enough rows match.
- **Storage** — Slotted pages, an LRU page cache and write-ahead logging (WAL). Unfiltered `COUNT(*)` reads page headers. The [architecture guide](docs/architecture.md) describes the disk format and recovery sequence.

## Operating safely

Use miniDB for learning and trusted local workloads. It has no authentication, encryption or network access controls. Anyone who can read the files can read the data.

- Keep `demo.db` and `demo.db.wal` together in a private directory on a local filesystem with file locking. One session opens the pair exclusively. Close miniDB before copying both files for backup or restore.
- New database, WAL and CSV export files request owner-only permissions on Unix. Check permissions on existing files yourself. Use regular files and avoid links.
- Reopening applies committed WAL transactions. CRC32 detects accidental damage. It cannot authenticate changes. Only open trusted files and scripts, and never interpolate untrusted input into SQL.
- An encoded row must fit in 4,076 bytes. Statements allow 16,383 tokens, 32 levels of parentheses and `EXPLAIN` combined, and 128 occurrences of `AND`, `OR` and `NOT` combined. Large transactions retain modified pages in memory. Keep batches small enough for available RAM.

## Check and benchmark

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
cargo run --release --locked --example benchmark
```

The [benchmark](examples/benchmark.rs) creates a temporary database, inserts 10,000 rows and compares sequential and indexed queries. It checks that both plans return the same total row counts. Compare several runs on the same machine. [See the measurements and method](docs/benchmarks.md).
