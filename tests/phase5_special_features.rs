use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use minidb::error::DbError;
use minidb::executor::{ExecutionResult, Executor};
use minidb::repl::Repl;
use minidb::storage::Value;
use minidb::transactions::wal_path_for;

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempFile {
    path: PathBuf,
}

impl TempFile {
    fn new(name: &str, ext: &str) -> Self {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "minidb_special_{name}_{}_{id}.{ext}",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(wal_path_for(&path));
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        let _ = fs::remove_file(wal_path_for(&self.path));
    }
}

#[test]
fn update_maintains_btree_indexes_relocates_pages_and_enforces_pk() {
    let db_file = TempFile::new("update_idx", "db");

    {
        let mut exec = Executor::open(db_file.path()).unwrap();
        exec.execute_sql("CREATE TABLE users (id INT PRIMARY KEY, name TEXT, age INT);")
            .unwrap();
        exec.execute_sql("CREATE INDEX idx_age ON users (age);")
            .unwrap();
        exec.execute_sql("INSERT INTO users VALUES (1, 'Carlos', 22);")
            .unwrap();
        exec.execute_sql("INSERT INTO users VALUES (2, 'Laura', 25);")
            .unwrap();

        // Actualizar edad y nombre grande (sincroniza índice secundario `idx_age`)
        let big_name = "Laura ".to_string() + &"X".repeat(2500);
        let upd_sql = format!("UPDATE users SET age = 31, name = '{big_name}' WHERE id = 2;");
        assert_eq!(
            exec.execute_sql(&upd_sql).unwrap(),
            ExecutionResult::RowsUpdated(1)
        );

        // El valor viejo (25) ya no debe encontrarse en el índice; el nuevo (31) sí
        let old_lookup = exec
            .execute_sql("SELECT id FROM users WHERE age = 25;")
            .unwrap();
        assert_eq!(
            old_lookup,
            ExecutionResult::QueryResult {
                columns: vec!["id".into()],
                rows: vec![],
            }
        );
        let new_lookup = exec
            .execute_sql("SELECT id, age FROM users WHERE age = 31;")
            .unwrap();
        assert_eq!(
            new_lookup,
            ExecutionResult::QueryResult {
                columns: vec!["id".into(), "age".into()],
                rows: vec![vec![Value::Int(2), Value::Int(31)]],
            }
        );

        // UPDATE que duplicaría una PRIMARY KEY debe rechazarse sin modificar filas
        assert!(matches!(
            exec.execute_sql("UPDATE users SET id = 1 WHERE id = 2;"),
            Err(DbError::ExecutionError(_))
        ));
    }

    // Reabrir y verificar persistencia del UPDATE + índice actualizado
    {
        let mut exec = Executor::open(db_file.path()).unwrap();
        let res = exec
            .execute_sql("SELECT id, age FROM users WHERE age = 31;")
            .unwrap();
        assert_eq!(
            res,
            ExecutionResult::QueryResult {
                columns: vec!["id".into(), "age".into()],
                rows: vec![vec![Value::Int(2), Value::Int(31)]],
            }
        );
    }
}

