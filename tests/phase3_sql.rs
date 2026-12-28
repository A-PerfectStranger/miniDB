use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use minidb::error::DbError;
use minidb::executor::{ExecutionResult, Executor};
use minidb::repl::Repl;
use minidb::storage::Value;

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDbFile {
    path: PathBuf,
}

impl TempDbFile {
    fn new(name: &str) -> Self {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "minidb_phase3_{name}_{}_{id}.db",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDbFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn run_minidb_cli(db_path: &Path, input: &str) -> String {
    let bin = env!("CARGO_BIN_EXE_minidb");
    let mut child = Command::new(bin)
        .arg(db_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("debería iniciar el binario minidb");

    {
        let stdin = child.stdin.as_mut().unwrap();
        stdin.write_all(input.as_bytes()).unwrap();
    }

    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "minidb falló: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn target_user_sql_workflow_persists_across_cli_restarts() {
    let db_file = TempDbFile::new("target_workflow");

    // Sesión 1: crear tabla multilínea, insertar filas y consultar con WHERE
    let session1 = "\
CREATE TABLE users (
    id INT,
    name TEXT,
    age INT
);
INSERT INTO users VALUES (1, 'Carlos', 22);
INSERT INTO users VALUES (2, 'Laura', 25);
SELECT * FROM users WHERE age > 23;
EXIT
";
    let out1 = run_minidb_cli(db_file.path(), session1);
    assert!(
        out1.contains("id\tname\tage\n2\tLaura\t25\n"),
        "salida real:\n{out1}"
    );

    // Sesión 2: reabrir database.db en un proceso nuevo y comprobar persistencia
    let session2 = "\
SHOW TABLES;
SELECT name, age FROM users WHERE age > 23;
EXIT
";
    let out2 = run_minidb_cli(db_file.path(), session2);
    assert!(
        out2.contains("users\n"),
        "SHOW TABLES debe listar 'users':\n{out2}"
    );
    assert!(
        out2.contains("name\tage\nLaura\t25\n"),
        "salida real:\n{out2}"
    );
}

#[test]
fn complex_where_predicates_booleans_nulls_and_projections() {
    let mut exec = Executor::new();
    exec.execute_sql(
        "CREATE TABLE employees (id INT PRIMARY KEY, name TEXT, age INT, active BOOL);",
    )
    .unwrap();
    exec.execute_sql("INSERT INTO employees VALUES (1, 'Ana', 30, TRUE);")
        .unwrap();
    exec.execute_sql("INSERT INTO employees VALUES (2, 'Beto', 20, FALSE);")
        .unwrap();
    exec.execute_sql("INSERT INTO employees VALUES (3, 'Clara', 35, TRUE);")
        .unwrap();
    exec.execute_sql("INSERT INTO employees (id, name, active) VALUES (4, 'Diego', TRUE);")
        .unwrap();

    // Precedencia: `OR` menor que `AND`, paréntesis, `NOT`, y `NULL` excluido de `age > 25`
    let res = exec
        .execute_sql(
            "SELECT name FROM employees WHERE (age > 25 AND active = TRUE) OR NOT active = TRUE;",
        )
        .unwrap();
    assert_eq!(
        res,
        ExecutionResult::QueryResult {
            columns: vec!["name".into()],
            rows: vec![
                vec![Value::Text("Ana".into())],
                vec![Value::Text("Beto".into())],
                vec![Value::Text("Clara".into())],
            ],
        }
    );

    // Diego tiene age = NULL y debe reflejarse al consultar sin filtro de edad
    let diego = exec
        .execute_sql("SELECT name, age FROM employees WHERE id = 4;")
        .unwrap();
    assert_eq!(
        diego,
        ExecutionResult::QueryResult {
            columns: vec!["name".into(), "age".into()],
            rows: vec![vec![Value::Text("Diego".into()), Value::Null]],
        }
    );
}

#[test]
fn enforces_primary_key_type_checking_and_schema_validation() {
    let mut exec = Executor::new();
    exec.execute_sql("CREATE TABLE users (id INT PRIMARY KEY, name TEXT, age INT);")
        .unwrap();
    exec.execute_sql("INSERT INTO users VALUES (1, 'Carlos', 22);")
        .unwrap();

    // PRIMARY KEY duplicada
    assert!(matches!(
        exec.execute_sql("INSERT INTO users VALUES (1, 'Otro', 30);"),
        Err(DbError::ExecutionError(_))
    ));
    // PRIMARY KEY nula
    assert!(matches!(
        exec.execute_sql("INSERT INTO users VALUES (NULL, 'Nulo', 30);"),
        Err(DbError::ExecutionError(_))
    ));
    // Tipo incompatible
    assert!(matches!(
        exec.execute_sql("INSERT INTO users VALUES (2, 999, 25);"),
        Err(DbError::ExecutionError(_))
    ));
    // Columna desconocida
    assert!(matches!(
        exec.execute_sql("SELECT salario FROM users;"),
        Err(DbError::ExecutionError(_))
    ));
    // Comparación entre tipos incompatibles
    assert!(matches!(
        exec.execute_sql("SELECT * FROM users WHERE age > 'veinte';"),
        Err(DbError::ExecutionError(_))
    ));
    // Tabla duplicada
    assert!(matches!(
        exec.execute_sql("CREATE TABLE USERS (id INT);"),
        Err(DbError::ExecutionError(_))
    ));
}

#[test]
fn delete_from_drop_table_and_semicolon_inside_quotes_persist() {
    let db_file = TempDbFile::new("delete_drop_quotes");

    {
        let mut repl = Repl::open(db_file.path()).unwrap();
        let script = "\
CREATE TABLE notes (id INT, body TEXT);
INSERT INTO notes VALUES (1, 'hola; mundo');
INSERT INTO notes VALUES (2, 'borrar esto');
DELETE FROM notes WHERE id = 2;
SELECT * FROM notes;
EXIT
";
        let mut out = Vec::new();
        repl.run(Cursor::new(script.as_bytes()), &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("OK (1 fila eliminada)\n"), "salida:\n{text}");
        assert!(
            text.contains("id\tbody\n1\thola; mundo\n"),
            "salida:\n{text}"
        );
    }

    // Reabrir, verificar que solo queda la fila 1 y luego hacer DROP TABLE
    {
        let mut exec = Executor::open(db_file.path()).unwrap();
        let rows = exec.execute_sql("SELECT * FROM notes;").unwrap();
        assert_eq!(
            rows,
            ExecutionResult::QueryResult {
                columns: vec!["id".into(), "body".into()],
                rows: vec![vec![Value::Int(1), Value::Text("hola; mundo".into())]],
            }
        );
        exec.execute_sql("DROP TABLE notes;").unwrap();
    }

    // Tercera apertura: la tabla eliminada ya no debe existir
    {
        let mut exec = Executor::open(db_file.path()).unwrap();
        assert_eq!(
            exec.execute_sql("SHOW TABLES;").unwrap(),
            ExecutionResult::TableList(vec![])
        );
        assert!(matches!(
            exec.execute_sql("SELECT * FROM notes;"),
            Err(DbError::ExecutionError(_))
        ));
    }
}

#[test]
fn multipage_sql_table_and_kv_coexist_in_same_db_file() {
    let db_file = TempDbFile::new("multipage_coexist");

    {
        let mut exec = Executor::open(db_file.path()).unwrap();
        exec.execute(minidb::command::Command::Set {
            key: "version".into(),
            value: "3.0".into(),
        })
        .unwrap();

        exec.execute_sql("CREATE TABLE logs (id INT, msg TEXT);")
            .unwrap();
        for i in 1..=250 {
            let sql = format!(
                "INSERT INTO logs VALUES ({i}, 'evento-numero-{i:04}-{}');",
                "x".repeat(60)
            );
            exec.execute_sql(&sql).unwrap();
        }
        assert!(
            exec.database().page_count() >= 6,
            "250 filas deberían abarcar varias páginas de 4 KiB"
        );
    }

    {
        let mut exec = Executor::open(db_file.path()).unwrap();
        // Verificar que KV sigue intacto
        assert_eq!(
            exec.execute(minidb::command::Command::Get {
                key: "version".into(),
            })
            .unwrap(),
            ExecutionResult::Value(Some("3.0".into()))
        );
        // Verificar filtrado sobre tabla multipágina persistida
        let res = exec
            .execute_sql("SELECT id FROM logs WHERE id >= 248;")
            .unwrap();
        assert_eq!(
            res,
            ExecutionResult::QueryResult {
                columns: vec!["id".into()],
                rows: vec![
                    vec![Value::Int(248)],
                    vec![Value::Int(249)],
                    vec![Value::Int(250)],
                ],
            }
        );
    }
}
