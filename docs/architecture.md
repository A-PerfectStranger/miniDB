# Arquitectura de miniDB

`miniDB` es un motor de base de datos escrito desde cero en Rust (solo biblioteca estándar `std`), diseñado de forma incremental en 4 fases.

## Arquitectura objetivo

```mermaid
flowchart TD
    A[Consulta SQL] --> B[Lexer]
    B --> C[Parser]
    C --> D[Árbol de sintaxis]
    D --> E[Planificador]
    E --> F[Motor de ejecución]
    F --> G[Motor de almacenamiento]
    G --> H[Gestor de páginas]
    G --> I[Índices B+ Tree]
    H --> J[Archivo en disco]
    I --> H
```

## Principios de diseño

1. **Biblioteca (`lib.rs`) + Binario delgado (`main.rs`)**: toda la lógica vive en la biblioteca para poder probarla de punta a punta en `tests/`.
2. **E/S desacoplada**: el REPL opera sobre los traits `BufRead` y `Write` en lugar de acoplarse directamente a `stdin`/`stdout`, permitiendo pruebas determinísticas de sesiones completas.
3. **Separación de capas desde la Fase 1**:
   - **Entrada / Parsing (`command.rs` -> luego `lexer.rs` + `parser.rs`)**: transforma texto en una representación estructurada (`Command` / AST).
   - **Ejecución (`executor.rs`)**: interpreta comandos y coordina el almacenamiento sin imprimir directamente en pantalla.
   - **Almacenamiento (`storage/`)**: abstrae cómo se guardan y recuperan los datos (en memoria en Fase 1, páginas en disco en Fase 2+).
   - **Interfaz (`repl.rs`)**: gestiona el prompt, la lectura línea a línea y el formateo de resultados y errores.
4. **Cero `unwrap()` en rutas de entrada del usuario**: cualquier error de sintaxis o de E/S se modela explícitamente con `DbError`.

## Hoja de ruta

- [x] **Fase 1 — Base de datos en memoria**: REPL interactivo con `SET`, `GET`, `DELETE`, `EXIT` sobre `HashMap`.
- [x] **Fase 2 — Persistencia**: `Pager` de páginas de tamaño fijo (4 KiB), *Slotted Pages* con compactación, serialización binaria Little-Endian y persistencia en archivo `.db` (`minidb database.db`).
- [x] **Fase 3 — SQL propio**: `Lexer`, `Parser` (AST), `Planner`, `CREATE TABLE`, `INSERT INTO`, `SELECT ... WHERE`, `DELETE FROM`, `DROP TABLE`, `SHOW TABLES` y persistencia tabular en catálogo + páginas.
- [ ] **Fase 4 — Optimización y durabilidad**: índices B+ Tree, caché de páginas (buffer pool LRU), ordenamiento (`ORDER BY`), transacciones, WAL y recuperación tras fallos, benchmarks.