#[test]
fn inner_join_hash_join_and_group_by_aggregates() {
    let mut exec = Executor::new();
    exec.execute_sql("CREATE TABLE users (id INT PRIMARY KEY, name TEXT, age INT);")
        .unwrap();
    exec.execute_sql("CREATE TABLE orders (id INT PRIMARY KEY, user_id INT, amount INT);")
        .unwrap();

    exec.execute_sql("INSERT INTO users VALUES (1, 'Carlos', 22);")
        .unwrap();
    exec.execute_sql("INSERT INTO users VALUES (2, 'Laura', 25);")
        .unwrap();
    exec.execute_sql("INSERT INTO users VALUES (3, 'Mateo', 30);")
        .unwrap();

    exec.execute_sql("INSERT INTO orders VALUES (10, 1, 50);")
        .unwrap();
    exec.execute_sql("INSERT INTO orders VALUES (11, 2, 120);")
        .unwrap();
    exec.execute_sql("INSERT INTO orders VALUES (12, 2, 80);")
        .unwrap();
    exec.execute_sql("INSERT INTO orders VALUES (13, NULL, 999);")
        .unwrap();

    // Verificar EXPLAIN de HashJoin + HashAggregate
    let plan = exec
        .execute_sql(
            "EXPLAIN SELECT users.name, COUNT(orders.id), SUM(orders.amount) FROM users INNER JOIN orders ON users.id = orders.user_id GROUP BY users.name ORDER BY users.name ASC;",
        )
        .unwrap();
    assert_eq!(
        plan,
        ExecutionResult::Explain(
            "HashJoin(users JOIN orders ON users.id = orders.user_id) -> HashAggregate(group_by=users.name) -> Sort(users.name ASC)"
                .into()
        )
    );

    // Ejecutar JOIN + GROUP BY + COUNT + SUM + AVG + MIN + MAX
    let joined_agg = exec
        .execute_sql(
            "SELECT users.name, COUNT(orders.id), SUM(orders.amount), AVG(orders.amount), MIN(orders.amount), MAX(orders.amount) FROM users INNER JOIN orders ON users.id = orders.user_id GROUP BY users.name ORDER BY users.name ASC;",
        )
        .unwrap();
    assert_eq!(
        joined_agg,
        ExecutionResult::QueryResult {
            columns: vec![
                "users.name".into(),
                "COUNT(orders.id)".into(),
                "SUM(orders.amount)".into(),
                "AVG(orders.amount)".into(),
                "MIN(orders.amount)".into(),
                "MAX(orders.amount)".into(),
            ],
            rows: vec![
                vec![
                    Value::Text("Carlos".into()),
                    Value::Int(1),
                    Value::Int(50),
                    Value::Float(50.0),
                    Value::Int(50),
                    Value::Int(50),
                ],
                vec![
                    Value::Text("Laura".into()),
                    Value::Int(2),
                    Value::Int(200),
                    Value::Float(100.0),
                    Value::Int(80),
                    Value::Int(120),
                ],
            ],
        }
    );

    // Columna ambigua (`id` existe en users y orders) debe devolver error claro
    assert!(matches!(
        exec.execute_sql("SELECT id FROM users INNER JOIN orders ON users.id = orders.user_id;"),
        Err(DbError::ExecutionError(msg)) if msg.contains("ambigua")
    ));

    // Agregaciones globales en tabla vacía
    exec.execute_sql("CREATE TABLE empty_t (x INT);").unwrap();
    let empty_agg = exec
        .execute_sql("SELECT COUNT(*), SUM(x), AVG(x) FROM empty_t;")
        .unwrap();
    assert_eq!(
        empty_agg,
        ExecutionResult::QueryResult {
            columns: vec!["COUNT(*)".into(), "SUM(x)".into(), "AVG(x)".into()],
            rows: vec![vec![Value::Int(0), Value::Null, Value::Null]],
        }
    );
}

