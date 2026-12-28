# miniDB

> **Motor de base de datos relacional construido 100% desde cero en Rust — cero dependencias externas (`std` puro), almacenamiento en páginas de 4 KiB, índices B+ Tree en disco, Buffer Pool LRU, Write-Ahead Logging (WAL) con CRC32 y Modo "Rayos X" interactivo en la terminal.**

`miniDB` ejecuta todo el ciclo de una base de datos real con código propio: desde tokenizar y analizar SQL hasta planificar `IndexScan` / `HashJoin`, serializar filas en *Slotted Pages*, mantener árboles B+ en disco y recuperarse automáticamente tras apagones inesperados mediante un Write-Ahead Log.

---

## Por qué es especial

- **0 dependencias externas**: `Cargo.toml` no importa ningún crate externo — ni para el parser, ni para CSV, ni para el B+ Tree, ni para CRC32, ni para los benchmarks.
- **Modo "Rayos X" en vivo (`.pages`, `.btree`, `.stats`)**: inspecciona desde el propio REPL el interior binario del archivo `.db`, la ocupación/fragmentación de cada *Slotted Page* de 4 KiB, la estructura ASCII de tus índices B+ Tree y la tasa de aciertos del Buffer Pool LRU.
- **SQL relacional completo**: `CREATE TABLE`, `CREATE INDEX`, `INSERT`, `UPDATE`, `DELETE`, `SELECT`, `WHERE` con `AND`/`OR`/`NOT`/paréntesis, `INNER JOIN` (**Hash Join** `O(N + M)`), `COUNT`/`SUM`/`AVG`/`MIN`/`MAX`, `GROUP BY`, `ORDER BY`, `LIMIT`, `EXPLAIN`, `SHOW TABLES`, `DROP TABLE`.
- **Durabilidad real y transacciones**: `BEGIN` / `COMMIT` / `ROLLBACK` con política **NO-STEAL**, Write-Ahead Log (`.wal`) protegido con checksums **CRC32 IEEE 802.3** y recuperación automática *REDO* tras fallos.
- **CSV atómico**: `.import` y `.export` compatibles con RFC 4180 (envueltos automáticamente en una transacción para carga rápida y todo-o-nada).
- **Súper probado**: 66 pruebas automatizadas (unitarias, integración multi-proceso, *splits* profundos de B+ Tree, desalojos LRU, recuperación tras fallos simulados y `clippy -D warnings`).

---

## Arquitectura interna

```mermaid
flowchart TD
    A[Consulta SQL / Dot-command] --> B[Lexer]
    B --> C[Parser de descenso recursivo]
    C --> D[Árbol de sintaxis AST]
    D --> E[Planificador: SeqScan / IndexScan / HashJoin / Aggregate]
    E --> F[Motor de ejecución]
    F --> G[Motor de almacenamiento]
    G --> H[Pager 4 KiB + Buffer Pool LRU + NO-STEAL]
    G --> I[Índices B+ Tree en disco]
    H --> K[Write-Ahead Log .wal + CRC32]
    H --> J[Archivo .db en disco]
    I --> H
```

---

## Inicio rápido

Requiere Rust (edición 2024).

```bash
# Abrir o crear una base de datos persistente en disco
cargo run -- database.db

# Ejecutar un archivo .sql directamente (sin prompts interactivos)
cargo run -- database.db schema.sql
cargo run -- database.db -f queries.sql

# O abrir en modo temporal :memory: (o correr un .sql efímero)
cargo run
cargo run -- demo.sql
```

### 1. SQL básico y persistencia

```sql
minidb > CREATE TABLE users (
   ...>     id INT PRIMARY KEY,
   ...>     name TEXT,
   ...>     age INT
   ...> );
OK
minidb > INSERT INTO users VALUES (1, 'Carlos', 22);
OK
minidb > INSERT INTO users VALUES (2, 'Laura', 25);
OK
minidb > INSERT INTO users VALUES (3, 'Mateo', 30);
OK
minidb > SELECT * FROM users WHERE age > 23;
id	name	age
2	Laura	25
3	Mateo	30
```

Si cierras con `EXIT` y vuelves a abrir `cargo run -- database.db`, todas las tablas, filas e índices siguen exactamente como los dejaste.

### 2. Índices B+ Tree y `EXPLAIN`

```sql
minidb > EXPLAIN SELECT * FROM users WHERE age > 23;
SeqScan(table=users) -> Filter

minidb > CREATE INDEX idx_age ON users (age);
OK

minidb > EXPLAIN SELECT * FROM users WHERE age > 23 AND age <= 30;
IndexScan(table=users, index=idx_age, range=(23, 30])
```

### 3. `UPDATE`, `INNER JOIN` (Hash Join) y Agregaciones

```sql
minidb > CREATE TABLE orders (id INT PRIMARY KEY, user_id INT, amount INT);
OK
minidb > INSERT INTO orders VALUES (10, 1, 50);
OK
minidb > INSERT INTO orders VALUES (11, 2, 120);
OK
minidb > INSERT INTO orders VALUES (12, 2, 80);
OK
minidb > UPDATE users SET age = 26 WHERE id = 2;
OK (1 fila actualizada)

minidb > SELECT users.name, COUNT(orders.id), SUM(orders.amount), AVG(orders.amount)
   ...> FROM users INNER JOIN orders ON users.id = orders.user_id
   ...> GROUP BY users.name
   ...> ORDER BY users.name ASC;
users.name	COUNT(orders.id)	SUM(orders.amount)	AVG(orders.amount)
Carlos	1	50	50
Laura	2	200	100
```

