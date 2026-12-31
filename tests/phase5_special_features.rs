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

#[test]
fn three_valued_null_logic_under_not_between_and_or_in_where_and_having() {
    let mut exec = Executor::new();
    exec.execute_sql_script(
        "CREATE TABLE people (id INT PRIMARY KEY, grp TEXT, age INT);
        INSERT INTO people VALUES (1, 'A', 15);
        INSERT INTO people VALUES (2, 'A', 25);
        INSERT INTO people VALUES (3, 'B', 35);
        INSERT INTO people VALUES (4, 'B', NULL);
        INSERT INTO people VALUES (5, 'C', NULL);",
    )
    .unwrap();

    let query_ids = |exec: &mut Executor, sql: &str| -> Vec<i64> {
        let ExecutionResult::QueryResult { rows, .. } = exec.execute_sql(sql).unwrap() else {
            panic!("esperado QueryResult para {sql}");
        };
        rows.into_iter()
            .map(|r| match r[0] {
                Value::Int(n) => n,
                ref other => panic!("esperado Int, recibido {other:?}"),
            })
            .collect()
    };

    // NULL no debe aparecer bajo NOT BETWEEN ni bajo NOT (a OR b)
    assert_eq!(
        query_ids(
            &mut exec,
            "SELECT id FROM people WHERE age NOT BETWEEN 20 AND 30 ORDER BY id ASC;",
        ),
        vec![1, 3]
    );
    assert_eq!(
        query_ids(
            &mut exec,
            "SELECT id FROM people WHERE NOT (age = 20 OR age = 30) ORDER BY id ASC;",
        ),
        vec![1, 2, 3]
    );
    // NULL AND FALSE = FALSE -> NOT FALSE = TRUE (filas 4 y 5 cumplen); NULL AND TRUE = NULL (fila 4 excluida)
    assert_eq!(
        query_ids(
            &mut exec,
            "SELECT id FROM people WHERE NOT (age = 25 AND grp = 'A') ORDER BY id ASC;",
        ),
        vec![1, 3, 4, 5]
    );
    assert_eq!(
        query_ids(
            &mut exec,
            "SELECT id FROM people WHERE NOT (age = 25 AND grp = 'B') ORDER BY id ASC;",
        ),
        vec![1, 2, 3, 5]
    );
    // NULL OR TRUE = TRUE -> NOT TRUE = FALSE; NULL OR FALSE = NULL -> NOT NULL = NULL
    assert_eq!(
        query_ids(
            &mut exec,
            "SELECT id FROM people WHERE NOT (age = 15 OR grp = 'B') ORDER BY id ASC;",
        ),
        vec![2]
    );
    // BETWEEN con cota NULL: 15 NOT BETWEEN 20 AND NULL => NOT (FALSE AND NULL) => TRUE
    assert_eq!(
        query_ids(
            &mut exec,
            "SELECT id FROM people WHERE age NOT BETWEEN 20 AND NULL ORDER BY id ASC;",
        ),
        vec![1]
    );

    // Misma lógica 3VL en HAVING: grupo 'C' tiene SUM(age) = NULL y no debe colarse tras NOT
    let having_between = exec
        .execute_sql(
            "SELECT grp FROM people GROUP BY grp HAVING SUM(age) NOT BETWEEN 36 AND 50 ORDER BY grp ASC;",
        )
        .unwrap();
    assert_eq!(
        having_between,
        ExecutionResult::QueryResult {
            columns: vec!["grp".into()],
            rows: vec![vec![Value::Text("B".into())]],
        }
    );
    let having_not_or = exec
        .execute_sql(
            "SELECT grp FROM people GROUP BY grp HAVING NOT (SUM(age) = 40 OR SUM(age) = 99) ORDER BY grp ASC;",
        )
        .unwrap();
    assert_eq!(
        having_not_or,
        ExecutionResult::QueryResult {
            columns: vec!["grp".into()],
            rows: vec![vec![Value::Text("B".into())]],
        }
    );
}