#[test]
fn xray_dot_commands_render_pages_btree_stats_and_help() {
    let mut repl = Repl::new();
    let mut script = String::from(
        "CREATE TABLE users (id INT PRIMARY KEY, name TEXT, age INT);\n\
         CREATE INDEX idx_age ON users (age);\n",
    );
    // Insertar 320 filas para que el B+ Tree haga split y tenga nodo interno + hojas enlazadas
    script.push_str("BEGIN;\n");
    for i in 1..=320 {
        script.push_str(&format!(
            "INSERT INTO users VALUES ({i}, 'user_{i}', {});\n",
            18 + (i % 50)
        ));
    }
    script.push_str("COMMIT;\n.stats\n.pages\n.btree users id\n.help\nEXIT\n");

    let mut out = Vec::new();
    repl.run(Cursor::new(script.as_bytes()), &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();

    assert!(
        text.contains("=== miniDB Rayos X: Estadísticas ==="),
        "{text}"
    );
    assert!(text.contains("Buffer Pool LRU:"), "{text}");
    assert!(
        text.contains("=== miniDB Rayos X: Mapa de Páginas"),
        "{text}"
    );
    assert!(text.contains("MINIDB01 v1"), "{text}");
    assert!(text.contains("Slotted |"), "{text}");
    assert!(text.contains("B+Inner |"), "{text}");
    assert!(text.contains("B+Leaf  |"), "{text}");
    assert!(
        text.contains("=== miniDB Rayos X: Índice 'pk_users_id' en users.id ==="),
        "{text}"
    );
    assert!(text.contains("altura=2"), "{text}");
    assert!(text.contains("Interno]"), "{text}");
    assert!(text.contains("Hoja]"), "{text}");
    assert!(text.contains("=== miniDB — Guía Rápida ==="), "{text}");
}

#[test]
fn csv_export_import_roundtrip_and_atomic_rollback_on_bad_row() {
    let db_file = TempFile::new("csv_db", "db");
    let csv_file = TempFile::new("csv_data", "csv");
    let bad_csv = TempFile::new("csv_bad", "csv");

    let csv_path_str = csv_file.path().to_str().unwrap();
    let bad_csv_str = bad_csv.path().to_str().unwrap();

    let mut repl = Repl::open(db_file.path()).unwrap();
    let script = format!(
        "CREATE TABLE people (id INT PRIMARY KEY, name TEXT, age INT, active BOOL);\n\
         INSERT INTO people VALUES (1, 'Pérez, Carlos', 22, TRUE);\n\
         INSERT INTO people VALUES (2, 'Laura \"Dev\"', NULL, FALSE);\n\
         .export people {csv_path_str}\n\
         CREATE TABLE copy_people (id INT PRIMARY KEY, name TEXT, age INT, active BOOL);\n\
         .import {csv_path_str} copy_people\n\
         SELECT id, name, age, active FROM copy_people ORDER BY id ASC;\n\
         EXIT\n"
    );

    let mut out = Vec::new();
    repl.run(Cursor::new(script.as_bytes()), &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("OK (2 filas exportadas"), "{text}");
    assert!(
        text.contains("OK (2 filas importadas en 'copy_people')"),
        "{text}"
    );
    assert!(
        text.contains("1\tPérez, Carlos\t22\ttrue\n2\tLaura \"Dev\"\tNULL\tfalse\n"),
        "{text}"
    );

    // Probar atomicidad: un CSV con error en la línea 3 no debe insertar nada
    fs::write(
        bad_csv.path(),
        "id,name,age,active\n10,Valido,20,true\n11,Malo,no_es_entero,false\n",
    )
    .unwrap();

    drop(repl);
    let mut repl2 = Repl::open(db_file.path()).unwrap();
    let script2 = format!(
        "CREATE TABLE atomic_t (id INT PRIMARY KEY, name TEXT, age INT, active BOOL);\n\
         .import {bad_csv_str} atomic_t\n\
         SELECT COUNT(*) FROM atomic_t;\n\
         EXIT\n"
    );
    let mut out2 = Vec::new();
    repl2
        .run(Cursor::new(script2.as_bytes()), &mut out2)
        .unwrap();
    let text2 = String::from_utf8(out2).unwrap();
    assert!(
        text2.contains("Error: error de ejecución: CSV línea 3"),
        "{text2}"
    );
    assert!(text2.contains("COUNT(*)\n0\n"), "{text2}");
}

#[test]
fn sql_script_file_works_via_cli_and_repl_read() {
    let db_file = TempFile::new("sql_script_db", "db");
    let setup_sql = TempFile::new("setup", "sql");
    let query_sql = TempFile::new("query", "sql");
    let bad_sql = TempFile::new("bad", "sql");

    fs::write(
        setup_sql.path(),
        "\
-- Script inicial con comentarios y punto y coma dentro de texto
CREATE TABLE books (
    id INT PRIMARY KEY,
    title TEXT,
    pages INT
);
INSERT INTO books VALUES (1, 'Rust; Sistemas', 500);
INSERT INTO books VALUES (2, 'Bases de Datos', 320);
",
    )
    .unwrap();

    fs::write(
        query_sql.path(),
        "SELECT id, title FROM books WHERE pages > 400;\n",
    )
    .unwrap();

    fs::write(bad_sql.path(), "SELECT * FROM tabla_inexistente;\n").unwrap();

    let bin = env!("CARGO_BIN_EXE_minidb");

    // 1. Ejecutar `minidb database.db setup.sql` desde CLI
    let run1 = std::process::Command::new(bin)
        .arg(db_file.path())
        .arg(setup_sql.path())
        .output()
        .expect("ejecutar setup.sql");
    assert!(
        run1.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&run1.stderr)
    );

    // 2. Ejecutar `minidb database.db -f query.sql` en un segundo proceso (sin prompts!)
    let run2 = std::process::Command::new(bin)
        .arg(db_file.path())
        .arg("-f")
        .arg(query_sql.path())
        .output()
        .expect("ejecutar query.sql");
    assert!(run2.status.success());
    let stdout2 = String::from_utf8(run2.stdout).unwrap();
    assert_eq!(stdout2, "id\ttitle\n1\tRust; Sistemas\n");

    // 3. Script con error debe salir con código distinto de 0
    let run_bad = std::process::Command::new(bin)
        .arg(db_file.path())
        .arg(bad_sql.path())
        .output()
        .expect("ejecutar bad.sql");
    assert!(!run_bad.status.success());

    // 4. Comando `.read` dentro del REPL
    let mut repl = Repl::open(db_file.path()).unwrap();
    let script = format!(".read {}\nEXIT\n", query_sql.path().to_str().unwrap());
    let mut out = Vec::new();
    repl.run(Cursor::new(script.as_bytes()), &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("id\ttitle\n1\tRust; Sistemas\n"), "{text}");
}

