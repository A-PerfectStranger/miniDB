use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use minidb::error::DbError;
use minidb::executor::{ExecutionResult, Executor};
use minidb::storage::Value;
use minidb::transactions::wal_path_for;

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDbFile {
    path: PathBuf,
}

impl TempDbFile {
    fn new(name: &str) -> Self {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "minidb_phase4b_{name}_{}_{id}.db",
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

impl Drop for TempDbFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        let _ = fs::remove_file(wal_path_for(&self.path));
    }
}

#[test]
fn begin_commit_persists_multi_statement_transaction_atomically() {
    let db_file = TempDbFile::new("begin_commit");

    {
        let mut exec = Executor::open(db_file.path()).unwrap();
        exec.execute_sql("CREATE TABLE users (id INT PRIMARY KEY, name TEXT, age INT);")
            .unwrap();

        exec.execute_sql("BEGIN TRANSACTION;").unwrap();
        exec.execute_sql("INSERT INTO users VALUES (1, 'Carlos', 22);")
            .unwrap();
        exec.execute_sql("INSERT INTO users VALUES (2, 'Laura', 25);")
            .unwrap();
        exec.execute_sql("CREATE INDEX idx_age ON users (age);")
            .unwrap();
        exec.execute_sql("COMMIT;").unwrap();
    }

    {
        let mut exec = Executor::open(db_file.path()).unwrap();
        let res = exec
            .execute_sql("SELECT name FROM users WHERE age > 23;")
            .unwrap();
        assert_eq!(
            res,
            ExecutionResult::QueryResult {
                columns: vec!["name".into()],
                rows: vec![vec![Value::Text("Laura".into())]],
            }
        );
    }
}

#[test]
fn rollback_reverts_inserts_deletes_and_ddl_in_memory_and_on_disk() {
    // 1. Modo en memoria
    {
        let mut exec = Executor::new();
        exec.execute_sql("CREATE TABLE items (id INT PRIMARY KEY, label TEXT);")
            .unwrap();
        exec.execute_sql("INSERT INTO items VALUES (1, 'original');")
            .unwrap();

        exec.execute_sql("BEGIN;").unwrap();
        exec.execute_sql("INSERT INTO items VALUES (2, 'fantasma');")
            .unwrap();
        exec.execute_sql("DELETE FROM items WHERE id = 1;").unwrap();
        exec.execute_sql("CREATE TABLE temporal (x INT);").unwrap();
        exec.execute_sql("ROLLBACK;").unwrap();

        assert_eq!(
            exec.execute_sql("SHOW TABLES;").unwrap(),
            ExecutionResult::TableList(vec!["items".into()])
        );
        assert_eq!(
            exec.execute_sql("SELECT id, label FROM items;").unwrap(),
            ExecutionResult::QueryResult {
                columns: vec!["id".into(), "label".into()],
                rows: vec![vec![Value::Int(1), Value::Text("original".into())]],
            }
        );
    }

    // 2. Modo persistente en disco
    let db_file = TempDbFile::new("rollback_disk");
    {
        let mut exec = Executor::open(db_file.path()).unwrap();
        exec.execute_sql("CREATE TABLE accounts (id INT PRIMARY KEY, balance INT);")
            .unwrap();
        exec.execute_sql("INSERT INTO accounts VALUES (1, 100);")
            .unwrap();
        exec.execute_sql("INSERT INTO accounts VALUES (2, 200);")
            .unwrap();

        exec.execute_sql("BEGIN;").unwrap();
        exec.execute_sql("DELETE FROM accounts WHERE id = 1;")
            .unwrap();
        exec.execute_sql("INSERT INTO accounts VALUES (3, 999);")
            .unwrap();
        exec.execute_sql("CREATE TABLE never_saved (a INT);")
            .unwrap();
        exec.execute_sql("ROLLBACK;").unwrap();
    }

    {
        let mut exec = Executor::open(db_file.path()).unwrap();
        assert_eq!(
            exec.execute_sql("SHOW TABLES;").unwrap(),
            ExecutionResult::TableList(vec!["accounts".into()])
        );
        assert_eq!(
            exec.execute_sql("SELECT id, balance FROM accounts ORDER BY id ASC;")
                .unwrap(),
            ExecutionResult::QueryResult {
                columns: vec!["id".into(), "balance".into()],
                rows: vec![
                    vec![Value::Int(1), Value::Int(100)],
                    vec![Value::Int(2), Value::Int(200)],
                ],
            }
        );
    }
}