#[test]
fn writes_and_index_creation_after_alter_table_add_column() {
    let db_file = TempFile::new("alter_writes", "db");

    {
        let mut exec = Executor::open(db_file.path()).unwrap();
        exec.execute_sql_script(
            "CREATE TABLE items (id INT PRIMARY KEY, name TEXT);
            INSERT INTO items VALUES (1, 'old1');
            INSERT INTO items VALUES (2, 'old2');
            INSERT INTO items VALUES (3, 'old3');
            ALTER TABLE items ADD COLUMN score INT;",
        )
        .unwrap();

        // UPDATE, DELETE y CREATE INDEX sobre filas escritas antes del ALTER TABLE
        assert_eq!(
            exec.execute_sql("UPDATE items SET score = 100 WHERE id = 1;")
                .unwrap(),
            ExecutionResult::RowsUpdated(1)
        );
        assert_eq!(
            exec.execute_sql("UPDATE items SET name = 'old2_mod' WHERE id = 2;")
                .unwrap(),
            ExecutionResult::RowsUpdated(1)
        );
        assert_eq!(
            exec.execute_sql("DELETE FROM items WHERE id = 3;").unwrap(),
            ExecutionResult::RowsAffected(1)
        );
        exec.execute_sql("CREATE INDEX idx_score ON items (score);")
            .unwrap();
        exec.execute_sql("INSERT INTO items VALUES (4, 'new4', 200);")
            .unwrap();

        assert_eq!(
            exec.execute_sql("SELECT id, name FROM items WHERE score = 100;")
                .unwrap(),
            ExecutionResult::QueryResult {
                columns: vec!["id".into(), "name".into()],
                rows: vec![vec![Value::Int(1), Value::Text("old1".into())]],
            }
        );
    }

    {
        let mut reopened = Executor::open(db_file.path()).unwrap();
        assert_eq!(
            reopened
                .execute_sql("SELECT id, name, score FROM items ORDER BY id ASC;")
                .unwrap(),
            ExecutionResult::QueryResult {
                columns: vec!["id".into(), "name".into(), "score".into()],
                rows: vec![
                    vec![Value::Int(1), Value::Text("old1".into()), Value::Int(100)],
                    vec![Value::Int(2), Value::Text("old2_mod".into()), Value::Null],
                    vec![Value::Int(4), Value::Text("new4".into()), Value::Int(200)],
                ],
            }
        );
        assert_eq!(
            reopened
                .execute_sql("SELECT id FROM items WHERE score = 200;")
                .unwrap(),
            ExecutionResult::QueryResult {
                columns: vec!["id".into()],
                rows: vec![vec![Value::Int(4)]],
            }
        );
    }
}

#[test]
fn nested_between_parses_in_linear_memory() {
    use minidb::parser::Parser;

    let mut expr = String::from("1");
    for _ in 0..30 {
        expr = format!("({expr} BETWEEN 0 AND 2)");
    }
    let sql = format!("SELECT * FROM t WHERE {expr};");
    assert!(Parser::parse_sql(&sql).is_ok());
}

#[test]
fn distinct_with_group_by_sum_overflow_and_fastcount_order_by_validation() {
    let mut exec = Executor::new();
    exec.execute_sql_script(
        "CREATE TABLE sales (dept TEXT, amount INT);
        INSERT INTO sales VALUES ('eng', 10);
        INSERT INTO sales VALUES ('ops', 20);
        INSERT INTO sales VALUES ('hr', 30);
        INSERT INTO sales VALUES ('hr', 40);",
    )
    .unwrap();

    // Dos departamentos tienen COUNT(*) = 1; DISTINCT debe devolver una sola fila con 1 y otra con 2.
    let res = exec
        .execute_sql("SELECT DISTINCT COUNT(*) FROM sales GROUP BY dept;")
        .unwrap();
    let ExecutionResult::QueryResult { mut rows, .. } = res else {
        panic!("esperado QueryResult");
    };
    rows.sort_by_key(|r| match r[0] {
        Value::Int(n) => n,
        _ => panic!(),
    });
    assert_eq!(rows, vec![vec![Value::Int(1)], vec![Value::Int(2)]]);

    // FastCount no debe saltarse la validación de ORDER BY
    assert!(matches!(
        exec.execute_sql("SELECT COUNT(*) FROM sales ORDER BY bogus_col;"),
        Err(DbError::ExecutionError(_))
    ));

    // SUM no debe saturar silenciosamente ni depender del orden de filas
    exec.execute_sql_script(
        "CREATE TABLE bigs (v INT);
        INSERT INTO bigs VALUES (9223372036854775800);
        INSERT INTO bigs VALUES (100);
        INSERT INTO bigs VALUES (-100);",
    )
    .unwrap();
    assert_eq!(
        exec.execute_sql("SELECT SUM(v) FROM bigs;").unwrap(),
        ExecutionResult::QueryResult {
            columns: vec!["SUM(v)".into()],
            rows: vec![vec![Value::Int(9223372036854775800)]],
        }
    );
    exec.execute_sql("INSERT INTO bigs VALUES (100);").unwrap();
    assert!(matches!(
        exec.execute_sql("SELECT SUM(v) FROM bigs;"),
        Err(DbError::ExecutionError(_))
    ));
}

