# Arquitectura de miniDB

`miniDB` es un motor de base de datos relacional escrito desde cero en Rust (**0 dependencias externas**, 100% biblioteca estándar `std`), construido de forma incremental en 4 fases.

## Arquitectura interna

```mermaid
flowchart TD
    A[Consulta SQL] --> B[Lexer]
    B --> C[Parser]
    C --> D[Árbol de sintaxis]
    D --> E[Planificador]
    E --> F[Motor de ejecución]
    F --> G[Motor de almacenamiento]
    G --> H[Gestor de páginas LRU]
    G --> I[Índices B+ Tree]
    H --> K[Write-Ahead Log + CRC32]
    H --> J[Archivo .db en disco]
    I --> H
```

## Mapa de módulos

```text
miniDB/
├── src/
│   ├── main.rs                 # CLI: `minidb [archivo.db]`
│   ├── lib.rs                  # Exportación de la biblioteca `minidb`
│   ├── error.rs                # `DbError` tipado (sin `unwrap()` en rutas de usuario)
│   ├── repl.rs                 # Consola interactiva (KV + SQL multilínea + tablas)
│   ├── command.rs              # Parser de comandos KV (`SET`, `GET`, `DELETE`, `EXIT`)
│   ├── lexer.rs                # Analizador léxico SQL
│   ├── parser.rs               # Parser de descenso recursivo y AST SQL
│   ├── planner.rs              # Planificador lógico/físico (`SeqScan`, `IndexScan`, `HashJoin`, `Aggregate`, `EXPLAIN`)
│   ├── executor.rs             # Motor de ejecución (filtros, ordenamiento, JOIN, agregaciones, transacciones)
│   ├── inspect.rs              # Modo Rayos X (`.pages`, `.btree`, `.stats`)
│   ├── csv.rs                  # Importador/exportador CSV (RFC 4180) atómico
│   ├── storage/
│   │   ├── mod.rs              # Fachada unificada `Database` + `MemoryStore`
│   │   ├── pager.rs            # Páginas de 4 KiB + Buffer Pool LRU + NO-STEAL
│   │   ├── slotted_page.rs     # Slotted Pages con ranuras, tombstones y compactación
│   │   ├── row.rs              # Serialización binaria Little-Endian (`Row`, `Value`, `KvRecord`)
│   │   ├── table.rs            # Catálogo persistente y almacenamiento tabular
│   │   └── disk_kv.rs          # Almacén KV persistente en disco (Fase 2)
│   ├── index/
│   │   ├── mod.rs
│   │   └── btree.rs            # B+ Tree en disco sobre páginas de 4 KiB
│   └── transactions/
│       ├── mod.rs
│       └── wal.rs              # Write-Ahead Log con CRC32 propio y recuperación REDO
├── examples/
│   └── benchmark.rs            # Benchmarks puros en Rust (`cargo run --release --example benchmark`)
├── tests/
│   ├── phase1_repl.rs
│   ├── phase2_persistence.rs
│   ├── phase3_sql.rs
│   ├── phase4a_index_cache_sort.rs
│   ├── phase4b_transactions_wal.rs
│   └── phase5_special_features.rs
└── docs/
    └── architecture.md
```

## Hoja de ruta completada

- [x] **Fase 1 — Base de datos en memoria**: REPL interactivo con `SET`, `GET`, `DELETE` (idempotente), `EXIT`.
- [x] **Fase 2 — Persistencia**: `Pager` de 4 KiB, *Slotted Pages* con compactación, serialización binaria Little-Endian y persistencia en archivo `.db`.
- [x] **Fase 3 — SQL propio**: `Lexer`, `Parser` (AST), `Planner`, `CREATE TABLE`, `INSERT INTO`, `SELECT ... WHERE`, `DELETE FROM`, `DROP TABLE`, `SHOW TABLES` y catálogo persistente.
- [x] **Fase 4 — Optimización y durabilidad**:
  - [x] Índices B+ Tree en disco (`INT PRIMARY KEY` automático + `CREATE INDEX`) y `IndexScan` con `EXPLAIN`.
  - [x] Caché de páginas (Buffer Pool LRU con política *write-back* y estadísticas).
  - [x] Consultas con filtros complejos (`AND`, `OR`, `NOT`, paréntesis) y ordenamiento (`ORDER BY ... [ASC|DESC]` + `LIMIT`).
  - [x] Transacciones (`BEGIN`, `COMMIT`, `ROLLBACK`) con política **NO-STEAL**.
  - [x] Write-Ahead Logging (`.wal`) con checksums CRC32 IEEE 802.3.
  - [x] Recuperación automática tras fallos (*REDO* de transacciones confirmadas y descarte de incompletas/colas truncadas).
  - [x] Benchmarks ejecutables con `cargo run --release --example benchmark`.
- [x] **Extras distintivos**:
  - [x] **Modo Rayos X**: `.pages`, `.btree <tabla> <col>`, `.stats` y `.help`.
  - [x] **SQL relacional completo**: `UPDATE ... SET ... WHERE`, `INNER JOIN` (**Hash Join** `O(N + M)`), `COUNT`/`SUM`/`AVG`/`MIN`/`MAX` y `GROUP BY`.
  - [x] **CSV atómico**: `.import` y `.export` compatibles con RFC 4180.

## Comandos útiles

```bash
# Abrir base de datos persistente desde la terminal
cargo run -- database.db

# Ejecutar toda la suite de pruebas
cargo test

# Verificar calidad y lints estrictos
cargo clippy --all-targets -- -D warnings

# Ejecutar benchmarks de rendimiento (modo release)
cargo run --release --example benchmark
```