#[test]
fn left_join_having_distinct_like_between_is_null_alter_and_drop_index() {
    let db_file = TempFile::new("advanced_sql", "db");

    {
        let mut exec = Executor::open(db_file.path()).unwrap();
        exec.execute_sql(
            "CREATE TABLE IF NOT EXISTS users (id INT PRIMARY KEY, name TEXT, age INT);",
        )
        .unwrap();
        // Idempotencia con IF NOT EXISTS
        exec.execute_sql("CREATE TABLE IF NOT EXISTS users (id INT);")
            .unwrap();
        exec.execute_sql("CREATE TABLE orders (id INT PRIMARY KEY, user_id INT, amount INT);")
            .unwrap();
        exec.execute_sql("CREATE INDEX IF NOT EXISTS idx_u_age ON users (age);")
            .unwrap();

        exec.execute_sql("INSERT INTO users VALUES (1, 'Carlos', 22);")
            .unwrap();
        exec.execute_sql("INSERT INTO users VALUES (2, 'Laura', 25);")
            .unwrap();
        exec.execute_sql("INSERT INTO users VALUES (3, 'Mateo', 25);")
            .unwrap();
        exec.execute_sql("INSERT INTO users VALUES (4, 'Lucia', NULL);")
            .unwrap();

        exec.execute_sql("INSERT INTO orders VALUES (10, 1, 50);")
            .unwrap();
        exec.execute_sql("INSERT INTO orders VALUES (11, 2, 120);")
            .unwrap();
        exec.execute_sql("INSERT INTO orders VALUES (12, 2, 80);")
            .unwrap();

        // FastHeaderCount en EXPLAIN y ejecución
        assert_eq!(
            exec.execute_sql("EXPLAIN SELECT COUNT(*) FROM users;")
                .unwrap(),
            ExecutionResult::Explain("FastHeaderCount(table=users)".into())
        );
        assert_eq!(
            exec.execute_sql("SELECT COUNT(*) FROM users;").unwrap(),
            ExecutionResult::QueryResult {
                columns: vec!["COUNT(*)".into()],
                rows: vec![vec![Value::Int(4)]],
            }
        );

        // BETWEEN usa IndexScan automáticamente!
        assert_eq!(
            exec.execute_sql("EXPLAIN SELECT name FROM users WHERE age BETWEEN 22 AND 25;")
                .unwrap(),
            ExecutionResult::Explain(
                "IndexScan(table=users, index=idx_u_age, range=[22, 25])".into()
            )
        );

        // DISTINCT + IS NOT NULL
        assert_eq!(
            exec.execute_sql(
                "SELECT DISTINCT age FROM users WHERE age IS NOT NULL ORDER BY age ASC;",
            )
            .unwrap(),
            ExecutionResult::QueryResult {
                columns: vec!["age".into()],
                rows: vec![vec![Value::Int(22)], vec![Value::Int(25)]],
            }
        );

        // IS NULL + LIKE
        assert_eq!(
            exec.execute_sql("SELECT name FROM users WHERE age IS NULL AND name LIKE 'Lu_ia';")
                .unwrap(),
            ExecutionResult::QueryResult {
                columns: vec!["name".into()],
                rows: vec![vec![Value::Text("Lucia".into())]],
            }
        );

        // LEFT JOIN preserva a Mateo y Lucia con amount = NULL; HAVING filtra grupos
        let left_res = exec
            .execute_sql(
                "SELECT users.name, COUNT(orders.id) FROM users LEFT JOIN orders ON users.id = orders.user_id GROUP BY users.name HAVING COUNT(orders.id) = 0 ORDER BY users.name ASC;",
            )
            .unwrap();
        assert_eq!(
            left_res,
            ExecutionResult::QueryResult {
                columns: vec!["users.name".into(), "COUNT(orders.id)".into()],
                rows: vec![
                    vec![Value::Text("Lucia".into()), Value::Int(0)],
                    vec![Value::Text("Mateo".into()), Value::Int(0)],
                ],
            }
        );

        // ALTER TABLE ADD COLUMN (O(1), filas previas -> NULL)
        exec.execute_sql("ALTER TABLE users ADD COLUMN country TEXT;")
            .unwrap();
        exec.execute_sql("INSERT INTO users VALUES (5, 'Sofia', 28, 'Ecuador');")
            .unwrap();

        // DROP INDEX + DROP TABLE IF EXISTS
        exec.execute_sql("DROP INDEX idx_u_age;").unwrap();
        exec.execute_sql("DROP INDEX IF EXISTS idx_u_age;").unwrap();
        exec.execute_sql("DROP TABLE IF EXISTS no_existe;").unwrap();
    }

    // Reabrir y verificar que la columna añadida por ALTER TABLE persiste
    {
        let mut exec = Executor::open(db_file.path()).unwrap();
        let res = exec
            .execute_sql("SELECT name, country FROM users WHERE id = 1 OR id = 5 ORDER BY id ASC;")
            .unwrap();
        assert_eq!(
            res,
            ExecutionResult::QueryResult {
                columns: vec!["name".into(), "country".into()],
                rows: vec![
                    vec![Value::Text("Carlos".into()), Value::Null],
                    vec![Value::Text("Sofia".into()), Value::Text("Ecuador".into())],
                ],
            }
        );
    }
}

