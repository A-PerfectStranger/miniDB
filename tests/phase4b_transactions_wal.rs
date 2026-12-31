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
        drop(exec);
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

#[test]
fn second_opener_cannot_replay_a_live_wal() {
    let db = TempDbFile::new("exclusive");
    let mut owner = Executor::open(db.path()).unwrap();
    owner.execute_sql("BEGIN").unwrap();
    owner.execute_sql("CREATE TABLE saved (id INT)").unwrap();
    owner
        .database_mut()
        .commit_to_wal_only_for_crash_test()
        .unwrap();

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_minidb"))
        .arg(db.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(Executor::open(db.path()).is_err());
    drop(owner);
    let reopened = Executor::open(db.path()).unwrap();
    assert_eq!(reopened.database().last_recovery().committed_txs, 1);
    assert_eq!(reopened.database().table_names(), ["saved"]);
}

#[test]
fn failed_autocommit_update_restores_every_row_and_index() {
    let db = TempDbFile::new("undo_update");
    let mut exec = Executor::open_with_cache_capacity(db.path(), 2).unwrap();
    exec.execute_sql_script(
        "CREATE TABLE t (id INT PRIMARY KEY, note TEXT, pad TEXT);
        INSERT INTO t VALUES (1, 'a', '');",
    )
    .unwrap();
    exec.execute_sql(&format!(
        "INSERT INTO t VALUES (2, 'b', '{}')",
        "x".repeat(3000)
    ))
    .unwrap();
    let err = exec.execute_sql(&format!("UPDATE t SET note = '{}'", "y".repeat(2000)));
    assert!(matches!(err, Err(DbError::RecordTooLarge { .. })));
    assert!(!exec.database().in_transaction());
    drop(exec);
    let mut reopened = Executor::open(db.path()).unwrap();
    assert_eq!(
        reopened
            .execute_sql("SELECT note FROM t WHERE id >= 1 ORDER BY id")
            .unwrap(),
        ExecutionResult::QueryResult {
            columns: vec!["note".into()],
            rows: vec![vec![Value::Text("a".into())], vec![Value::Text("b".into())]]
        }
    );
}

#[test]
fn recovery_rejects_unrelated_files_and_noncontiguous_pages() {
    use minidb::storage::PAGE_SIZE;
    use minidb::transactions::Wal;

    let db = TempDbFile::new("wal_validation");
    let path = wal_path_for(db.path());
    fs::write(&path, b"other").unwrap();
    assert!(matches!(
        Executor::open(db.path()),
        Err(DbError::CorruptData(_))
    ));
    assert_eq!(fs::read(&path).unwrap(), b"other");
    fs::write(&path, b"MWAL").unwrap();
    let exec = Executor::open(db.path()).unwrap();
    assert!(exec.database().last_recovery().truncated_tail);
    drop(exec);
    let original = fs::read(db.path()).unwrap();
    let mut wal = Wal::open(&path).unwrap();
    wal.log_committed_transaction(&[(2, &[0; PAGE_SIZE])])
        .unwrap();
    drop(wal);
    assert!(matches!(
        Executor::open(db.path()),
        Err(DbError::CorruptData(_))
    ));
    assert_eq!(fs::read(db.path()).unwrap(), original);
}

#[test]
fn recovery_replays_all_batches_and_discards_incomplete_transaction() {
    use minidb::storage::PAGE_SIZE;
    use minidb::transactions::Wal;

    let db = TempDbFile::new("batches");
    let path = wal_path_for(db.path());
    let data = [42; PAGE_SIZE];
    let pages: Vec<_> = (0..35).map(|id| (id, &data)).collect();
    let mut wal = Wal::open(&path).unwrap();
    wal.log_committed_transaction(&pages).unwrap();
    wal.log_uncommitted_pages(&[(0, &[0; PAGE_SIZE])]).unwrap();
    drop(wal);
    let report = Wal::recover_into_db_file(db.path(), &path).unwrap();
    assert_eq!(report.replayed_pages, 35);
    assert_eq!(report.discarded_uncommitted_txs, 1);
    assert_eq!(fs::read(db.path()).unwrap(), vec![42; PAGE_SIZE * 35]);
}

#[cfg(unix)]
#[test]
fn database_and_wal_are_private_and_reject_links() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let db = TempDbFile::new("private");
    let alias = TempDbFile::new("alias");
    let wal = wal_path_for(db.path());
    drop(Executor::open(db.path()).unwrap());
    for path in [db.path(), wal.as_path()] {
        assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o077, 0);
    }
    symlink(db.path(), alias.path()).unwrap();
    assert!(Executor::open(alias.path()).is_err());
    fs::remove_file(alias.path()).unwrap();
    fs::hard_link(db.path(), alias.path()).unwrap();
    assert!(Executor::open(alias.path()).is_err());
    fs::remove_file(alias.path()).unwrap();
    symlink(&wal, wal_path_for(alias.path())).unwrap();
    assert!(Executor::open(alias.path()).is_err());
}

