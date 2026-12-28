use std::collections::{HashMap, HashSet};

use crate::error::{DbError, Result};
use crate::parser::{ColumnDef, DataType};
use crate::storage::pager::{PageId, Pager};
use crate::storage::row::{Row, read_string, read_u8, read_u16_le, read_u32_le, write_string};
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

/// Metadatos completos de una tabla SQL, persistidos dentro del catálogo en disco.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableSchema {
    pub name: String,
    pub columns: Vec<ColumnSchema>,
    /// Primera página de la cadena enlazada de *Slotted Pages* de esta tabla (`0` = vacía).
    pub first_page: PageId,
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

    /// Serializa el esquema de la tabla a bytes Little-Endian para guardarlo en el catálogo.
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
        out
    }

    /// Deserializa un esquema de tabla validando integridad de todos sus campos.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let mut cursor = 0;
        let name = read_string(bytes, &mut cursor)?;
        let first_page = read_u32_le(bytes, &mut cursor)?;
        let col_count = usize::from(read_u16_le(bytes, &mut cursor)?);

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
        })
    }
}

#[derive(Debug, Clone)]
struct TableEntry {
    schema: TableSchema,
    /// Ranura exacta dentro de las páginas de catálogo donde vive este esquema.
    catalog_rid: RecordId,
    /// Cadena ordenada de páginas de datos que pertenecen a esta tabla.
    page_chain: Vec<PageId>,
}

/// Catálogo y gestor de tablas relacionales persistido sobre [`Pager`] y [`SlottedPage`].
///
/// - El catálogo guarda cada [`TableSchema`] como un registro binario dentro de la
///   cadena de páginas que comienza en `pager.header().catalog_page`.
/// - Cada tabla tiene su propia cadena independiente de *Slotted Pages* que comienza
///   en `schema.first_page`, donde cada registro es una [`Row`] serializada.
#[derive(Debug, Default)]
pub struct TableStore {
    catalog_pages: Vec<PageId>,
    /// Mapa `nombre_en_minúsculas -> TableEntry`.
    tables: HashMap<String, TableEntry>,
}

impl TableStore {
    /// Carga todas las tablas y sus cadenas de páginas desde `pager.header().catalog_page`.
    pub fn load(pager: &mut Pager) -> Result<Self> {
        let mut catalog_pages = Vec::new();
        let mut tables = HashMap::new();
        let mut visited_catalog = HashSet::new();

        let mut current = pager.header().catalog_page;
        while current != 0 {
            if !visited_catalog.insert(current) {
                return Err(DbError::CorruptData(format!(
                    "ciclo detectado en páginas de catálogo en la página {current}"
                )));
            }

            let raw_schemas: Vec<(u16, TableSchema)> = {
                let page = pager.read_page(current)?;
                SlottedPage::validate(page.data())?;
                SlottedPage::live_records(page.data())?
                    .into_iter()
                    .map(|(slot_id, bytes)| Ok((slot_id, TableSchema::decode(bytes)?)))
                    .collect::<Result<Vec<_>>>()?
            };

            let next = {
                let page = pager.read_page(current)?;
                SlottedPage::next_page(page.data())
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

            catalog_pages.push(current);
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

    /// Devuelve los nombres de todas las tablas ordenados alfabéticamente.
    pub fn table_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.tables.values().map(|e| e.schema.name.clone()).collect();
        names.sort_unstable();
        names
    }

    /// Crea una tabla nueva, persiste su esquema en el catálogo y sincroniza a disco.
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

        let schema = TableSchema {
            name,
            columns,
            first_page: 0,
        };
        let encoded = schema.encode();
        let catalog_rid = insert_into_page_chain(
            pager,
            &mut self.catalog_pages,
            &encoded,
            |p, first_id| p.set_catalog_page(first_id),
        )?;

        self.tables.insert(
            key,
            TableEntry {
                schema,
                catalog_rid,
                page_chain: Vec::new(),
            },
        );
        pager.flush_all()?;
        Ok(())
    }

    /// Elimina una tabla del catálogo y limpia las ranuras de sus páginas de datos.
    pub fn drop_table(&mut self, pager: &mut Pager, table_name: &str) -> Result<()> {
        let key = table_name.to_ascii_lowercase();
        let entry = self.tables.remove(&key).ok_or_else(|| {
            DbError::ExecutionError(format!("la tabla '{table_name}' no existe"))
        })?;

        // Eliminar entrada del catálogo
        {
            let cat_page = pager.read_page_mut(entry.catalog_rid.page_id)?;
            SlottedPage::delete(cat_page.data_mut(), entry.catalog_rid.slot_id);
        }

        // Limpiar registros de sus páginas de datos (las páginas quedan vacías y válidas)
        for page_id in entry.page_chain {
            let page = pager.read_page_mut(page_id)?;
            SlottedPage::init(page.data_mut());
        }

        pager.flush_all()?;
        Ok(())
    }

    /// Inserta una fila serializada en la tabla indicada y sincroniza a disco.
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
        let entry = self.tables.get_mut(&key).ok_or_else(|| {
            DbError::ExecutionError(format!("la tabla '{table_name}' no existe"))
        })?;

        let mut new_first_page: Option<PageId> = None;
        let rid = insert_into_page_chain(pager, &mut entry.page_chain, &encoded, |_, first_id| {
            new_first_page = Some(first_id);
            Ok(())
        })?;

        if let Some(first_id) = new_first_page {
            entry.schema.first_page = first_id;
            let updated_schema = entry.schema.encode();
            let cat_page = pager.read_page_mut(entry.catalog_rid.page_id)?;
            let updated =
                SlottedPage::update(cat_page.data_mut(), entry.catalog_rid.slot_id, &updated_schema)?;
            if !updated {
                return Err(DbError::CorruptData(
                    "no se pudo actualizar first_page en el catálogo".into(),
                ));
            }
        }

        pager.flush_all()?;
        Ok(rid)
    }

