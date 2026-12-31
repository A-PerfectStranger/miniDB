use std::collections::{HashMap, HashSet};

use crate::error::{DbError, Result};
use crate::index::{BPlusTree, KeyRange};
use crate::parser::{ColumnDef, DataType};
use crate::storage::pager::{PageId, Pager};
use crate::storage::row::{
    Row, Value, read_string, read_u8, read_u16_le, read_u32_le, write_string,
};
use crate::storage::slotted_page::{MAX_RECORD_SIZE, RecordId, SLOT_SIZE, SlottedPage};

/// Esquema persistible de una columna.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnSchema {
    pub name: String,
    pub data_type: DataType,
    pub primary_key: bool,
}

impl From<ColumnDef> for ColumnSchema {
    fn from(def: ColumnDef) -> Self {
        Self {
            name: def.name,
            data_type: def.data_type,
            primary_key: def.primary_key,
        }
    }
}

/// Metadatos persistibles de un índice B+ Tree asociado a una columna de una tabla.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexSchema {
    pub name: String,
    pub column_index: usize,
    pub root_page: PageId,
}

/// Metadatos completos de una tabla SQL, persistidos dentro del catálogo en disco.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableSchema {
    pub name: String,
    pub columns: Vec<ColumnSchema>,
    /// Primera página de la cadena enlazada de *Slotted Pages* de esta tabla (`0` = vacía).
    pub first_page: PageId,
    /// Índices B+ Tree persistidos en disco para esta tabla.
    pub indexes: Vec<IndexSchema>,
}

const TYPE_INT: u8 = 1;
const TYPE_TEXT: u8 = 2;
const TYPE_BOOL: u8 = 3;

impl TableSchema {
    /// Busca una columna por nombre (insensible a mayúsculas) y devuelve `(índice, &ColumnSchema)`.
    pub fn find_column(&self, name: &str) -> Option<(usize, &ColumnSchema)> {
        self.columns
            .iter()
            .enumerate()
            .find(|(_, col)| col.name.eq_ignore_ascii_case(name))
    }

    /// Busca un índice B+ Tree definido sobre la columna `column_index`.
    pub fn find_index_for_column(&self, column_index: usize) -> Option<&IndexSchema> {
        self.indexes
            .iter()
            .find(|idx| idx.column_index == column_index)
    }

    /// Serializa el esquema de la tabla (incluidos sus índices B+ Tree) en Little-Endian.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        write_string(&mut out, &self.name);
        out.extend_from_slice(&self.first_page.to_le_bytes());
        let col_count = u16::try_from(self.columns.len()).expect("demasiadas columnas");
        out.extend_from_slice(&col_count.to_le_bytes());

        for col in &self.columns {
            write_string(&mut out, &col.name);
            let type_tag = match col.data_type {
                DataType::Int => TYPE_INT,
                DataType::Text => TYPE_TEXT,
                DataType::Bool => TYPE_BOOL,
            };
            out.push(type_tag);
            out.push(u8::from(col.primary_key));
        }

        let idx_count = u16::try_from(self.indexes.len()).expect("demasiados índices");
        out.extend_from_slice(&idx_count.to_le_bytes());
        for idx in &self.indexes {
            write_string(&mut out, &idx.name);
            let col_idx =
                u16::try_from(idx.column_index).expect("índice de columna fuera de rango");
            out.extend_from_slice(&col_idx.to_le_bytes());
            out.extend_from_slice(&idx.root_page.to_le_bytes());
        }