#[test]
fn csv_single_column_null_roundtrip_bom_import_and_json_control_chars() {
    use minidb::csv::{export_table_to_csv, import_csv_into_table};

    let csv_null = TempFile::new("single_col_null", "csv");
    let csv_bom = TempFile::new("utf8_bom", "csv");

    let mut exec = Executor::new();
    exec.execute_sql_script(
        "CREATE TABLE notes (body TEXT);
        INSERT INTO notes VALUES ('hola');
        INSERT INTO notes VALUES (NULL);
        INSERT INTO notes VALUES ('mundo');
        CREATE TABLE notes_copy (body TEXT);",
    )
    .unwrap();
    assert_eq!(
        export_table_to_csv(exec.database_mut(), "notes", csv_null.path()).unwrap(),
        3
    );
    assert_eq!(
        import_csv_into_table(exec.database_mut(), csv_null.path(), "notes_copy").unwrap(),
        3
    );
    assert_eq!(
        exec.execute_sql("SELECT body FROM notes_copy;").unwrap(),
        ExecutionResult::QueryResult {
            columns: vec!["body".into()],
            rows: vec![
                vec![Value::Text("hola".into())],
                vec![Value::Null],
                vec![Value::Text("mundo".into())],
            ],
        }
    );

    // CSV con UTF-8 BOM (común desde Excel/Windows)
    fs::write(csv_bom.path(), "\u{FEFF}id,name\r\n1,Ana\r\n2,Beto\r\n").unwrap();
    exec.execute_sql("CREATE TABLE bom_users (id INT PRIMARY KEY, name TEXT);")
        .unwrap();
    assert_eq!(
        import_csv_into_table(exec.database_mut(), csv_bom.path(), "bom_users").unwrap(),
        2
    );
    assert_eq!(
        exec.execute_sql("SELECT id, name FROM bom_users ORDER BY id ASC;")
            .unwrap(),
        ExecutionResult::QueryResult {
            columns: vec!["id".into(), "name".into()],
            rows: vec![
                vec![Value::Int(1), Value::Text("Ana".into())],
                vec![Value::Int(2), Value::Text("Beto".into())],
            ],
        }
    );

    // Escape de caracteres de control ASCII (< 0x20) en `.mode json`
    let mut repl = Repl::new();
    let script = "CREATE TABLE ctrl (msg TEXT);\n\
                  INSERT INTO ctrl VALUES ('a\x00\x08\x1bb');\n\
                  .mode json\n\
                  SELECT msg FROM ctrl;\n\
                  EXIT\n";
    let mut out = Vec::new();
    repl.run(Cursor::new(script.as_bytes()), &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.contains("\"msg\": \"a\\u0000\\u0008\\u001bb\""),
        "{text}"
    );
}

#[test]
fn join_on_rejects_type_mismatch_and_index_selection_is_deterministic() {
    let mut exec = Executor::new();
    exec.execute_sql_script(
        "CREATE TABLE users (id INT PRIMARY KEY, name TEXT, age INT, score INT);
        CREATE TABLE orders (id INT PRIMARY KEY, user_id INT);
        CREATE INDEX idx_age ON users (age);
        CREATE INDEX idx_score ON users (score);",
    )
    .unwrap();

    // JOIN ON con tipos incompatibles (TEXT = INT) debe fallar
    assert!(matches!(
        exec.execute_sql("SELECT users.id FROM users JOIN orders ON users.name = orders.id;"),
        Err(DbError::ExecutionError(_))
    ));

    // PK equality siempre gana a secondary equality y los empates se rompen por col_idx
    for _ in 0..10 {
        assert_eq!(
            exec.execute_sql("EXPLAIN SELECT * FROM users WHERE age = 25 AND id = 1;")
                .unwrap(),
            ExecutionResult::Explain(
                "IndexScan(table=users, index=pk_users_id, range=[1, 1])".into()
            )
        );
        assert_eq!(
            exec.execute_sql("EXPLAIN SELECT * FROM users WHERE score = 10 AND age = 25;")
                .unwrap(),
            ExecutionResult::Explain(
                "IndexScan(table=users, index=idx_age, range=[25, 25])".into()
            )
        );
    }
}