    /// Escanea secuencialmente todas las filas activas de una tabla (`SeqScan`).
    pub fn scan_table(&self, pager: &mut Pager, table_name: &str) -> Result<Vec<(RecordId, Row)>> {
        let key = table_name.to_ascii_lowercase();
        let entry = self.tables.get(&key).ok_or_else(|| {
            DbError::ExecutionError(format!("la tabla '{table_name}' no existe"))
        })?;

        let mut rows = Vec::new();
        for &page_id in &entry.page_chain {
            let page = pager.read_page(page_id)?;
            for (slot_id, raw) in SlottedPage::live_records(page.data())? {
                let row = Row::decode(raw)?;
                rows.push((RecordId { page_id, slot_id }, row));
            }
        }
        Ok(rows)
    }

    /// Elimina un conjunto de filas por su [`RecordId`] y sincroniza a disco.
    pub fn delete_rows(
        &mut self,
        pager: &mut Pager,
        table_name: &str,
        rids: &[RecordId],
    ) -> Result<usize> {
        let key = table_name.to_ascii_lowercase();
        if !self.tables.contains_key(&key) {
            return Err(DbError::ExecutionError(format!(
                "la tabla '{table_name}' no existe"
            )));
        }

        let mut deleted = 0;
        for &rid in rids {
            let page = pager.read_page_mut(rid.page_id)?;
            if SlottedPage::delete(page.data_mut(), rid.slot_id) {
                deleted += 1;
            }
        }

        if deleted > 0 {
            pager.flush_all()?;
        }
        Ok(deleted)
    }
}

/// Recorre y valida una cadena de *Slotted Pages* comenzando en `first_page`.
fn load_page_chain(pager: &mut Pager, first_page: PageId) -> Result<Vec<PageId>> {
    let mut chain = Vec::new();
    let mut visited = HashSet::new();
    let mut current = first_page;

    while current != 0 {
        if !visited.insert(current) {
            return Err(DbError::CorruptData(format!(
                "ciclo detectado en la cadena de páginas de tabla en la página {current}"
            )));
        }
        let page = pager.read_page(current)?;
        SlottedPage::validate(page.data())?;
        let next = SlottedPage::next_page(page.data());
        chain.push(current);
        current = next;
    }

    Ok(chain)
}

/// Inserta un registro binario en una cadena de *Slotted Pages*, reutilizando espacio
/// libre de páginas existentes o reservando y enlazando una página nueva al final.
pub(crate) fn insert_into_page_chain<F>(
    pager: &mut Pager,
    page_chain: &mut Vec<PageId>,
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
        let page_id = page_chain[idx];
        let can_fit = {
            let page = pager.read_page(page_id)?;
            let has_tombstone =
                SlottedPage::live_count(page.data()) < SlottedPage::slot_count(page.data());
            let needed = encoded.len() + if has_tombstone { 0 } else { SLOT_SIZE };
            SlottedPage::reclaimable_free_space(page.data()) >= needed
        };
        if !can_fit {
            continue;
        }
        let page = pager.read_page_mut(page_id)?;
        if let Some(slot_id) = SlottedPage::insert(page.data_mut(), encoded)? {
            return Ok(RecordId { page_id, slot_id });
        }
    }

    let new_page_id = pager.allocate_page()?;
    {
        let page = pager.read_page_mut(new_page_id)?;
        SlottedPage::init(page.data_mut());
    }

    if let Some(&prev_tail) = page_chain.last() {
        let tail = pager.read_page_mut(prev_tail)?;
        SlottedPage::set_next_page(tail.data_mut(), new_page_id);
    } else {
        on_first_page(pager, new_page_id)?;
    }
    page_chain.push(new_page_id);

    let new_page = pager.read_page_mut(new_page_id)?;
    let slot_id =
        SlottedPage::insert(new_page.data_mut(), encoded)?.ok_or(DbError::RecordTooLarge {
            size: encoded.len(),
            max: MAX_RECORD_SIZE,
        })?;

    Ok(RecordId {
        page_id: new_page_id,
        slot_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::row::Value;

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

        let r1 = Row::new(vec![Value::Int(1), Value::Text("Carlos".into())]);
        let r2 = Row::new(vec![Value::Int(2), Value::Text("Laura".into())]);
        let rid1 = store.insert_row(&mut pager, "users", &r1).unwrap();
        let _rid2 = store.insert_row(&mut pager, "users", &r2).unwrap();

        // Recargar el catálogo desde las mismas páginas del Pager
        let reloaded = TableStore::load(&mut pager).unwrap();
        let scanned = reloaded.scan_table(&mut pager, "USERS").unwrap();
        assert_eq!(scanned.len(), 2);
        assert_eq!(scanned[0].1, r1);
        assert_eq!(scanned[1].1, r2);

        // Borrar fila 1
        assert_eq!(store.delete_rows(&mut pager, "users", &[rid1]).unwrap(), 1);
        let after = store.scan_table(&mut pager, "users").unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].1, r2);
    }
}
