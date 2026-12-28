use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use minidb::error::DbError;
use minidb::storage::{DiskKvStore, MAX_RECORD_SIZE, PAGE_SIZE};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDbFile {
    path: PathBuf,
}

impl TempDbFile {
    fn new(name: &str) -> Self {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "minidb_phase2_{name}_{}_{id}.db",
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
fn data_survives_close_and_reopen() {
    let db_file = TempDbFile::new("basic_reopen");

    {
        let mut store = DiskKvStore::open(db_file.path()).unwrap();
        assert!(store.is_empty());
        assert_eq!(store.page_count(), 1); // Solo página 0 (cabecera)

        assert_eq!(store.set("nombre".into(), "Andres".into()).unwrap(), None);
        assert_eq!(
            store.set("bio".into(), "Desarrollador en Rust 🦀".into()).unwrap(),
            None
        );
        assert_eq!(store.len(), 2);
        assert_eq!(store.page_count(), 2); // Cabecera + 1 página de datos
    }

    // Reabrir desde disco con un nuevo DiskKvStore
    {
        let mut store = DiskKvStore::open(db_file.path()).unwrap();
        assert_eq!(store.len(), 2);
        assert_eq!(store.get("nombre").unwrap().as_deref(), Some("Andres"));
        assert_eq!(
            store.get("bio").unwrap().as_deref(),
            Some("Desarrollador en Rust 🦀")
        );
        assert_eq!(store.get("inexistente").unwrap(), None);
    }
}

#[test]
fn overwrites_including_cross_page_relocation_and_deletes_persist() {
    let db_file = TempDbFile::new("overwrite_relocate");

    {
        let mut store = DiskKvStore::open(db_file.path()).unwrap();
        // Llenamos casi por completo la página 1 con dos registros grandes
        let val_a = "A".repeat(1800);
        let val_b = "B".repeat(1800);
        store.set("k1".into(), val_a.clone()).unwrap();
        store.set("k2".into(), val_b.clone()).unwrap();
        assert_eq!(store.page_count(), 2);

        // Crecemos k1 a 3000 bytes: ya no cabe junto a k2 en página 1 -> debe reubicarse a página 2
        let val_a_big = "X".repeat(3000);
        let prev = store.set("k1".into(), val_a_big.clone()).unwrap();
        assert_eq!(prev.as_deref(), Some(val_a.as_str()));
        assert_eq!(store.page_count(), 3);

        // Reducimos k2 (actualización in-place) y borramos otra clave temporal
        store.set("temp".into(), "borrar".into()).unwrap();
        assert!(store.delete("temp").unwrap());
        assert!(!store.delete("temp").unwrap());
        store.set("k2".into(), "pequeño".into()).unwrap();
    }

    {
        let mut store = DiskKvStore::open(db_file.path()).unwrap();
        assert_eq!(store.len(), 2);
        assert_eq!(
            store.get("k1").unwrap().as_deref(),
            Some("X".repeat(3000).as_str())
        );
        assert_eq!(store.get("k2").unwrap().as_deref(), Some("pequeño"));
        assert_eq!(store.get("temp").unwrap(), None);
    }
}

#[test]
fn multi_page_dataset_persists_accurately() {
    let db_file = TempDbFile::new("multi_page");
    let total = 300;

    {
        let mut store = DiskKvStore::open(db_file.path()).unwrap();
        for i in 0..total {
            let key = format!("user:{i:04}");
            let value = format!("valor-persistente-numero-{i:04}-{}", "z".repeat(80));
            store.set(key, value).unwrap();
        }
        assert!(
            store.page_count() >= 8,
            "300 registros de ~120 bytes deberían abarcar al menos 8 páginas de 4 KiB"
        );
    }

    // Reabrir, verificar todos, borrar pares y actualizar impares
    {
        let mut store = DiskKvStore::open(db_file.path()).unwrap();
        assert_eq!(store.len(), total);
        for i in 0..total {
            let key = format!("user:{i:04}");
            let expected = format!("valor-persistente-numero-{i:04}-{}", "z".repeat(80));
            assert_eq!(store.get(&key).unwrap().as_deref(), Some(expected.as_str()));
        }

        for i in 0..total {
            let key = format!("user:{i:04}");
            if i % 2 == 0 {
                assert!(store.delete(&key).unwrap());
            } else {
                store.set(key, format!("actualizado-{i}")).unwrap();
            }
        }
    }

    // Tercera apertura: validar que las mutaciones y borrados masivos sobrevivieron
    {
        let mut store = DiskKvStore::open(db_file.path()).unwrap();
        assert_eq!(store.len(), total / 2);
        for i in 0..total {
            let key = format!("user:{i:04}");
            if i % 2 == 0 {
                assert_eq!(store.get(&key).unwrap(), None);
            } else {
                assert_eq!(
                    store.get(&key).unwrap().as_deref(),
                    Some(format!("actualizado-{i}").as_str())
                );
            }
        }
    }
}

#[test]
fn deletes_and_reinserts_reclaim_page_space_without_unbounded_growth() {
    let db_file = TempDbFile::new("space_reclaim");

    let mut store = DiskKvStore::open(db_file.path()).unwrap();
    // 20 ciclos de llenar ~3 KiB y borrar todo: debería seguir usando solo 2 páginas (header + 1 data page)
    for round in 0..20 {
        for i in 0..3 {
            store
                .set(format!("r{round}_{i}"), "D".repeat(900))
                .unwrap();
        }
        for i in 0..3 {
            assert!(store.delete(&format!("r{round}_{i}")).unwrap());
        }
    }

    assert_eq!(store.len(), 0);
    assert_eq!(
        store.page_count(),
        2,
        "la compactación y reutilización de ranuras debe evitar que el archivo crezca indefinidamente"
    );
}

#[test]
fn oversized_record_returns_error_without_corrupting_store() {
    let db_file = TempDbFile::new("oversized");

    {
        let mut store = DiskKvStore::open(db_file.path()).unwrap();
        store.set("sana".into(), "intacta".into()).unwrap();

        let huge_val = "V".repeat(MAX_RECORD_SIZE);
        let err = store.set("gigante".into(), huge_val).unwrap_err();
        assert!(matches!(err, DbError::RecordTooLarge { .. }));

        assert_eq!(store.len(), 1);
        assert_eq!(store.get("sana").unwrap().as_deref(), Some("intacta"));
    }

    let mut reopened = DiskKvStore::open(db_file.path()).unwrap();
    assert_eq!(reopened.len(), 1);
    assert_eq!(reopened.get("sana").unwrap().as_deref(), Some("intacta"));
}

#[test]
fn detects_corrupt_database_files() {
    let bad_file = TempDbFile::new("corrupt_header");
    fs::write(bad_file.path(), vec![0xDE; PAGE_SIZE]).unwrap();
    assert!(matches!(
        DiskKvStore::open(bad_file.path()),
        Err(DbError::CorruptData(_))
    ));
}

fn run_minidb_cli(db_path: &Path, input: &str) -> String {
    let bin = env!("CARGO_BIN_EXE_minidb");
    let mut child = Command::new(bin)
        .arg(db_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("debería ejecutar el binario minidb");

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
fn compiled_binary_persists_data_across_multiple_processes() {
    let db_file = TempDbFile::new("cli_e2e");

    // Proceso 1: escribir datos y cerrar
    let out1 = run_minidb_cli(
        db_file.path(),
        "SET nombre Andres\nSET ciudad Quito\nEXIT\n",
    );
    assert_eq!(out1, "minidb > OK\nminidb > OK\nminidb > ");

    // Proceso 2: leer lo persistido, actualizar y borrar una clave
    let out2 = run_minidb_cli(
        db_file.path(),
        "GET nombre\nGET ciudad\nSET nombre Laura\nDELETE ciudad\nDELETE inexistente\nEXIT\n",
    );
    assert_eq!(
        out2,
        "minidb > Andres\nminidb > Quito\nminidb > OK\nminidb > OK\nminidb > OK\nminidb > "
    );

    // Proceso 3: confirmar estado final tras un segundo reinicio
    let out3 = run_minidb_cli(db_file.path(), "GET nombre\nGET ciudad\nEXIT\n");
    assert_eq!(out3, "minidb > Laura\nminidb > (nil)\nminidb > ");
}