#[test]
fn crash_after_wal_commit_recovers_all_committed_data_automatically() {
    let db_file = TempDbFile::new("crash_redo");

    // Estado inicial confirmado en `.db`
    {
        let mut exec = Executor::open(db_file.path()).unwrap();
        exec.execute_sql("CREATE TABLE users (id INT PRIMARY KEY, name TEXT, age INT);")
            .unwrap();
        exec.execute_sql("INSERT INTO users VALUES (1, 'Carlos', 22);")
            .unwrap();

        // Nueva transacción que llega a escribir y hacer fsync en `.wal`,
        // pero el proceso muere ANTES de actualizar el archivo `.db` y hacer checkpoint.
        exec.execute_sql("BEGIN;").unwrap();
        exec.execute_sql("INSERT INTO users VALUES (2, 'Laura', 25);")
            .unwrap();
        exec.execute_sql("INSERT INTO users VALUES (3, 'Elena', 31);")
            .unwrap();
        exec.execute_sql("CREATE TABLE audit (id INT, note TEXT);")
            .unwrap();
        exec.execute_sql("INSERT INTO audit VALUES (10, 'recuperado desde WAL');")
            .unwrap();

        exec.database_mut()
            .commit_to_wal_only_for_crash_test()
            .unwrap();
        // Simulamos además una cola corrupta/truncada de una transacción posterior interrumpida.
        let mut wal_file = OpenOptions::new()
            .append(true)
            .open(wal_path_for(db_file.path()))
            .unwrap();
        wal_file.write_all(&[1, 2, 3, 4, 5, 6, 7]).unwrap();
    }

    // Al reabrir la base de datos, el WAL debe ejecutar REDO automáticamente.
    {
        let mut exec = Executor::open(db_file.path()).unwrap();
        let report = exec.database().last_recovery();
        assert_eq!(report.committed_txs, 1);
        assert!(report.replayed_pages >= 2);
        assert!(report.truncated_tail);

        let users = exec
            .execute_sql("SELECT id, name FROM users ORDER BY id ASC;")
            .unwrap();
        assert_eq!(
            users,
            ExecutionResult::QueryResult {
                columns: vec!["id".into(), "name".into()],
                rows: vec![
                    vec![Value::Int(1), Value::Text("Carlos".into())],
                    vec![Value::Int(2), Value::Text("Laura".into())],
                    vec![Value::Int(3), Value::Text("Elena".into())],
                ],
            }
        );

        let audit = exec.execute_sql("SELECT note FROM audit;").unwrap();
        assert_eq!(
            audit,
            ExecutionResult::QueryResult {
                columns: vec!["note".into()],
                rows: vec![vec![Value::Text("recuperado desde WAL".into())]],
            }
        );
    }
}

#[test]
fn crash_mid_uncommitted_transaction_leaves_database_clean() {
    let db_file = TempDbFile::new("crash_uncommitted");

    {
        let mut exec = Executor::open(db_file.path()).unwrap();
        exec.execute_sql("CREATE TABLE users (id INT PRIMARY KEY, name TEXT);")
            .unwrap();
        exec.execute_sql("INSERT INTO users VALUES (1, 'Persistido');")
            .unwrap();

        // Iniciar transacción, mutar datos y salir abruptamente SIN COMMIT
        exec.execute_sql("BEGIN;").unwrap();
        exec.execute_sql("INSERT INTO users VALUES (2, 'NoConfirmado');")
            .unwrap();
        exec.execute_sql("DELETE FROM users WHERE id = 1;").unwrap();
        // Drop sin COMMIT -> política NO-STEAL garantiza que nada tocó `.db`
    }

    {
        let mut exec = Executor::open(db_file.path()).unwrap();
        let res = exec.execute_sql("SELECT id, name FROM users;").unwrap();
        assert_eq!(
            res,
            ExecutionResult::QueryResult {
                columns: vec!["id".into(), "name".into()],
                rows: vec![vec![Value::Int(1), Value::Text("Persistido".into())]],
            }
        );
    }
}

#[test]
fn rejects_invalid_transaction_lifecycle_calls() {
    let mut exec = Executor::new();
    assert!(matches!(
        exec.execute_sql("COMMIT;"),
        Err(DbError::ExecutionError(_))
    ));
    assert!(matches!(
        exec.execute_sql("ROLLBACK;"),
        Err(DbError::ExecutionError(_))
    ));

    exec.execute_sql("BEGIN;").unwrap();
    assert!(matches!(
        exec.execute_sql("BEGIN;"),
        Err(DbError::ExecutionError(_))
    ));
    exec.execute_sql("ROLLBACK;").unwrap();
}