        out
    }

    /// Deserializa un esquema de tabla validando integridad de todos sus campos.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let mut cursor = 0;
        let name = read_string(bytes, &mut cursor)?;
        let first_page = read_u32_le(bytes, &mut cursor)?;
        let col_count = usize::from(read_u16_le(bytes, &mut cursor)?);

        if col_count > (bytes.len() - cursor) / 6 {
            return Err(DbError::CorruptData(
                "cantidad de columnas inválida en catálogo".into(),
            ));
        }
        let mut columns = Vec::with_capacity(col_count);
        for _ in 0..col_count {
            let col_name = read_string(bytes, &mut cursor)?;
            let data_type = match read_u8(bytes, &mut cursor)? {
                TYPE_INT => DataType::Int,
                TYPE_TEXT => DataType::Text,
                TYPE_BOOL => DataType::Bool,
                other => {
                    return Err(DbError::CorruptData(format!(
                        "tipo de columna desconocido en catálogo: {other}"
                    )));
                }
            };
            let primary_key = match read_u8(bytes, &mut cursor)? {
                0 => false,
                1 => true,
                other => {
                    return Err(DbError::CorruptData(format!(
                        "bandera primary_key inválida en catálogo: {other}"
                    )));
                }
            };
            columns.push(ColumnSchema {
                name: col_name,
                data_type,
                primary_key,
            });
        }

        // Compatibilidad hacia atrás: archivos de la Fase 3 no tienen sección de índices al final.
        let mut indexes = Vec::new();
        if cursor < bytes.len() {
            let idx_count = usize::from(read_u16_le(bytes, &mut cursor)?);
            if idx_count > (bytes.len() - cursor) / 10 {
                return Err(DbError::CorruptData(
                    "cantidad de índices inválida en catálogo".into(),
                ));
            }
            indexes.reserve(idx_count);
            for _ in 0..idx_count {
                let idx_name = read_string(bytes, &mut cursor)?;
                let column_index = usize::from(read_u16_le(bytes, &mut cursor)?);
                let root_page = read_u32_le(bytes, &mut cursor)?;
                if column_index >= columns.len() {
                    return Err(DbError::CorruptData(format!(
                        "índice '{idx_name}' apunta a columna fuera de rango ({column_index})"
                    )));
                }
                indexes.push(IndexSchema {
                    name: idx_name,
                    column_index,
                    root_page,
                });
            }
        }

        if cursor != bytes.len() {
            return Err(DbError::CorruptData(format!(
                "bytes sobrantes al decodificar TableSchema: leídos {cursor} de {}",
                bytes.len()
            )));
        }

        Ok(Self {
            name,
            columns,
            first_page,
            indexes,
        })
    }
}

/// Cadena ordenada de *Slotted Pages* con pista de espacio máximo insertable por página.
#[derive(Debug, Clone, Default)]
pub(crate) struct PageChain {
    pages: Vec<PageId>,
    /// Máximo tamaño de registro (`encoded.len()`) insertable en cada página (paralelo a `pages`).
    free_space: Vec<u16>,
}

impl PageChain {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn as_slice(&self) -> &[PageId] {
        &self.pages
    }

    pub(crate) fn len(&self) -> usize {
        self.pages.len()
    }

    pub(crate) fn last(&self) -> Option<PageId> {
        self.pages.last().copied()
    }

    pub(crate) fn push(&mut self, page_id: PageId, free_hint: u16) {
        self.pages.push(page_id);
        self.free_space.push(free_hint);
    }

    pub(crate) fn update_hint(&mut self, page_id: PageId, free_hint: u16) {
        if let Some(pos) = self.pages.iter().rposition(|&p| p == page_id) {
            self.free_space[pos] = free_hint;
        }
    }
}

/// Calcula el tamaño máximo exacto de un registro insertable en una *Slotted Page*.
pub(crate) fn max_insertable_bytes(data: &[u8; crate::storage::pager::PAGE_SIZE]) -> u16 {
    let free = SlottedPage::reclaimable_free_space(data);
    let has_tombstone = SlottedPage::live_count(data) < SlottedPage::slot_count(data);
    let cap = if has_tombstone {
        free
    } else {
        free.saturating_sub(SLOT_SIZE)
    };
    cap as u16
}

#[derive(Debug, Clone)]
struct TableEntry {
    schema: TableSchema,
    /// Ranura exacta dentro de las páginas de catálogo donde vive este esquema.
    catalog_rid: RecordId,
    /// Cadena ordenada de páginas de datos que pertenecen a esta tabla con pistas de espacio libre.
    page_chain: PageChain,
}

/// Catálogo y gestor de tablas relacionales persistido sobre [`Pager`], [`SlottedPage`] y [`BPlusTree`].
#[derive(Debug, Default)]
pub struct TableStore {
    catalog_pages: PageChain,
    /// Mapa `nombre_en_minúsculas -> TableEntry`.
    tables: HashMap<String, TableEntry>,
}