#[test]
fn repl_output_modes_table_json_csv_and_timer() {
    let mut repl = Repl::new();
    let script = "\
CREATE TABLE users (id INT, name TEXT);
INSERT INTO users VALUES (1, 'Laura');
.timer on
.mode table
SELECT * FROM users;
.mode json
SELECT * FROM users;
.mode csv
SELECT * FROM users;
EXIT
";
    let mut out = Vec::new();
    repl.run(Cursor::new(script.as_bytes()), &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();

    assert!(text.contains("┌────┬───────┐"), "{text}");
    assert!(text.contains("│ 1  │ Laura │"), "{text}");
    assert!(text.contains("\"id\": 1, \"name\": \"Laura\""), "{text}");
    assert!(text.contains("id,name\n1,Laura\n"), "{text}");
    assert!(text.contains("Time: "), "{text}");
}

#[test]
fn csv_export_never_replaces_existing_data() {
    use minidb::csv::export_table_to_csv;
    let output = TempFile::new("safe_export", "csv");
    let mut exec = Executor::new();
    exec.execute_sql("CREATE TABLE t (id INT)").unwrap();
    export_table_to_csv(exec.database_mut(), "t", output.path()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(output.path()).unwrap().permissions().mode() & 0o077,
            0
        );
    }
    fs::write(output.path(), "preserve").unwrap();
    assert!(export_table_to_csv(exec.database_mut(), "t", output.path()).is_err());
    assert_eq!(fs::read_to_string(output.path()).unwrap(), "preserve");
}

#[test]
fn limits_apply_after_filtering_ordering_and_distinct() {
    let mut exec = Executor::new();
    exec.execute_sql_script(
        "CREATE TABLE t (id INT PRIMARY KEY, n INT);
        INSERT INTO t VALUES (1, 7);
        INSERT INTO t VALUES (2, 7);
        INSERT INTO t VALUES (3, 8);",
    )
    .unwrap();
    for sql in [
        "SELECT * FROM t LIMIT 0",
        "SELECT COUNT(*) FROM t LIMIT 0",
        "SELECT DISTINCT n FROM t LIMIT 0",
        "SELECT id FROM t WHERE id > 0 LIMIT 0",
    ] {
        let ExecutionResult::QueryResult { rows, .. } = exec.execute_sql(sql).unwrap() else {
            panic!()
        };
        assert!(rows.is_empty(), "{sql}");
    }
    for (sql, expected) in [
        ("SELECT id FROM t WHERE n = 8 LIMIT 1", vec![3]),
        ("SELECT id FROM t ORDER BY n DESC LIMIT 1", vec![3]),
        ("SELECT DISTINCT n FROM t LIMIT 2", vec![7, 8]),
        ("SELECT n FROM t WHERE id > 0 AND n = 8 LIMIT 1", vec![8]),
    ] {
        let ExecutionResult::QueryResult { rows, .. } = exec.execute_sql(sql).unwrap() else {
            panic!()
        };
        assert_eq!(
            rows,
            expected
                .into_iter()
                .map(|i| vec![Value::Int(i)])
                .collect::<Vec<_>>(),
            "{sql}"
        );
    }
}

#[test]
fn rejects_excessive_sql_complexity_and_keeps_session_usable() {
    let mut exec = Executor::new();
    for sql in [
        format!("{}SHOW TABLES", "EXPLAIN ".repeat(40)),
        format!("SELECT * FROM t WHERE {}TRUE", "NOT ".repeat(150)),
        format!("SELECT * FROM t WHERE {}TRUE", "FALSE OR ".repeat(150)),
        format!(
            "SELECT * FROM t WHERE {}TRUE{}",
            "(".repeat(40),
            ")".repeat(40)
        ),
        format!("SELECT {}a FROM t", "a,".repeat(8300)),
    ] {
        assert!(matches!(
            exec.execute_sql(&sql),
            Err(DbError::SyntaxError(_))
        ));
    }
    exec.execute_sql("SHOW TABLES").unwrap();
}