#[test]
fn drop_zeros_and_reuses_pages_and_bulk_inserts_use_free_space_hints() {
    use minidb::index::BPlusTree;

    let db_file = TempFile::new("freelist_hints", "db");
    let mut exec = Executor::open_with_cache_capacity(db_file.path(), 16).unwrap();
    exec.execute_sql("CREATE TABLE docs (id INT PRIMARY KEY, age INT, body TEXT);")
        .unwrap();
    exec.execute_sql("CREATE INDEX idx_age ON docs (age);")
        .unwrap();

    // Insertar 40 filas grandes (~2500 B c/u -> ~40 páginas): las pistas de espacio libre
    // deben evitar el escaneo cuadrático O(páginas^2) de páginas ya llenas.
    let big = "a".repeat(2500);
    exec.execute_sql("BEGIN;").unwrap();
    let stats_before = exec.database().cache_stats();
    for id in 1..=40 {
        exec.execute_sql(&format!(
            "INSERT INTO docs VALUES ({id}, {}, '{big}');",
            20 + (id % 5)
        ))
        .unwrap();
    }
    exec.execute_sql("COMMIT;").unwrap();
    let stats_after = exec.database().cache_stats();
    let page_accesses =
        (stats_after.hits + stats_after.misses) - (stats_before.hits + stats_before.misses);
    assert!(
        page_accesses < 700,
        "se esperaban accesos O(N) con pistas de espacio libre, pero hubo {page_accesses}"
    );

    // Recolectar páginas del índice secundario antes de DROP INDEX
    let idx_root = exec
        .database()
        .catalog()
        .get_schema("docs")
        .unwrap()
        .find_index_for_column(1)
        .unwrap()
        .root_page;
    let idx_pages = BPlusTree::collect_pages(exec.database_mut().pager_mut(), idx_root).unwrap();
    let pages_before_drop = exec.database().page_count();

    exec.execute_sql("DROP INDEX idx_age;").unwrap();
    for &pid in &idx_pages {
        let data = exec
            .database_mut()
            .pager_mut()
            .read_page(pid)
            .unwrap()
            .data();
        assert_eq!(data[0], 0, "página de índice liberada debe quedar vacía");
        assert!(
            data[8..].iter().all(|&b| b == 0),
            "claves de índice borrado no deben quedar legibles en disco"
        );
    }

    // Recrear el índice reutiliza las páginas liberadas sin hacer crecer el archivo
    exec.execute_sql("CREATE INDEX idx_age2 ON docs (age);")
        .unwrap();
    assert_eq!(exec.database().page_count(), pages_before_drop);

    // DROP TABLE libera y borra a ceros páginas de datos e índices, y recrear las reutiliza
    let data_pages: Vec<_> = exec
        .database()
        .catalog()
        .table_page_ownership()
        .into_iter()
        .find(|(s, _)| s.name == "docs")
        .unwrap()
        .1
        .to_vec();
    exec.execute_sql("DROP TABLE docs;").unwrap();
    for &pid in &data_pages {
        let data = exec
            .database_mut()
            .pager_mut()
            .read_page(pid)
            .unwrap()
            .data();
        assert_eq!(data[0], 0);
        assert!(data[8..].iter().all(|&b| b == 0));
    }

    exec.execute_sql("CREATE TABLE docs2 (id INT PRIMARY KEY, body TEXT);")
        .unwrap();
    exec.execute_sql("BEGIN;").unwrap();
    for id in 1..=20 {
        exec.execute_sql(&format!("INSERT INTO docs2 VALUES ({id}, '{big}');"))
            .unwrap();
    }
    exec.execute_sql("COMMIT;").unwrap();
    assert_eq!(
        exec.database().page_count(),
        pages_before_drop,
        "recrear tabla tras DROP TABLE debe reutilizar la freelist sin crecer"
    );
}
