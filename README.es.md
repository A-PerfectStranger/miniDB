<div align="center">

<pre>
             _       _ ____  ____&#32;&#32;
 _ __ ___   (_)_ __ (_)  _ \| __ )&#32;
| '_ ` _ \  | | '_ \| | | | |  _ \&#32;
| | | | | | | | | | | | |_| | |_) |
|_| |_| |_| |_|_| |_|_|____/|____/&#32;
</pre>

[English](README.md) · [Arquitectura](docs/architecture.md) · [Versiones](https://github.com/A-PerfectStranger/miniDB/releases) · [Licencia MIT](LICENSE)

</div>

**Ejecuta una consulta SQL, examina su plan y mira el índice que utilizó.** miniDB es una base de datos relacional local con una consola interactiva. Está escrita en Rust con la biblioteca estándar. Puedes seguir una consulta desde el texto SQL hasta las páginas de 4 KiB donde se guardan las filas.

![miniDB muestra la tabla users, compara SeqScan e IndexScan y dibuja las claves del índice de edad](docs/demo.gif)

## Primera consulta

Instala [Rust 1.89 o posterior](https://rustup.rs/) y Git. En un directorio que controles, ejecuta

```sh
git clone https://github.com/A-PerfectStranger/miniDB.git
cd miniDB
cargo run --release --locked
```

La consola se abre con una base en memoria. Pega este ejemplo completo. Cada sentencia SQL termina con punto y coma.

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

El primer `EXPLAIN` muestra que miniDB recorre la tabla. Tras crear el índice, el segundo muestra cómo busca el mismo intervalo de edades en el árbol B+.

```text
SeqScan(table=users) -> Filter
IndexScan(table=users, index=idx_age, range=[23, 30])
```

La última consulta devuelve primero a Mateo (30) y luego a Laura (25). Prueba estos comandos en la misma sesión, uno por línea y sin punto y coma.

| Comando | Qué puedes observar |
| --- | --- |
| `.btree users age` | La hoja contiene las claves 22, 25 y 30 en orden. |
| `.pages` | Busca la tabla, el catálogo y los dos índices. La clave primaria entera tiene su propio índice. |
| `.stats` | Consulta las páginas en memoria, los aciertos y fallos de caché y los desalojos. |
| `.mode table` | Repite la consulta para ver una tabla con bordes. También puedes elegir `tsv` (predeterminado), `csv` o `json`. |
| `.timer on` | Mide la duración de las siguientes sentencias. Desactívalo con `.timer off`. |
| `.help` | Consulta la sintaxis y los comandos disponibles. |
| `EXIT` | Cierra la sesión. Los datos en memoria desaparecen. |

## Guardar los datos y ejecutar scripts

Instala el código de tu copia local con `cargo install --path . --locked`. Desde la terminal del sistema puedes ejecutar

```sh
minidb                           # Consola en memoria
minidb demo.db                   # Abre o crea una base local
minidb demo.sql                  # Ejecuta un script SQL en memoria
minidb demo.db -f demo.sql       # Ejecuta el script sobre demo.db
```

Guarda el ejemplo SQL como `demo.sql` y pruébalo sobre una base nueva. Los scripts admiten comentarios con `--`. Si ocurre un error, el proceso termina con un código distinto de cero y conserva los cambios ya confirmados. Agrupa las escrituras relacionadas con `BEGIN` y `COMMIT`. Si hay un error en una transacción interactiva abierta, usa `ROLLBACK` para descartarla.

| Dentro de la consola | Comportamiento |
| --- | --- |
| `.read demo.sql` | Ejecuta el archivo SQL en la sesión actual. |
| `.export users users.csv` | Crea un archivo con cabecera. Si la ruta ya existe, cancela la exportación. |
| `.import users.csv users` | Carga filas en una tabla existente según el orden de sus columnas. La cabecera es opcional. Si ya hay una transacción abierta, la importación participa en ella. |

Los comandos con punto requieren rutas sin espacios. La importación interpreta los campos vacíos y la palabra `NULL` como valores nulos. Para conservar esas distinciones, haz una copia de la base.

<details>
<summary>Instalar una versión publicada</summary>

Elige el archivo apropiado y su suma SHA-256 en [GitHub Releases](https://github.com/A-PerfectStranger/miniDB/releases). La última versión publicada puede ser anterior a los cambios de este repositorio.

En Linux o macOS, revisa [install.sh](install.sh) y ejecuta `sh install.sh` si existe un binario para tu plataforma. El instalador verifica la suma antes de copiar el programa a `~/.local/bin`. Puedes indicar una etiqueta con `MINIDB_VERSION`, cambiar el destino con `MINIDB_INSTALL_DIR` o fijar una suma obtenida por un canal independiente con `MINIDB_SHA256`. La suma publicada junto al binario depende de la misma cuenta de distribución.

</details>

## Funciones del motor

- **Esquema y escritura** — `INT`, `TEXT`, `BOOL`, `NULL`, claves primarias, `CREATE TABLE`, `ALTER TABLE ... ADD COLUMN`, `INSERT`, `UPDATE`, `DELETE`, `DROP TABLE` y `SHOW TABLES`.
- **Consultas** — `DISTINCT`, comparaciones, `AND`, `OR`, `NOT`, `IS NULL`, `LIKE`, `BETWEEN`, `INNER JOIN`, `LEFT JOIN`, `GROUP BY`, `HAVING`, `COUNT`, `SUM`, `AVG`, `MIN`, `MAX`, `ORDER BY` y `LIMIT`.
- **Índices** — `CREATE INDEX` y `DROP INDEX` para una columna entera. Usa `EXPLAIN` para ver el plan elegido. Cuando el orden y los filtros lo permiten, la búsqueda termina al alcanzar el límite.
- **Almacenamiento** — Páginas con ranuras, caché LRU y registro de escritura anticipada (WAL). `COUNT(*)` sin filtros lee las cabeceras de las páginas. La [guía de arquitectura](docs/architecture.md) detalla el formato y la recuperación.

## Uso seguro y límites

miniDB está pensado para aprender y trabajar con datos locales de confianza. Carece de autenticación, cifrado y controles de acceso de red. Quien pueda leer los archivos puede leer los datos.

- Mantén `demo.db` y `demo.db.wal` juntos en un directorio privado sobre un sistema de archivos local con bloqueo. Solo una sesión puede abrirlos a la vez. Cierra miniDB antes de copiar o restaurar ambos archivos.
- En Unix, miniDB solicita permisos exclusivos para el propietario al crear la base, el WAL y las exportaciones CSV. Revisa los permisos de los archivos existentes. Usa archivos regulares y evita enlaces.
- Al reabrir, miniDB recupera las transacciones confirmadas en el WAL. CRC32 permite detectar daños accidentales. No autentica los cambios. Abre solo archivos y scripts de confianza y evita concatenar entradas externas en las consultas.
- Cada fila codificada admite hasta 4076 bytes. Cada sentencia admite 16 383 tokens, 32 niveles combinados de paréntesis y `EXPLAIN`, y 128 apariciones en total de `AND`, `OR` y `NOT`. Las transacciones mantienen las páginas modificadas en memoria. Ajusta los lotes a la RAM disponible.

## Pruebas y rendimiento

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
cargo run --release --locked --example benchmark
```

El [benchmark](examples/benchmark.rs) crea una base temporal con 10 000 filas. Compara consultas con y sin índice y verifica que ambos planes devuelvan la misma cantidad total de filas. Repite las mediciones en el mismo equipo. [Consulta los resultados y el método](docs/benchmarks.md).