impl TableStore {
    /// Carga todas las tablas, sus cadenas de páginas y metadatos de índices desde disco.
    pub fn load(pager: &mut Pager) -> Result<Self> {
        let mut catalog_pages = PageChain::new();
        let mut tables = HashMap::new();
        let mut visited_catalog = HashSet::new();

        let mut current = pager.header().catalog_page;
        while current != 0 {
            if !visited_catalog.insert(current) {
                return Err(DbError::CorruptData(format!(
                    "ciclo detectado en páginas de catálogo en la página {current}"
                )));
            }

            let (raw_schemas, next, cat_hint) = {
                let page = pager.read_page(current)?;
                let data = page.data();
                SlottedPage::validate(data)?;
                let schemas = SlottedPage::live_records(data)?
                    .into_iter()
                    .map(|(slot_id, bytes)| Ok((slot_id, TableSchema::decode(bytes)?)))
                    .collect::<Result<Vec<_>>>()?;
                (
                    schemas,
                    SlottedPage::next_page(data),
                    max_insertable_bytes(data),
                )
            };

            for (slot_id, schema) in raw_schemas {
                let key = schema.name.to_ascii_lowercase();
                if tables.contains_key(&key) {
                    return Err(DbError::CorruptData(format!(
                        "tabla duplicada en catálogo: '{}'",
                        schema.name
                    )));
                }
                let page_chain = load_page_chain(pager, schema.first_page)?;
                tables.insert(
                    key,
                    TableEntry {
                        schema,
                        catalog_rid: RecordId {
                            page_id: current,
                            slot_id,
                        },
                        page_chain,
                    },
                );
            }

            catalog_pages.push(current, cat_hint);
            current = next;
        }

        Ok(Self {
            catalog_pages,
            tables,
        })
    }

    /// Obtiene el esquema de una tabla por nombre (insensible a mayúsculas).
    pub fn get_schema(&self, table_name: &str) -> Option<&TableSchema> {
        self.tables
            .get(&table_name.to_ascii_lowercase())
            .map(|entry| &entry.schema)
    }

    /// Comprueba si ya existe un índice con el nombre indicado en cualquier tabla.
    pub fn has_index_named(&self, index_name: &str) -> bool {
        self.tables.values().any(|entry| {
            entry
                .schema
                .indexes
                .iter()
                .any(|idx| idx.name.eq_ignore_ascii_case(index_name))
        })
    }

