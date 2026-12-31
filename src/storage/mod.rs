pub mod disk_kv;
pub mod pager;
pub mod row;
pub mod slotted_page;
pub mod table;

use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::error::{DbError, Result};
use crate::index::KeyRange;
use crate::transactions::RecoveryReport;

pub use disk_kv::DiskKvStore;
pub use pager::{CacheStats, DEFAULT_CACHE_CAPACITY, DbHeader, PAGE_SIZE, Page, PageId, Pager};
pub use row::{KvRecord, Row, Value};
pub use slotted_page::{MAX_RECORD_SIZE, RecordId, SLOT_SIZE, SlottedPage};
pub use table::{ColumnSchema, IndexSchema, TableSchema, TableStore};

/// Motor de almacenamiento unificado de `miniDB`.
///
/// Un único [`Pager`] con caché LRU y WAL administra de forma atómica:
/// - Páginas KV (Fases 1–2, `header.first_data_page`)
/// - Catálogo, tablas SQL y sus índices B+ Tree (Fases 3–4, `header.catalog_page`)
/// - Transacciones `BEGIN` / `COMMIT` / `ROLLBACK` con recuperación tras fallos.
#[derive(Debug)]
pub struct Database {
    pager: Pager,
    kv_index: HashMap<String, RecordId>,
    kv_page_chain: table::PageChain,
    tables: TableStore,
}

impl Default for Database {
    fn default() -> Self {
        Self::in_memory()
    }
}

impl Database {
    /// Crea una base de datos completa en memoria (usa el mismo motor de páginas de 4 KiB).
    pub fn in_memory() -> Self {
        Self {
            pager: Pager::in_memory(),
            kv_index: HashMap::new(),
            kv_page_chain: table::PageChain::new(),
            tables: TableStore::default(),
        }
    }

