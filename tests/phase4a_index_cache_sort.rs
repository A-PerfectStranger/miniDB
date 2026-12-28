use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use minidb::error::DbError;
use minidb::executor::{ExecutionResult, Executor};
use minidb::storage::Value;

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDbFile {
    path: PathBuf,
}

impl TempDbFile {
    fn new(name: &str) -> Self {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "minidb_phase4a_{name}_{}_{id}.db",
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

#[test]
fn explain_switches_from_seqscan_to_indexscan_and_persists_across_reopen() {
    let db_file = TempDbFile::new("explain_index");

    {
        let mut exec = Executor::open(db_file.path()).unwrap();
        exec.execute_sql("CREATE TABLE users (id INT, name TEXT, age INT);")
            .unwrap();
        exec.execute_sql("INSERT INTO users VALUES (1, 'Carlos', 22);")
            .unwrap();
        exec.execute_sql("INSERT INTO users VALUES (2, 'Laura', 25);")
            .unwrap();
        exec.execute_sql("INSERT INTO users VALUES (3, 'Sofia', 30);")
            .unwrap();

        // Antes del índice: el planificador debe elegir SeqScan
        let before = exec
            .execute_sql("EXPLAIN SELECT * FROM users WHERE age > 23;")
            .unwrap();
        assert_eq!(
            before,
            ExecutionResult::Explain("SeqScan(table=users) -> Filter".into())
        );

        // Creamos índice B+ Tree secundario sobre `age`
        exec.execute_sql("CREATE INDEX idx_users_age ON users (age);")
            .unwrap();

        let after = exec
            .execute_sql("EXPLAIN SELECT * FROM users WHERE age > 23 AND age <= 30;")
            .unwrap();
        assert_eq!(
            after,
            ExecutionResult::Explain(
                "IndexScan(table=users, index=idx_users_age, range=(23, 30])".into()
            )
        );
    }

    // Reabrir archivo: el índice sigue persistido y se mantiene actualizado con INSERT/DELETE
    {
        let mut exec = Executor::open(db_file.path()).unwrap();
        let plan = exec
            .execute_sql("EXPLAIN SELECT name FROM users WHERE age = 25;")
            .unwrap();
        assert_eq!(
            plan,
            ExecutionResult::Explain(
                "IndexScan(table=users, index=idx_users_age, range=[25, 25])".into()
            )
        );

        exec.execute_sql("INSERT INTO users VALUES (4, 'Mateo', 25);")
            .unwrap();
        exec.execute_sql("DELETE FROM users WHERE id = 2;").unwrap();

        let res = exec
            .execute_sql("SELECT name FROM users WHERE age = 25;")
            .unwrap();
        assert_eq!(
            res,
            ExecutionResult::QueryResult {
                columns: vec!["name".into()],
                rows: vec![vec![Value::Text("Mateo".into())]],
            }
        );
    }
}

#[test]
fn large_indexed_table_with_small_lru_buffer_pool_evictions() {
    let db_file = TempDbFile::new("lru_and_btree_splits");

    // Buffer Pool deliberadamente pequeño (8 páginas) para forzar desalojos LRU reales
    // mientras el B+ Tree se divide en múltiples niveles y la tabla crece a muchas páginas.
    {
        let mut exec = Executor::open_with_cache_capacity(db_file.path(), 8).unwrap();
        exec.execute_sql(
            "CREATE TABLE accounts (id INT PRIMARY KEY, name TEXT, age INT, active BOOL);",
        )
        .unwrap();
        exec.execute_sql("CREATE INDEX idx_acc_age ON accounts (age);")
            .unwrap();

        for i in 1..=450i64 {
            let age = 18 + (i % 40);
            let active = if i % 2 == 0 { "TRUE" } else { "FALSE" };
            let sql =
                format!("INSERT INTO accounts VALUES ({i}, 'usuario_{i:04}', {age}, {active});");
            exec.execute_sql(&sql).unwrap();
        }

        let stats = exec.database().cache_stats();
        assert!(
            stats.evictions > 0,
            "con 450 filas y caché de 8 páginas deberían ocurrir desalojos LRU: {stats:?}"
        );
    }

    // Reabrir con caché pequeña y consultar por PK (igualdad) y por rango secundario + filtro residual
    {
        let mut exec = Executor::open_with_cache_capacity(db_file.path(), 6).unwrap();

        let pk_plan = exec
            .execute_sql("EXPLAIN SELECT name FROM accounts WHERE id = 377;")
            .unwrap();
        assert!(matches!(
            pk_plan,
            ExecutionResult::Explain(ref s) if s.starts_with("IndexScan(table=accounts, index=pk_accounts_id")
        ));

        let pk_row = exec
            .execute_sql("SELECT id, name FROM accounts WHERE id = 377;")
            .unwrap();
        assert_eq!(
            pk_row,
            ExecutionResult::QueryResult {
                columns: vec!["id".into(), "name".into()],
                rows: vec![vec![Value::Int(377), Value::Text("usuario_0377".into())]],
            }
        );

        // Rango en `age` + filtro residual `active = TRUE` + ORDER BY + LIMIT
        let range_res = exec
            .execute_sql(
                "SELECT id, age FROM accounts WHERE age >= 25 AND age <= 26 AND active = TRUE ORDER BY id DESC LIMIT 3;",
            )
            .unwrap();

        let expected: Vec<Vec<Value>> = (1..=450i64)
            .rev()
            .filter(|&i| {
                let age = 18 + (i % 40);
                (25..=26).contains(&age) && i % 2 == 0
            })
            .take(3)
            .map(|i| vec![Value::Int(i), Value::Int(18 + (i % 40))])
            .collect();

        assert_eq!(
            range_res,
            ExecutionResult::QueryResult {
                columns: vec!["id".into(), "age".into()],
                rows: expected,
            }
        );
    }
}

#[test]
fn order_by_non_projected_column_nulls_last_and_limit() {
    let mut exec = Executor::new();
    exec.execute_sql("CREATE TABLE scores (name TEXT, points INT);")
        .unwrap();
    exec.execute_sql("INSERT INTO scores VALUES ('Ana', 50);")
        .unwrap();
    exec.execute_sql("INSERT INTO scores VALUES ('Beto', NULL);")
        .unwrap();
    exec.execute_sql("INSERT INTO scores VALUES ('Clara', 90);")
        .unwrap();
    exec.execute_sql("INSERT INTO scores VALUES ('Diego', 70);")
        .unwrap();

    // Ordenar por `points DESC` proyectando solo `name` (NULLS LAST)
    let desc = exec
        .execute_sql("SELECT name FROM scores ORDER BY points DESC;")
        .unwrap();
    assert_eq!(
        desc,
        ExecutionResult::QueryResult {
            columns: vec!["name".into()],
            rows: vec![
                vec![Value::Text("Clara".into())],
                vec![Value::Text("Diego".into())],
                vec![Value::Text("Ana".into())],
                vec![Value::Text("Beto".into())],
            ],
        }
    );

    // Ordenar por `name ASC` con LIMIT 2
    let asc_lim = exec
        .execute_sql("SELECT name FROM scores ORDER BY name ASC LIMIT 2;")
        .unwrap();
    assert_eq!(
        asc_lim,
        ExecutionResult::QueryResult {
            columns: vec!["name".into()],
            rows: vec![
                vec![Value::Text("Ana".into())],
                vec![Value::Text("Beto".into())],
            ],
        }
    );
}

#[test]
fn validates_index_and_order_by_errors() {
    let mut exec = Executor::new();
    exec.execute_sql("CREATE TABLE users (id INT PRIMARY KEY, name TEXT, age INT);")
        .unwrap();

    // Índice sobre columna TEXT (no INT)
    assert!(matches!(
        exec.execute_sql("CREATE INDEX idx_name ON users (name);"),
        Err(DbError::ExecutionError(_))
    ));
    // Columna PK ya tiene índice automático
    assert!(matches!(
        exec.execute_sql("CREATE INDEX idx_id ON users (id);"),
        Err(DbError::ExecutionError(_))
    ));
    // Índice duplicado por nombre
    exec.execute_sql("CREATE INDEX idx_age ON users (age);")
        .unwrap();
    assert!(matches!(
        exec.execute_sql("CREATE INDEX idx_age ON users (age);"),
        Err(DbError::ExecutionError(_))
    ));
    // ORDER BY sobre columna inexistente
    assert!(matches!(
        exec.execute_sql("SELECT * FROM users ORDER BY salario DESC;"),
        Err(DbError::ExecutionError(_))
    ));
}

#[test]
fn invalid_btree_structure_is_rejected_on_insert_and_inspection() {
    use minidb::index::{BPlusTree, btree::PAGE_TYPE_BTREE_INTERNAL};
    use minidb::storage::{Pager, RecordId};
    let mut pager = Pager::in_memory();
    let root = pager.allocate_page().unwrap();
    let buf = pager.read_page_mut(root).unwrap().data_mut();
    buf[0] = PAGE_TYPE_BTREE_INTERNAL;
    buf[16..20].copy_from_slice(&root.to_le_bytes());
    let rid = RecordId {
        page_id: 1,
        slot_id: 0,
    };
    assert!(BPlusTree::insert(&mut pager, root, 1, rid).is_err());
    assert!(BPlusTree::collect_pages(&mut pager, root).is_err());
    assert!(BPlusTree::render_ascii(&mut pager, root).is_err());
}

#[test]
fn page_validation_rejects_overlapping_live_records() {
    use minidb::storage::{PAGE_SIZE, SlottedPage};
    let mut page = [0; PAGE_SIZE];
    SlottedPage::init(&mut page);
    SlottedPage::insert(&mut page, b"one").unwrap();
    SlottedPage::insert(&mut page, b"two").unwrap();
    SlottedPage::validate(&page).unwrap();
    page.copy_within(16..20, 20);
    assert!(SlottedPage::validate(&page).is_err());
}

#[test]
fn sequential_limit_stops_reading_after_first_matching_page() {
    let mut exec = Executor::new();
    exec.execute_sql("CREATE TABLE t (id INT, body TEXT)")
        .unwrap();
    for id in 1..=4 {
        exec.execute_sql(&format!(
            "INSERT INTO t VALUES ({id}, '{}')",
            "x".repeat(3000)
        ))
        .unwrap();
    }
    let before = exec.database().cache_stats();
    exec.execute_sql("SELECT id FROM t WHERE id > 1 LIMIT 1")
        .unwrap();
    let after = exec.database().cache_stats();
    assert_eq!(
        (after.hits + after.misses) - (before.hits + before.misses),
        2
    );
}