    /// Devuelve los nombres de todas las tablas ordenados alfabéticamente.
    pub fn table_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .tables
            .values()
            .map(|e| e.schema.name.clone())
            .collect();
        names.sort_unstable();
        names
    }

    /// Crea una tabla nueva, genera índice B+ Tree automático si tiene `INT PRIMARY KEY`
    /// y persiste el esquema en el catálogo.
    pub fn create_table(
        &mut self,
        pager: &mut Pager,
        name: String,
        columns: Vec<ColumnSchema>,
    ) -> Result<()> {
        let key = name.to_ascii_lowercase();
        if self.tables.contains_key(&key) {
            return Err(DbError::ExecutionError(format!(
                "la tabla '{name}' ya existe"
            )));
        }

        let mut indexes = Vec::new();
        for (col_idx, col) in columns.iter().enumerate() {
            if col.primary_key && col.data_type == DataType::Int {
                let root_page = BPlusTree::create(pager)?;
                indexes.push(IndexSchema {
                    name: format!("pk_{}_{}", name, col.name),
                    column_index: col_idx,
                    root_page,
                });
            }
        }

        let schema = TableSchema {
            name,
            columns,
            first_page: 0,
            indexes,
        };
        let encoded = schema.encode();
        let catalog_rid =
            insert_into_page_chain(pager, &mut self.catalog_pages, &encoded, |p, first_id| {
                p.set_catalog_page(first_id)
            })?;

        self.tables.insert(
            key,
            TableEntry {
                schema,
                catalog_rid,
                page_chain: PageChain::new(),
            },
        );
        pager.flush_all()?;
        Ok(())
    }

    /// Crea un índice B+ Tree sobre una columna `INT`, lo puebla con todas las filas
    /// existentes y lo persiste en el catálogo.
    pub fn create_index(
        &mut self,
        pager: &mut Pager,
        index_name: String,
        table_name: &str,
        column_index: usize,
    ) -> Result<()> {
        if self.has_index_named(&index_name) {
            return Err(DbError::ExecutionError(format!(
                "el índice '{index_name}' ya existe"
            )));
        }

        // Guardar solo las claves enteras y sus direcciones, no las filas completas.
        let mut keys = Vec::new();
        self.visit_table(pager, table_name, |rid, row| {
            if let Some(Value::Int(val)) = row.values.get(column_index) {
                keys.push((*val, rid));
            }
            Ok(true)
        })?;
        let key = table_name.to_ascii_lowercase();
        let entry = self
            .tables
            .get_mut(&key)
            .ok_or_else(|| DbError::ExecutionError(format!("la tabla '{table_name}' no existe")))?;

        if entry.schema.find_index_for_column(column_index).is_some() {
            let col_name = &entry.schema.columns[column_index].name;
            return Err(DbError::ExecutionError(format!(
                "la columna '{col_name}' de la tabla '{}' ya tiene un índice",
                entry.schema.name
            )));
        }

        let mut root_page = BPlusTree::create(pager)?;
        for (val, rid) in keys {
            root_page = BPlusTree::insert(pager, root_page, val, rid)?;
        }

        entry.schema.indexes.push(IndexSchema {
            name: index_name,
            column_index,
            root_page,
        });
        persist_table_schema(pager, &mut self.catalog_pages, entry)?;
        pager.flush_all()?;
        Ok(())
    }

    /// Elimina una tabla del catálogo, borra a ceros y libera todas sus páginas de datos e índices.
    pub fn drop_table(&mut self, pager: &mut Pager, table_name: &str) -> Result<()> {
        let key = table_name.to_ascii_lowercase();
        let index_roots: Vec<PageId> = {
            let entry = self.tables.get(&key).ok_or_else(|| {
                DbError::ExecutionError(format!("la tabla '{table_name}' no existe"))
            })?;
            entry.schema.indexes.iter().map(|i| i.root_page).collect()
        };

        let mut index_pages = Vec::new();
        for root_page in index_roots {
            index_pages.extend(BPlusTree::collect_pages(pager, root_page)?);
        }

        let entry = self.tables.remove(&key).expect("tabla verificada");
        let cat_hint = {
            let cat_page = pager.read_page_mut(entry.catalog_rid.page_id)?;
            SlottedPage::delete(cat_page.data_mut(), entry.catalog_rid.slot_id);
            max_insertable_bytes(cat_page.data())
        };
        self.catalog_pages
            .update_hint(entry.catalog_rid.page_id, cat_hint);

        for &page_id in entry.page_chain.as_slice() {
            pager.free_page(page_id)?;
        }
        for page_id in index_pages {
            pager.free_page(page_id)?;
        }

        pager.flush_all()?;
        Ok(())
    }

    /// Inserta una fila serializada en la tabla, actualiza todos sus índices B+ Tree
    /// y sincroniza los cambios a disco.
    pub fn insert_row(
        &mut self,
        pager: &mut Pager,
        table_name: &str,
        row: &Row,
    ) -> Result<RecordId> {
        let encoded = row.encode();
        if encoded.len() > MAX_RECORD_SIZE {
            return Err(DbError::RecordTooLarge {
                size: encoded.len(),
                max: MAX_RECORD_SIZE,
            });
        }

        let key = table_name.to_ascii_lowercase();
        let entry = self
            .tables
            .get_mut(&key)
            .ok_or_else(|| DbError::ExecutionError(format!("la tabla '{table_name}' no existe")))?;

        let mut schema_changed = false;
        let rid = insert_into_page_chain(pager, &mut entry.page_chain, &encoded, |_, first_id| {
            entry.schema.first_page = first_id;
            schema_changed = true;
            Ok(())
        })?;

        // Mantener sincronizados todos los índices B+ Tree de esta tabla.
        for idx in &mut entry.schema.indexes {
            if let Value::Int(val) = row.values[idx.column_index] {
                let new_root = BPlusTree::insert(pager, idx.root_page, val, rid)?;
                if new_root != idx.root_page {
                    idx.root_page = new_root;
                    schema_changed = true;
                }
            }
        }

        if schema_changed {
            persist_table_schema(pager, &mut self.catalog_pages, entry)?;
        }

        pager.flush_all()?;
        Ok(rid)
    }

    /// Escanea secuencialmente todas las filas activas de una tabla (`SeqScan`).
    pub fn scan_table(&self, pager: &mut Pager, table_name: &str) -> Result<Vec<(RecordId, Row)>> {
        let mut rows = Vec::new();
        self.visit_table(pager, table_name, |rid, row| {
            rows.push((rid, row));
            Ok(true)
        })?;
        Ok(rows)
    }

    /// Entrega una fila a la vez. El visitante devuelve false para detener el recorrido.
    pub(crate) fn visit_table(
        &self,
        pager: &mut Pager,
        table_name: &str,
        mut visit: impl FnMut(RecordId, Row) -> Result<bool>,
    ) -> Result<()> {
        let entry = self
            .tables
            .get(&table_name.to_ascii_lowercase())
            .ok_or_else(|| DbError::ExecutionError(format!("la tabla '{table_name}' no existe")))?;
        for &page_id in entry.page_chain.as_slice() {
            let data = pager.read_page(page_id)?.data();
            for slot_id in 0..SlottedPage::slot_count(data) {
                let Some(raw) = SlottedPage::get(data, slot_id)? else {
                    continue;
                };
                let mut row = Row::decode(raw)?;
                pad_row_for_schema(&mut row, entry.schema.columns.len());
                if !visit(RecordId { page_id, slot_id }, row)? {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// Cuenta el total de filas vivas de una tabla leyendo solo los headers de página (`O(páginas)` sin decodificar filas).
    pub fn count_rows(&self, pager: &mut Pager, table_name: &str) -> Result<u64> {
        let key = table_name.to_ascii_lowercase();
        let entry = self
            .tables
            .get(&key)
            .ok_or_else(|| DbError::ExecutionError(format!("la tabla '{table_name}' no existe")))?;

        let mut total = 0u64;
        for &page_id in entry.page_chain.as_slice() {
            let page = pager.read_page(page_id)?;
            total += u64::from(SlottedPage::live_count(page.data()));
        }
        Ok(total)
    }

    /// Recupera únicamente las filas apuntadas por un índice B+ Tree dentro de `range` (`IndexScan`).
    pub fn index_scan(
        &self,
        pager: &mut Pager,
        root_page: PageId,
        range: KeyRange,
    ) -> Result<Vec<(RecordId, Row)>> {
        self.index_scan_limited(pager, None, root_page, range, None)
    }

    /// Variante de `index_scan` con corte temprano `limit` y relleno transparente de columnas nuevas (`ALTER TABLE`).
    pub fn index_scan_limited(
        &self,
        pager: &mut Pager,
        table_name: Option<&str>,
        root_page: PageId,
        range: KeyRange,
        limit: Option<usize>,
    ) -> Result<Vec<(RecordId, Row)>> {
        let expected_cols = table_name
            .and_then(|t| self.get_schema(t))
            .map(|s| s.columns.len());
        let rids = BPlusTree::search_range_limited(pager, root_page, range, limit)?;
        let mut rows = Vec::with_capacity(rids.len());
        for rid in rids {
            let mut row = Self::fetch_row(pager, rid)?;
            if let Some(cols) = expected_cols {
                pad_row_for_schema(&mut row, cols);
            }
            rows.push((rid, row));
        }
        Ok(rows)
    }

    /// Comprueba en tiempo `O(log N)` si `key` existe en un índice B+ Tree.
    pub fn index_contains_key(
        &self,
        pager: &mut Pager,
        root_page: PageId,
        key: i64,
    ) -> Result<bool> {
        Ok(
            !BPlusTree::search_range_limited(pager, root_page, KeyRange::eq(key), Some(1))?
                .is_empty(),
        )
    }

    /// Lee una fila individual directamente por su [`RecordId`] (`O(1)` accesos a página).
    pub fn fetch_row(pager: &mut Pager, rid: RecordId) -> Result<Row> {
        let page = pager.read_page(rid.page_id)?;
        let raw = SlottedPage::get(page.data(), rid.slot_id)?.ok_or_else(|| {
            DbError::CorruptData(format!(
                "el índice apunta a una ranura vacía ({}, {})",
                rid.page_id, rid.slot_id
            ))
        })?;
        Row::decode(raw)
    }

    /// Añade una columna nueva al esquema de una tabla en `O(1)` (sin reescribir filas existentes;
    /// las filas previas devuelven `NULL` en la nueva columna al leerse).
    pub fn add_column(
        &mut self,
        pager: &mut Pager,
        table_name: &str,
        column: ColumnSchema,
    ) -> Result<()> {
        let key = table_name.to_ascii_lowercase();
        let entry = self
            .tables
            .get_mut(&key)
            .ok_or_else(|| DbError::ExecutionError(format!("la tabla '{table_name}' no existe")))?;
        if entry.schema.find_column(&column.name).is_some() {
            return Err(DbError::ExecutionError(format!(
                "la columna '{}' ya existe en la tabla '{}'",
                column.name, entry.schema.name
            )));
        }
        if column.primary_key {
            return Err(DbError::ExecutionError(
                "ALTER TABLE ADD COLUMN no permite añadir una segunda PRIMARY KEY".into(),
            ));
        }

        entry.schema.columns.push(column);
        persist_table_schema(pager, &mut self.catalog_pages, entry)?;
        pager.flush_all()?;
        Ok(())
    }

    /// Elimina un índice secundario por nombre del catálogo y libera todas sus páginas B+ Tree.
    pub fn drop_index(&mut self, pager: &mut Pager, index_name: &str) -> Result<()> {
        let target_key = self
            .tables
            .iter()
            .find_map(|(k, entry)| {
                entry
                    .schema
                    .indexes
                    .iter()
                    .position(|idx| idx.name.eq_ignore_ascii_case(index_name))
                    .map(|pos| (k.clone(), pos))
            })
            .ok_or_else(|| {
                DbError::ExecutionError(format!("el índice '{index_name}' no existe"))
            })?;

        let (table_key, idx_pos) = target_key;
        let root_page = {
            let entry = self.tables.get(&table_key).expect("tabla existe");
            let idx = &entry.schema.indexes[idx_pos];
            if entry.schema.columns[idx.column_index].primary_key {
                return Err(DbError::ExecutionError(format!(
                    "no se puede eliminar el índice automático de PRIMARY KEY '{index_name}'"
                )));
            }
            idx.root_page
        };

        let index_pages = BPlusTree::collect_pages(pager, root_page)?;
        let entry = self.tables.get_mut(&table_key).expect("tabla existe");
        entry.schema.indexes.remove(idx_pos);
        persist_table_schema(pager, &mut self.catalog_pages, entry)?;

        for page_id in index_pages {
            pager.free_page(page_id)?;
        }

        pager.flush_all()?;
        Ok(())
    }

    /// Elimina filas por su [`RecordId`], actualizando todos los índices B+ Tree de la tabla.
    pub fn delete_rows(
        &mut self,
        pager: &mut Pager,
        table_name: &str,
        rids: &[RecordId],
    ) -> Result<usize> {
        let key = table_name.to_ascii_lowercase();
        let indexes = {
            let entry = self.tables.get(&key).ok_or_else(|| {
                DbError::ExecutionError(format!("la tabla '{table_name}' no existe"))
            })?;
            entry.schema.indexes.clone()
        };

        let mut deleted = 0;
        let mut updated_hints: Vec<(PageId, u16)> = Vec::new();
        for &rid in rids {
            if !indexes.is_empty() {
                let row = Self::fetch_row(pager, rid)?;
                for idx in &indexes {
                    if let Some(Value::Int(val)) = row.values.get(idx.column_index) {
                        let _ = BPlusTree::delete(pager, idx.root_page, *val, rid)?;
                    }
                }
            }

            let page = pager.read_page_mut(rid.page_id)?;
            if SlottedPage::delete(page.data_mut(), rid.slot_id) {
                deleted += 1;
                updated_hints.push((rid.page_id, max_insertable_bytes(page.data())));
            }
        }

        if let Some(entry) = self.tables.get_mut(&key) {
            for (page_id, hint) in updated_hints {
                entry.page_chain.update_hint(page_id, hint);
            }
        }

        if deleted > 0 {
            pager.flush_all()?;
        }
        Ok(deleted)
    }

    /// Actualiza una fila existente por su [`RecordId`] manteniendo sincronizados todos
    /// los índices B+ Tree de la tabla (incluso si la fila crece y cambia de página).
    pub fn update_row(
        &mut self,
        pager: &mut Pager,
        table_name: &str,
        old_rid: RecordId,
        old_row: &Row,
        new_row: &Row,
    ) -> Result<RecordId> {
        let encoded = new_row.encode();
        if encoded.len() > MAX_RECORD_SIZE {
            return Err(DbError::RecordTooLarge {
                size: encoded.len(),
                max: MAX_RECORD_SIZE,
            });
        }

        let key = table_name.to_ascii_lowercase();
        let entry = self
            .tables
            .get_mut(&key)
            .ok_or_else(|| DbError::ExecutionError(format!("la tabla '{table_name}' no existe")))?;

        let (updated_in_place, old_hint) = {
            let page = pager.read_page_mut(old_rid.page_id)?;
            let ok = SlottedPage::update(page.data_mut(), old_rid.slot_id, &encoded)?;
            (ok, max_insertable_bytes(page.data()))
        };

        let mut schema_changed = false;
        let new_rid = if updated_in_place {
            entry.page_chain.update_hint(old_rid.page_id, old_hint);
            old_rid
        } else {
            let rid =
                insert_into_page_chain(pager, &mut entry.page_chain, &encoded, |_, first_id| {
                    entry.schema.first_page = first_id;
                    schema_changed = true;
                    Ok(())
                })?;
            let hint = {
                let old_page = pager.read_page_mut(old_rid.page_id)?;
                SlottedPage::delete(old_page.data_mut(), old_rid.slot_id);
                max_insertable_bytes(old_page.data())
            };
            entry.page_chain.update_hint(old_rid.page_id, hint);
            rid
        };

        for idx in &mut entry.schema.indexes {
            let old_val = old_row.values.get(idx.column_index).unwrap_or(&Value::Null);
            let new_val = new_row.values.get(idx.column_index).unwrap_or(&Value::Null);
            if old_val == new_val && old_rid == new_rid {
                continue;
            }
            if let Value::Int(v) = old_val {
                let _ = BPlusTree::delete(pager, idx.root_page, *v, old_rid)?;
            }
            if let Value::Int(v) = new_val {
                let new_root = BPlusTree::insert(pager, idx.root_page, *v, new_rid)?;
                if new_root != idx.root_page {
                    idx.root_page = new_root;
                    schema_changed = true;
                }
            }
        }

        if schema_changed {
            persist_table_schema(pager, &mut self.catalog_pages, entry)?;
        }

        pager.flush_all()?;
        Ok(new_rid)
    }

    /// Páginas ocupadas actualmente por el catálogo de tablas (para Modo Rayos X).
    pub fn catalog_pages(&self) -> &[PageId] {
        self.catalog_pages.as_slice()
    }

    /// Mapa `(nombre_tabla, cadena_de_páginas, esquema)` para diagnóstico `.pages`.
    pub fn table_page_ownership(&self) -> Vec<(&TableSchema, &[PageId])> {
        self.tables
            .values()
            .map(|e| (&e.schema, e.page_chain.as_slice()))
            .collect()
    }
}

#[inline]
fn pad_row_for_schema(row: &mut Row, expected_cols: usize) {
    if row.values.len() < expected_cols {
        row.values.resize(expected_cols, Value::Null);
    }
}

fn persist_table_schema(
    pager: &mut Pager,
    catalog_pages: &mut PageChain,
    entry: &mut TableEntry,
) -> Result<()> {
    let encoded = entry.schema.encode();
    let (updated, hint) = {
        let cat_page = pager.read_page_mut(entry.catalog_rid.page_id)?;
        let ok = SlottedPage::update(cat_page.data_mut(), entry.catalog_rid.slot_id, &encoded)?;
        (ok, max_insertable_bytes(cat_page.data()))
    };
    if updated {
        catalog_pages.update_hint(entry.catalog_rid.page_id, hint);
    } else {
        let new_rid = insert_into_page_chain(pager, catalog_pages, &encoded, |p, first_id| {
            p.set_catalog_page(first_id)
        })?;
        let old_hint = {
            let old_page = pager.read_page_mut(entry.catalog_rid.page_id)?;
            SlottedPage::delete(old_page.data_mut(), entry.catalog_rid.slot_id);
            max_insertable_bytes(old_page.data())
        };
        catalog_pages.update_hint(entry.catalog_rid.page_id, old_hint);
        entry.catalog_rid = new_rid;
    }
    Ok(())
}

/// Recorre y valida una cadena de *Slotted Pages* comenzando en `first_page`.
fn load_page_chain(pager: &mut Pager, first_page: PageId) -> Result<PageChain> {
    let mut chain = PageChain::new();
    let mut visited = HashSet::new();
    let mut current = first_page;

    while current != 0 {
        if !visited.insert(current) {
            return Err(DbError::CorruptData(format!(
                "ciclo detectado en la cadena de páginas de tabla en la página {current}"
            )));
        }
        let page = pager.read_page(current)?;
        let data = page.data();
        SlottedPage::validate(data)?;
        let next = SlottedPage::next_page(data);
        let hint = max_insertable_bytes(data);
        chain.push(current, hint);
        current = next;
    }

    Ok(chain)
}

/// Inserta un registro binario en una cadena de *Slotted Pages*, reutilizando espacio
/// libre de páginas existentes (guiado por pistas de espacio libre sin leer páginas llenas)
/// o reservando y enlazando una página nueva al final.
pub(crate) fn insert_into_page_chain<F>(
    pager: &mut Pager,
    page_chain: &mut PageChain,
    encoded: &[u8],
    on_first_page: F,
) -> Result<RecordId>
where
    F: FnOnce(&mut Pager, PageId) -> Result<()>,
{
    if encoded.len() > MAX_RECORD_SIZE {
        return Err(DbError::RecordTooLarge {
            size: encoded.len(),
            max: MAX_RECORD_SIZE,
        });
    }

    for idx in (0..page_chain.len()).rev() {
        if usize::from(page_chain.free_space[idx]) < encoded.len() {
            continue;
        }
        let page_id = page_chain.pages[idx];
        let page = pager.read_page_mut(page_id)?;
        let inserted = SlottedPage::insert(page.data_mut(), encoded)?;
        page_chain.free_space[idx] = max_insertable_bytes(page.data());
        if let Some(slot_id) = inserted {
            return Ok(RecordId { page_id, slot_id });
        }
    }

    let new_page_id = pager.allocate_page()?;
    {
        let page = pager.read_page_mut(new_page_id)?;
        SlottedPage::init(page.data_mut());
    }

    if let Some(prev_tail) = page_chain.last() {
        let tail = pager.read_page_mut(prev_tail)?;
        SlottedPage::set_next_page(tail.data_mut(), new_page_id);
    } else {
        on_first_page(pager, new_page_id)?;
    }

    let (slot_id, free_hint) = {
        let new_page = pager.read_page_mut(new_page_id)?;
        let slot_id =
            SlottedPage::insert(new_page.data_mut(), encoded)?.ok_or(DbError::RecordTooLarge {
                size: encoded.len(),
                max: MAX_RECORD_SIZE,
            })?;
        (slot_id, max_insertable_bytes(new_page.data()))
    };
    page_chain.push(new_page_id, free_hint);

    Ok(RecordId {
        page_id: new_page_id,
        slot_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_roundtrip_and_table_crud_over_pager() {
        let mut pager = Pager::in_memory();
        let mut store = TableStore::load(&mut pager).unwrap();

        store
            .create_table(
                &mut pager,
                "users".into(),
                vec![
                    ColumnSchema {
                        name: "id".into(),
                        data_type: DataType::Int,
                        primary_key: true,
                    },
                    ColumnSchema {
                        name: "name".into(),
                        data_type: DataType::Text,
                        primary_key: false,
                    },
                ],
            )
            .unwrap();

        // Debe haberse creado un índice B+ Tree automático para `id INT PRIMARY KEY`
        let pk_idx = store
            .get_schema("users")
            .unwrap()
            .find_index_for_column(0)
            .unwrap()
            .clone();

        let r1 = Row::new(vec![Value::Int(1), Value::Text("Carlos".into())]);
        let r2 = Row::new(vec![Value::Int(2), Value::Text("Laura".into())]);
        let rid1 = store.insert_row(&mut pager, "users", &r1).unwrap();
        let _rid2 = store.insert_row(&mut pager, "users", &r2).unwrap();

        // Verificar lectura directa por índice
        let found = store
            .index_scan(&mut pager, pk_idx.root_page, KeyRange::eq(2))
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1, r2);

        // Recargar el catálogo desde las mismas páginas del Pager
        let reloaded = TableStore::load(&mut pager).unwrap();
        let scanned = reloaded.scan_table(&mut pager, "USERS").unwrap();
        assert_eq!(scanned.len(), 2);
        assert_eq!(scanned[0].1, r1);
        assert_eq!(scanned[1].1, r2);

        // Borrar fila 1 y confirmar que también desapareció del índice B+ Tree
        assert_eq!(store.delete_rows(&mut pager, "users", &[rid1]).unwrap(), 1);
        assert!(
            !store
                .index_contains_key(&mut pager, pk_idx.root_page, 1)
                .unwrap()
        );
        assert!(
            store
                .index_contains_key(&mut pager, pk_idx.root_page, 2)
                .unwrap()
        );
    }
}