    /// Abre una base de datos persistente existente o crea una nueva en `path`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_cache_capacity(path, DEFAULT_CACHE_CAPACITY)
    }

    /// Abre una base de datos especificando la capacidad máxima del Buffer Pool LRU.
    pub fn open_with_cache_capacity(path: impl AsRef<Path>, cache_capacity: usize) -> Result<Self> {
        let mut pager = Pager::open_with_capacity(path, cache_capacity)?;
        let (kv_index, kv_page_chain) = load_kv_state(&mut pager)?;
        let tables = TableStore::load(&mut pager)?;

        Ok(Self {
            pager,
            kv_index,
            kv_page_chain,
            tables,
        })
    }

    // --- Transacciones y Recuperación (Fase 4B) ---

    pub fn begin_transaction(&mut self) -> Result<()> {
        self.pager.begin_transaction()
    }

    pub fn commit_transaction(&mut self) -> Result<()> {
        self.pager.commit_transaction()
    }

    /// Revierte todas las operaciones de la transacción activa (SQL y KV) y
    /// recarga el catálogo e índices desde el último estado confirmado.
    pub fn rollback_transaction(&mut self) -> Result<()> {
        self.pager.rollback_transaction()?;
        let (kv_index, kv_page_chain) = load_kv_state(&mut self.pager)?;
        let tables = TableStore::load(&mut self.pager)?;
        self.kv_index = kv_index;
        self.kv_page_chain = kv_page_chain;
        self.tables = tables;
        Ok(())
    }

    pub fn in_transaction(&self) -> bool {
        self.pager.in_transaction()
    }

    pub fn last_recovery(&self) -> RecoveryReport {
        self.pager.last_recovery()
    }

    /// Confirma la transacción únicamente en el WAL (sin tocar `.db` ni hacer checkpoint)
    /// para probar recuperación real tras apagón inesperado.
    pub fn commit_to_wal_only_for_crash_test(&mut self) -> Result<()> {
        self.pager.commit_to_wal_only_for_crash_test()
    }

    /// Inyecta un error de E/S en el siguiente registro WAL tras `after_batches` lotes
    /// completos de 16 páginas (para pruebas de fallo durante `COMMIT`).
    #[doc(hidden)]
    pub fn fail_next_wal_write_after_batches_for_test(&mut self, after_batches: usize) {
        self.pager
            .fail_next_wal_write_after_batches_for_test(after_batches);
    }

    // --- Operaciones KV (Fases 1 y 2) ---

    pub fn kv_set(&mut self, key: String, value: String) -> Result<Option<String>> {
        let auto_commit = !self.in_transaction();
        if auto_commit {
            self.begin_transaction()?;
        }
        match self.kv_set_inner(key, value) {
            Ok(prev) => {
                if auto_commit && let Err(err) = self.commit_transaction() {
                    let _ = self.rollback_transaction();
                    return Err(err);
                }
                Ok(prev)
            }
            Err(err) => {
                if auto_commit {
                    let _ = self.rollback_transaction();
                }
                Err(err)
            }
        }
    }

    fn kv_set_inner(&mut self, key: String, value: String) -> Result<Option<String>> {
        let encoded = KvRecord::new(key.clone(), value).encode();
        if encoded.len() > MAX_RECORD_SIZE {
            return Err(DbError::RecordTooLarge {
                size: encoded.len(),
                max: MAX_RECORD_SIZE,
            });
        }

        if let Some(&old_rid) = self.kv_index.get(&key) {
            let old_val = self.read_kv_value(old_rid)?;
            let (updated_in_place, old_hint) = {
                let page = self.pager.read_page_mut(old_rid.page_id)?;
                let ok = SlottedPage::update(page.data_mut(), old_rid.slot_id, &encoded)?;
                (ok, table::max_insertable_bytes(page.data()))
            };
            if updated_in_place {
                self.kv_page_chain.update_hint(old_rid.page_id, old_hint);
            } else {
                let new_rid = table::insert_into_page_chain(
                    &mut self.pager,
                    &mut self.kv_page_chain,
                    &encoded,
                    |p, first_id| p.set_first_data_page(first_id),
                )?;
                let hint = {
                    let old_page = self.pager.read_page_mut(old_rid.page_id)?;
                    SlottedPage::delete(old_page.data_mut(), old_rid.slot_id);
                    table::max_insertable_bytes(old_page.data())
                };
                self.kv_page_chain.update_hint(old_rid.page_id, hint);
                self.kv_index.insert(key, new_rid);
            }
            return Ok(Some(old_val));
        }

        let rid = table::insert_into_page_chain(
            &mut self.pager,
            &mut self.kv_page_chain,
            &encoded,
            |p, first_id| p.set_first_data_page(first_id),
        )?;
        self.kv_index.insert(key, rid);
        Ok(None)
    }

    pub fn kv_get(&mut self, key: &str) -> Result<Option<String>> {
        let Some(&rid) = self.kv_index.get(key) else {
            return Ok(None);
        };
        Ok(Some(self.read_kv_value(rid)?))
    }

    pub fn kv_delete(&mut self, key: &str) -> Result<bool> {
        if !self.kv_index.contains_key(key) {
            return Ok(false);
        }
        let auto_commit = !self.in_transaction();
        if auto_commit {
            self.begin_transaction()?;
        }
        match self.kv_delete_inner(key) {
            Ok(removed) => {
                if auto_commit && let Err(err) = self.commit_transaction() {
                    let _ = self.rollback_transaction();
                    return Err(err);
                }
                Ok(removed)
            }
            Err(err) => {
                if auto_commit {
                    let _ = self.rollback_transaction();
                }
                Err(err)
            }
        }
    }

    fn kv_delete_inner(&mut self, key: &str) -> Result<bool> {
        let Some(rid) = self.kv_index.remove(key) else {
            return Ok(false);
        };
        let hint = {
            let page = self.pager.read_page_mut(rid.page_id)?;
            SlottedPage::delete(page.data_mut(), rid.slot_id);
            table::max_insertable_bytes(page.data())
        };
        self.kv_page_chain.update_hint(rid.page_id, hint);
        Ok(true)
    }

    pub fn kv_len(&self) -> usize {
        self.kv_index.len()
    }

    fn read_kv_value(&mut self, rid: RecordId) -> Result<String> {
        let page = self.pager.read_page(rid.page_id)?;
        let raw = SlottedPage::get(page.data(), rid.slot_id)?.ok_or_else(|| {
            DbError::CorruptData(format!(
                "el índice KV apunta a la ranura vacía ({}, {})",
                rid.page_id, rid.slot_id
            ))
        })?;
        Ok(KvRecord::decode(raw)?.value)
    }

    // --- Operaciones SQL Relacionales e Índices (Fases 3 y 4) ---

    pub fn catalog(&self) -> &TableStore {
        &self.tables
    }

    pub fn create_table(&mut self, name: String, columns: Vec<ColumnSchema>) -> Result<()> {
        self.tables.create_table(&mut self.pager, name, columns)
    }

    pub fn create_index(
        &mut self,
        index_name: String,
        table_name: &str,
        column_index: usize,
    ) -> Result<()> {
        self.tables
            .create_index(&mut self.pager, index_name, table_name, column_index)
    }

    pub fn drop_table(&mut self, table_name: &str) -> Result<()> {
        self.tables.drop_table(&mut self.pager, table_name)
    }

    pub fn insert_row(&mut self, table_name: &str, row: &Row) -> Result<RecordId> {
        self.tables.insert_row(&mut self.pager, table_name, row)
    }

    pub fn scan_table(&mut self, table_name: &str) -> Result<Vec<(RecordId, Row)>> {
        self.tables.scan_table(&mut self.pager, table_name)
    }

    pub(crate) fn visit_table(
        &mut self,
        table_name: &str,
        visit: impl FnMut(RecordId, Row) -> Result<bool>,
    ) -> Result<()> {
        self.tables.visit_table(&mut self.pager, table_name, visit)
    }

    pub fn count_rows(&mut self, table_name: &str) -> Result<u64> {
        self.tables.count_rows(&mut self.pager, table_name)
    }

    pub fn index_scan(
        &mut self,
        root_page: PageId,
        range: KeyRange,
    ) -> Result<Vec<(RecordId, Row)>> {
        self.tables.index_scan(&mut self.pager, root_page, range)
    }

    pub fn index_scan_limited(
        &mut self,
        table_name: &str,
        root_page: PageId,
        range: KeyRange,
        limit: Option<usize>,
    ) -> Result<Vec<(RecordId, Row)>> {
        self.tables
            .index_scan_limited(&mut self.pager, Some(table_name), root_page, range, limit)
    }

    pub fn index_contains_key(&mut self, root_page: PageId, key: i64) -> Result<bool> {
        self.tables
            .index_contains_key(&mut self.pager, root_page, key)
    }

    pub fn add_column(&mut self, table_name: &str, column: ColumnSchema) -> Result<()> {
        self.tables.add_column(&mut self.pager, table_name, column)
    }

    pub fn drop_index(&mut self, index_name: &str) -> Result<()> {
        self.tables.drop_index(&mut self.pager, index_name)
    }

    pub fn delete_rows(&mut self, table_name: &str, rids: &[RecordId]) -> Result<usize> {
        self.tables.delete_rows(&mut self.pager, table_name, rids)
    }

    pub fn update_row(
        &mut self,
        table_name: &str,
        old_rid: RecordId,
        old_row: &Row,
        new_row: &Row,
    ) -> Result<RecordId> {
        self.tables
            .update_row(&mut self.pager, table_name, old_rid, old_row, new_row)
    }

    pub fn table_names(&self) -> Vec<String> {
        self.tables.table_names()
    }

    pub fn page_count(&self) -> u32 {
        self.pager.page_count()
    }

    pub fn cache_stats(&self) -> CacheStats {
        self.pager.stats()
    }

    pub fn kv_page_chain(&self) -> &[PageId] {
        self.kv_page_chain.as_slice()
    }

    pub fn pager(&self) -> &Pager {
        &self.pager
    }

    pub fn pager_mut(&mut self) -> &mut Pager {
        &mut self.pager
    }
}

fn load_kv_state(pager: &mut Pager) -> Result<(HashMap<String, RecordId>, table::PageChain)> {
    let mut kv_index = HashMap::new();
    let mut kv_page_chain = table::PageChain::new();
    let mut visited = HashSet::new();
    let mut current = pager.header().first_data_page;

    while current != 0 {
        if !visited.insert(current) {
            return Err(DbError::CorruptData(format!(
                "ciclo detectado en la cadena de páginas KV en la página {current}"
            )));
        }
        let page = pager.read_page(current)?;
        let data = page.data();
        SlottedPage::validate(data)?;
        for (slot_id, raw) in SlottedPage::live_records(data)? {
            let record = KvRecord::decode(raw)?;
            let rid = RecordId {
                page_id: current,
                slot_id,
            };
            if kv_index.insert(record.key.clone(), rid).is_some() {
                return Err(DbError::CorruptData(format!(
                    "clave KV duplicada en disco: '{}'",
                    record.key
                )));
            }
        }
        let next = SlottedPage::next_page(data);
        let hint = table::max_insertable_bytes(data);
        kv_page_chain.push(current, hint);
        current = next;
    }

    Ok((kv_index, kv_page_chain))
}