#[test]
fn failed_commit_preserves_transaction_allows_rollback_and_recovers_later_commits() {
    let db = TempDbFile::new("failed_commit");
    let wal_path = wal_path_for(db.path());

    {
        let mut exec = Executor::open(db.path()).unwrap();
        exec.execute_sql("CREATE TABLE logs (id INT PRIMARY KEY, body TEXT);")
            .unwrap();
        exec.execute_sql("INSERT INTO logs VALUES (1, 'initial');")
            .unwrap();

        // 1. Transacción explícita con >16 páginas sucias: falla tras escribir el primer lote en `.wal`.
        exec.execute_sql("BEGIN;").unwrap();
        let big = "x".repeat(3000);
        for id in 2..=22 {
            exec.execute_sql(&format!("INSERT INTO logs VALUES ({id}, '{big}');"))
                .unwrap();
        }
        exec.database_mut()
            .fail_next_wal_write_after_batches_for_test(1);
        assert!(matches!(exec.execute_sql("COMMIT;"), Err(DbError::Io(_))));

        // La transacción sigue activa (no se marcó false prematuramente) y el `.wal` se truncó limpio.
        assert!(exec.database().in_transaction());
        assert_eq!(fs::metadata(&wal_path).unwrap().len(), 12);

        // ROLLBACK debe aceptarse y restaurar el estado previo confirmado.
        exec.execute_sql("ROLLBACK;").unwrap();
        assert!(!exec.database().in_transaction());
        assert_eq!(
            exec.execute_sql("SELECT id, body FROM logs ORDER BY id ASC;")
                .unwrap(),
            ExecutionResult::QueryResult {
                columns: vec!["id".into(), "body".into()],
                rows: vec![vec![Value::Int(1), Value::Text("initial".into())]],
            }
        );

        // 2. Fallo de COMMIT en auto-commit debe hacer ROLLBACK automático sin dejar datos sucios visibles.
        exec.database_mut()
            .fail_next_wal_write_after_batches_for_test(0);
        assert!(matches!(
            exec.execute_sql("INSERT INTO logs VALUES (99, 'ghost');"),
            Err(DbError::Io(_))
        ));
        assert!(!exec.database().in_transaction());
        assert_eq!(
            exec.execute_sql("SELECT id FROM logs ORDER BY id ASC;")
                .unwrap(),
            ExecutionResult::QueryResult {
                columns: vec!["id".into()],
                rows: vec![vec![Value::Int(1)]],
            }
        );

        // 3. Una transacción posterior confirmada en WAL debe recuperarse intacta al reabrir.
        exec.execute_sql("BEGIN;").unwrap();
        exec.execute_sql("INSERT INTO logs VALUES (2, 'recovered');")
            .unwrap();
        exec.database_mut()
            .commit_to_wal_only_for_crash_test()
            .unwrap();
    }

    {
        let mut reopened = Executor::open(db.path()).unwrap();
        let report = reopened.database().last_recovery();
        assert_eq!(report.committed_txs, 1);
        assert!(!report.truncated_tail);
        assert_eq!(
            reopened
                .execute_sql("SELECT id, body FROM logs ORDER BY id ASC;")
                .unwrap(),
            ExecutionResult::QueryResult {
                columns: vec!["id".into(), "body".into()],
                rows: vec![
                    vec![Value::Int(1), Value::Text("initial".into())],
                    vec![Value::Int(2), Value::Text("recovered".into())],
                ],
            }
        );
    }
}

#[test]
fn kv_set_and_kv_delete_rollback_cleanly_on_commit_failure() {
    use minidb::storage::Database;

    let db_file = TempDbFile::new("kv_tx_fail");
    let mut db = Database::open(db_file.path()).unwrap();
    db.kv_set("k1".into(), "v1".into()).unwrap();

    db.fail_next_wal_write_after_batches_for_test(0);
    assert!(matches!(
        db.kv_set("k2".into(), "v2".into()),
        Err(DbError::Io(_))
    ));
    assert!(!db.in_transaction());
    assert_eq!(db.kv_get("k2").unwrap(), None);
    assert_eq!(db.kv_get("k1").unwrap().as_deref(), Some("v1"));

    db.fail_next_wal_write_after_batches_for_test(0);
    assert!(matches!(db.kv_delete("k1"), Err(DbError::Io(_))));
    assert!(!db.in_transaction());
    assert_eq!(db.kv_get("k1").unwrap().as_deref(), Some("v1"));
}