### 4. Modo "Rayos X" en vivo (`.pages`, `.btree`, `.stats`)

Inspecciona en tiempo real el archivo `.db` desde la consola:

```text
minidb > .pages
=== miniDB Rayos X: Mapa de Páginas (5 × 4096 B) ===
P000 | Header  | MINIDB01 v1 | 4096B | pages=5 | kv=P0 | catalog=P2
P001 | B+Leaf  |   3/291 entradas | keys=[1..3] | next=P0 | Index 'pk_users_id' (users.id)
P002 | Slotted | [..........]   2% | slots=1/1 | libre=3929B | frag=65B | next=P0 | Catalog
P003 | B+Leaf  |   3/291 entradas | keys=[22..30] | next=P0 | Index 'idx_age' (users.age)
P004 | Slotted | [..........]   2% | slots=3/3 | libre=3977B | frag=0B | next=P0 | Table 'users'

minidb > .btree users age
=== miniDB Rayos X: Índice 'idx_age' en users.age ===
B+ Tree (root=P3, altura=1, páginas=1, entradas=3)
[P3 Hoja] [22, 25, 30] -> next:∅

minidb > .stats
=== miniDB Rayos X: Estadísticas ===
Almacenamiento : 5 páginas × 4096 B (20.0 KiB)
Objetos        : 1 tabla(s), 2 índice(s) B+ Tree, 0 clave(s) KV
Transacción    : inactiva (auto-commit WAL)
Buffer Pool LRU: 5/64 páginas en RAM (0 sucias)
Rendimiento LRU: hits=52, misses=0, acierto=100.0%, evictions=0 (dirty=0)
```

### 5. Transacciones (`BEGIN` / `COMMIT` / `ROLLBACK`) y CSV

```sql
minidb > BEGIN;
OK
minidb > DELETE FROM users WHERE id = 1;
OK (1 fila eliminada)
minidb > ROLLBACK;
OK
-- Carlos sigue intacto: la política NO-STEAL nunca escribió bytes sin confirmar en disco.

minidb > .export users usuarios.csv
OK (3 filas exportadas a 'usuarios.csv')

minidb > .import usuarios.csv backup_users
OK (3 filas importadas en 'backup_users')

minidb > .read consultas.sql
```

---

## Benchmarks

Ejecuta el benchmark integrado en modo optimizado:

```bash
cargo run --release --example benchmark
```

Resultados de referencia sobre **5.000 filas persistidas en disco**:

| Operación | Resultado |
|---|---|
| Bulk `INSERT` (5.000 filas en 1 transacción WAL) | **~48 ms** (**>100.000 filas/s**, 89 páginas de 4 KiB) |
| `CREATE INDEX` sobre 5.000 filas | **~27 ms** |
| Igualdad ×200 (`WHERE age = X`) | `SeqScan`: ~201 ms vs `IndexScan`: **~7 ms** (**~28× más rápido**) |
| Rango ×100 (`WHERE age >= 30 AND age <= 32`) | `SeqScan`: ~121 ms vs `IndexScan`: **~10 ms** (**~12× más rápido**) |
| Búsqueda por `PRIMARY KEY` (`WHERE id = X`) | **~4.4 µs / consulta** |
| `ORDER BY age DESC LIMIT 10` | **~1.6 ms** |

---

## Estructura del proyecto

```text
miniDB/
├── src/
│   ├── main.rs                 # Punto de entrada CLI (`minidb [archivo.db]`)
│   ├── lib.rs                  # Biblioteca pública `minidb`
│   ├── error.rs                # Errores tipados (`DbError`)
│   ├── repl.rs                 # Consola interactiva (SQL multilínea, dot-commands, KV)
│   ├── command.rs              # Parser de comandos KV (`SET`, `GET`, `DELETE`, `EXIT`)
│   ├── lexer.rs                # Analizador léxico SQL
│   ├── parser.rs               # Parser de descenso recursivo y AST
│   ├── planner.rs              # Planificador (SeqScan, IndexScan, HashJoin, Aggregate, EXPLAIN)
│   ├── executor.rs             # Motor de ejecución
│   ├── inspect.rs              # Modo Rayos X (`.pages`, `.btree`, `.stats`)
│   ├── csv.rs                  # Importador/exportador CSV (RFC 4180)
│   ├── storage/
│   │   ├── mod.rs              # Fachada unificada `Database` + `MemoryStore`
│   │   ├── pager.rs            # Páginas de 4 KiB + Buffer Pool LRU + NO-STEAL
│   │   ├── slotted_page.rs     # Slotted Pages con ranuras, tombstones y compactación
│   │   ├── row.rs              # Serialización binaria Little-Endian (`Row`, `Value`, `KvRecord`)
│   │   ├── table.rs            # Catálogo persistente y almacenamiento tabular
│   │   └── disk_kv.rs          # Almacén KV persistente en disco
│   ├── index/
│   │   └── btree.rs            # B+ Tree en disco sobre páginas de 4 KiB
│   └── transactions/
│       └── wal.rs              # Write-Ahead Log con CRC32 propio y recuperación REDO
├── examples/
│   └── benchmark.rs            # Benchmarks puros en Rust
├── tests/                      # 66 pruebas (unitarias + integración por fases)
└── docs/
    └── architecture.md         # Documentación detallada de diseño por fases
```

---

## Pruebas y verificación

```bash
# Ejecutar todas las pruebas unitarias y de integración
cargo test

# Verificación estricta de lints con Clippy
cargo clippy --all-targets -- -D warnings
```
