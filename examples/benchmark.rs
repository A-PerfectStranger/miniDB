//! Benchmark puro en Rust (`std` sin dependencias externas) para `miniDB`.
//!
//! Ejecutar con:
//! `cargo run --release --example benchmark`

use std::fs;
use std::time::Instant;

use minidb::executor::{ExecutionResult, Executor};
use minidb::transactions::wal_path_for;

fn main() {
    let db_path = std::env::temp_dir().join(format!("minidb_bench_{}.db", std::process::id()));
    let _ = fs::remove_file(&db_path);
    let _ = fs::remove_file(wal_path_for(&db_path));

    let total_rows: i64 = 5_000;
    let point_queries = 200;
    let range_queries = 100;

    println!("=== miniDB Benchmark ({total_rows} filas en disco) ===");

    let mut exec = Executor::open(&db_path).expect("abrir DB de benchmark");

    // 1. Inserción masiva dentro de una sola transacción (amortiza WAL + fsync)
    exec.execute_sql("CREATE TABLE users (id INT PRIMARY KEY, name TEXT, age INT);")
        .unwrap();

    let t_insert = Instant::now();
    exec.execute_sql("BEGIN;").unwrap();
    for i in 1..=total_rows {
        let age = 18 + (i % 60);
        let sql = format!("INSERT INTO users VALUES ({i}, 'usuario_{i:05}', {age});");
        exec.execute_sql(&sql).unwrap();
    }
    exec.execute_sql("COMMIT;").unwrap();
    let insert_elapsed = t_insert.elapsed();
    let rows_per_sec = total_rows as f64 / insert_elapsed.as_secs_f64();
    println!(
        "1) Bulk INSERT ({total_rows} filas en 1 transacción WAL): {:>8.2?} ({rows_per_sec:.0} filas/s, {} páginas de 4 KiB)",
        insert_elapsed,
        exec.database().page_count()
    );

    // 2. SeqScan sin índice sobre `age` (consulta puntual y por rango)
    let plan_before = exec
        .execute_sql("EXPLAIN SELECT id FROM users WHERE age = 42;")
        .unwrap();
    println!("   Plan antes del índice : {plan_before:?}");

    let t_seq_eq = Instant::now();
    let mut seq_eq_count = 0usize;
    for q in 0..point_queries {
        let target_age = 18 + (q % 60);
        let sql = format!("SELECT id FROM users WHERE age = {target_age};");
        if let ExecutionResult::QueryResult { rows, .. } = exec.execute_sql(&sql).unwrap() {
            seq_eq_count += rows.len();
        }
    }
    let seq_eq_elapsed = t_seq_eq.elapsed();

    let t_seq_range = Instant::now();
    let mut seq_range_count = 0usize;
    for _ in 0..range_queries {
        let sql = "SELECT id FROM users WHERE age >= 30 AND age <= 32;";
        if let ExecutionResult::QueryResult { rows, .. } = exec.execute_sql(sql).unwrap() {
            seq_range_count += rows.len();
        }
    }
    let seq_range_elapsed = t_seq_range.elapsed();

    // 3. Crear índice B+ Tree sobre `age` y repetir exactamente las mismas consultas
    let t_idx_build = Instant::now();
    exec.execute_sql("CREATE INDEX idx_users_age ON users (age);")
        .unwrap();
    println!(
        "2) CREATE INDEX idx_users_age ({total_rows} filas):       {:>8.2?}",
        t_idx_build.elapsed()
    );

    let plan_after = exec
        .execute_sql("EXPLAIN SELECT id FROM users WHERE age = 42;")
        .unwrap();
    println!("   Plan con índice B+Tree: {plan_after:?}");

    let t_idx_eq = Instant::now();
    let mut idx_eq_count = 0usize;
    for q in 0..point_queries {
        let target_age = 18 + (q % 60);
        let sql = format!("SELECT id FROM users WHERE age = {target_age};");
        if let ExecutionResult::QueryResult { rows, .. } = exec.execute_sql(&sql).unwrap() {
            idx_eq_count += rows.len();
        }
    }
    let idx_eq_elapsed = t_idx_eq.elapsed();
    assert_eq!(seq_eq_count, idx_eq_count);

    let t_idx_range = Instant::now();
    let mut idx_range_count = 0usize;
    for _ in 0..range_queries {
        let sql = "SELECT id FROM users WHERE age >= 30 AND age <= 32;";
        if let ExecutionResult::QueryResult { rows, .. } = exec.execute_sql(sql).unwrap() {
            idx_range_count += rows.len();
        }
    }
    let idx_range_elapsed = t_idx_range.elapsed();
    assert_eq!(seq_range_count, idx_range_count);

    // 4. Búsqueda puntual por PRIMARY KEY (`id = ...`, usa B+ Tree automático)
    let t_pk = Instant::now();
    for q in 1..=point_queries {
        let target_id = (q * 23) % total_rows + 1;
        let sql = format!("SELECT name FROM users WHERE id = {target_id};");
        let _ = exec.execute_sql(&sql).unwrap();
    }
    let pk_elapsed = t_pk.elapsed();

    // 5. ORDER BY + LIMIT
    let t_sort = Instant::now();
    let _ = exec
        .execute_sql("SELECT id, name, age FROM users ORDER BY age DESC LIMIT 10;")
        .unwrap();
    let sort_elapsed = t_sort.elapsed();

    let eq_speedup = seq_eq_elapsed.as_secs_f64() / idx_eq_elapsed.as_secs_f64();
    let range_speedup = seq_range_elapsed.as_secs_f64() / idx_range_elapsed.as_secs_f64();

    println!(
        "3) Igualdad x{point_queries} (age = X)      | SeqScan: {:>8.2?} | IndexScan: {:>8.2?} | Aceleración: {eq_speedup:.2}x",
        seq_eq_elapsed, idx_eq_elapsed
    );
    println!(
        "4) Rango x{range_queries} (30 <= age <= 32) | SeqScan: {:>8.2?} | IndexScan: {:>8.2?} | Aceleración: {range_speedup:.2}x",
        seq_range_elapsed, idx_range_elapsed
    );
    println!(
        "5) PK Lookup x{point_queries} (id = X)      | IndexScan: {:>8.2?} ({:.1} µs/consulta)",
        pk_elapsed,
        pk_elapsed.as_secs_f64() * 1_000_000.0 / point_queries as f64
    );
    println!("6) ORDER BY age DESC LIMIT 10   | {:>8.2?}", sort_elapsed);

    let stats = exec.database().cache_stats();
    let total_reads = stats.hits + stats.misses;
    let hit_rate = if total_reads > 0 {
        (stats.hits as f64 / total_reads as f64) * 100.0
    } else {
        0.0
    };
    println!(
        "7) Buffer Pool LRU              | hits={}, misses={}, evictions={}, hit_rate={hit_rate:.1}%",
        stats.hits, stats.misses, stats.evictions
    );

    let _ = fs::remove_file(&db_path);
    let _ = fs::remove_file(wal_path_for(&db_path));
}
