//! Pure-Rust benchmark suite (zero external dependencies) for `miniDB`.
//!
//! Run with:
//! `cargo run --release --example benchmark`

use std::fs;
use std::time::Instant;

use minidb::executor::{ExecutionResult, Executor};
use minidb::transactions::wal_path_for;

fn main() {
    let db_path = std::env::temp_dir().join(format!("minidb_bench_{}.db", std::process::id()));
    let _ = fs::remove_file(&db_path);
    let _ = fs::remove_file(wal_path_for(&db_path));

    let total_rows: i64 = 10_000;
    let point_queries = 500;
    let range_queries = 200;

    println!("=== miniDB v1.0.0 Benchmark ({total_rows} rows on disk) ===");

    let mut exec = Executor::open(&db_path).expect("open benchmark DB");
    exec.execute_sql("CREATE TABLE users (id INT PRIMARY KEY, name TEXT, age INT);")
        .unwrap();

    // 1. Bulk INSERT inside a single WAL transaction
    let t_insert = Instant::now();
    exec.execute_sql("BEGIN;").unwrap();
    for i in 1..=total_rows {
        let age = 18 + (i % 60);
        let sql = format!("INSERT INTO users VALUES ({i}, 'user_{i:05}', {age});");
        exec.execute_sql(&sql).unwrap();
    }
    exec.execute_sql("COMMIT;").unwrap();
    let insert_elapsed = t_insert.elapsed();
    let rows_per_sec = total_rows as f64 / insert_elapsed.as_secs_f64();
    println!(
        "1) Bulk INSERT ({total_rows} rows, 1 WAL tx) : {:>8.2?} ({rows_per_sec:.0} rows/s, {} × 4 KiB pages)",
        insert_elapsed,
        exec.database().page_count()
    );

    // 2. O(pages) FastHeaderCount COUNT(*)
    let t_count = Instant::now();
    for _ in 0..1000 {
        let _ = exec.execute_sql("SELECT COUNT(*) FROM users;").unwrap();
    }
    let count_elapsed = t_count.elapsed();
    println!(
        "2) FastHeaderCount COUNT(*) ×1000      : {:>8.2?} ({:.1} µs/query)",
        count_elapsed,
        count_elapsed.as_secs_f64() * 1_000_000.0 / 1000.0
    );

    // 3. SeqScan vs B+ Tree IndexScan (equality and range)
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
        let sql = "SELECT id FROM users WHERE age BETWEEN 30 AND 32;";
        if let ExecutionResult::QueryResult { rows, .. } = exec.execute_sql(sql).unwrap() {
            seq_range_count += rows.len();
        }
    }
    let seq_range_elapsed = t_seq_range.elapsed();

    let t_idx_build = Instant::now();
    exec.execute_sql("CREATE INDEX idx_users_age ON users (age);")
        .unwrap();
    println!(
        "3) CREATE INDEX idx_users_age ({total_rows})  : {:>8.2?}",
        t_idx_build.elapsed()
    );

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
        let sql = "SELECT id FROM users WHERE age BETWEEN 30 AND 32;";
        if let ExecutionResult::QueryResult { rows, .. } = exec.execute_sql(sql).unwrap() {
            idx_range_count += rows.len();
        }
    }
    let idx_range_elapsed = t_idx_range.elapsed();
    assert_eq!(seq_range_count, idx_range_count);

    // 4. Primary Key point lookup (zero-alloc B+ Tree binary search)
    let t_pk = Instant::now();
    for q in 1..=point_queries {
        let target_id = (q * 23) % total_rows + 1;
        let sql = format!("SELECT name FROM users WHERE id = {target_id};");
        let _ = exec.execute_sql(&sql).unwrap();
    }
    let pk_elapsed = t_pk.elapsed();

    // 5. IndexScan + early-exit LIMIT pushdown
    let t_lim = Instant::now();
    for _ in 0..point_queries {
        let _ = exec
            .execute_sql("SELECT id, name FROM users WHERE id > 5000 ORDER BY id ASC LIMIT 5;")
            .unwrap();
    }
    let lim_elapsed = t_lim.elapsed();

    let eq_speedup = seq_eq_elapsed.as_secs_f64() / idx_eq_elapsed.as_secs_f64();
    let range_speedup = seq_range_elapsed.as_secs_f64() / idx_range_elapsed.as_secs_f64();

    println!(
        "4) Equality ×{point_queries} (age = X)         | SeqScan: {:>8.2?} | IndexScan: {:>8.2?} | Speedup: {eq_speedup:.1}x",
        seq_eq_elapsed, idx_eq_elapsed
    );
    println!(
        "5) Range ×{range_queries} (age BETWEEN 30..32)  | SeqScan: {:>8.2?} | IndexScan: {:>8.2?} | Speedup: {range_speedup:.1}x",
        seq_range_elapsed, idx_range_elapsed
    );
    println!(
        "6) PK Lookup ×{point_queries} (id = X)         | {:>8.2?} ({:.1} µs/query)",
        pk_elapsed,
        pk_elapsed.as_secs_f64() * 1_000_000.0 / point_queries as f64
    );
    println!(
        "7) IndexScan + LIMIT 5 ×{point_queries}       | {:>8.2?} ({:.1} µs/query)",
        lim_elapsed,
        lim_elapsed.as_secs_f64() * 1_000_000.0 / point_queries as f64
    );

    let stats = exec.database().cache_stats();
    let total_reads = stats.hits + stats.misses;
    let hit_rate = if total_reads > 0 {
        (stats.hits as f64 / total_reads as f64) * 100.0
    } else {
        0.0
    };
    println!(
        "8) Buffer Pool LRU                     | hits={}, misses={}, evictions={}, hit_rate={hit_rate:.2}%",
        stats.hits, stats.misses, stats.evictions
    );

    let _ = fs::remove_file(&db_path);
    let _ = fs::remove_file(wal_path_for(&db_path));
}
