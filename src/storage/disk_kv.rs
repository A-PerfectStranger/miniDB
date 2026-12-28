use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::error::{DbError, Result};
use crate::storage::pager::{PageId, Pager};
use crate::storage::row::KvRecord;
use crate::storage::slotted_page::{MAX_RECORD_SIZE, RecordId, SLOT_SIZE, SlottedPage};

/// Almacén clave-valor persistente respaldado por páginas de 4 KiB en disco.
///
/// Arquitectura de la Fase 2:
/// - Los registros se serializan en binario ([`KvRecord`]) y se empaquetan en
///   páginas con ranuras ([`SlottedPage`]) administradas por el [`Pager`].
/// - Al abrir el archivo, escanea la cadena de páginas enlazadas y reconstruye
///   el directorio en memoria `clave -> RecordId (page_id, slot_id)` para
///   lecturas directas O(1). (En la Fase 4 este índice pasará a disco con un B+ Tree.)
#[derive(Debug)]
pub struct DiskKvStore {
    pager: Pager,
    index: HashMap<String, RecordId>,
    page_chain: Vec<PageId>,
}

impl DiskKvStore {
    /// Abre una base de datos persistente existente o crea una nueva en `path`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let mut pager = Pager::open(path)?;
        let mut index = HashMap::new();
        let mut page_chain = Vec::new();
        let mut visited = HashSet::new();

        let mut current = pager.header().first_data_page;
        while current != 0 {
            if !visited.insert(current) {
                return Err(DbError::CorruptData(format!(
                    "ciclo detectado en la cadena de páginas en la página {current}"
                )));
            }

            let page = pager.read_page(current)?;
            SlottedPage::validate(page.data())?;

            for (slot_id, raw_bytes) in SlottedPage::live_records(page.data())? {
                let record = KvRecord::decode(raw_bytes)?;
                let rid = RecordId {
                    page_id: current,
                    slot_id,
                };
                if index.insert(record.key.clone(), rid).is_some() {
                    return Err(DbError::CorruptData(format!(
                        "clave duplicada en disco: '{}'",
                        record.key
                    )));
                }
            }

            let next = SlottedPage::next_page(page.data());
            page_chain.push(current);
            current = next;
        }

        Ok(Self {
            pager,
            index,
            page_chain,
        })
    }

    /// Inserta o actualiza `key -> value` en disco y sincroniza los cambios.
    /// Devuelve el valor anterior si la clave ya existía.
    pub fn set(&mut self, key: String, value: String) -> Result<Option<String>> {
        let encoded = KvRecord::new(key.clone(), value).encode();
        if encoded.len() > MAX_RECORD_SIZE {
            return Err(DbError::RecordTooLarge {
                size: encoded.len(),
                max: MAX_RECORD_SIZE,
            });
        }

        if let Some(&old_rid) = self.index.get(&key) {
            let old_value = self.read_record_value(old_rid)?;

            let updated_in_place = {
                let page = self.pager.read_page_mut(old_rid.page_id)?;
                SlottedPage::update(page.data_mut(), old_rid.slot_id, &encoded)?
            };

            if !updated_in_place {
                // El nuevo valor creció y ya no cabe en la página anterior:
                // primero insertamos en otra página (o una nueva) y luego borramos el viejo slot.
                let new_rid = self.insert_into_any_page(&encoded, Some(old_rid.page_id))?;
                {
                    let old_page = self.pager.read_page_mut(old_rid.page_id)?;
                    SlottedPage::delete(old_page.data_mut(), old_rid.slot_id);
                }
                self.index.insert(key, new_rid);
            }

            self.pager.flush_all()?;
            return Ok(Some(old_value));
        }

        let rid = self.insert_into_any_page(&encoded, None)?;
        self.index.insert(key, rid);
        self.pager.flush_all()?;
        Ok(None)
    }

    /// Recupera el valor de `key` leyendo la página exacta donde reside su `RecordId`.
    pub fn get(&mut self, key: &str) -> Result<Option<String>> {
        let Some(&rid) = self.index.get(key) else {
            return Ok(None);
        };
        let value = self.read_record_value(rid)?;
        Ok(Some(value))
    }

    /// Marca como borrado el registro de `key` en su página y sincroniza en disco.
    /// Devuelve `true` si la clave existía.
    pub fn delete(&mut self, key: &str) -> Result<bool> {
        let Some(rid) = self.index.remove(key) else {
            return Ok(false);
        };
        {
            let page = self.pager.read_page_mut(rid.page_id)?;
            SlottedPage::delete(page.data_mut(), rid.slot_id);
        }
        self.pager.flush_all()?;
        Ok(true)
    }

    /// Número de claves activas almacenadas.
    pub fn len(&self) -> usize {
        self.index.len()
    }

    /// Indica si no hay claves activas.
    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    /// Número total de páginas en el archivo `.db` (incluyendo la página 0 de cabecera).
    pub fn page_count(&self) -> u32 {
        self.pager.page_count()
    }

    /// Cantidad de páginas de datos enlazadas actualmente.
    pub fn data_page_count(&self) -> usize {
        self.page_chain.len()
    }

    fn read_record_value(&mut self, rid: RecordId) -> Result<String> {
        let page = self.pager.read_page(rid.page_id)?;
        let raw = SlottedPage::get(page.data(), rid.slot_id)?.ok_or_else(|| {
            DbError::CorruptData(format!(
                "el índice apunta a la ranura vacía ({}, {})",
                rid.page_id, rid.slot_id
            ))
        })?;
        let record = KvRecord::decode(raw)?;
        Ok(record.value)
    }

    fn insert_into_any_page(
        &mut self,
        encoded: &[u8],
        skip_page: Option<PageId>,
    ) -> Result<RecordId> {
        // Recorremos desde la última página hacia atrás: el caso común (append)
        // suele encajar en la última página en O(1), y si está llena revisamos
        // páginas anteriores que hayan liberado espacio tras `DELETE`.
        for idx in (0..self.page_chain.len()).rev() {
            let page_id = self.page_chain[idx];
            if skip_page == Some(page_id) {
                continue;
            }

            // Primero consultamos en modo solo lectura para no marcar como `dirty`
            // páginas llenas que no vamos a modificar.
            let can_possibly_fit = {
                let page = self.pager.read_page(page_id)?;
                let has_tombstone =
                    SlottedPage::live_count(page.data()) < SlottedPage::slot_count(page.data());
                let needed = encoded.len() + if has_tombstone { 0 } else { SLOT_SIZE };
                SlottedPage::reclaimable_free_space(page.data()) >= needed
            };

            if !can_possibly_fit {
                continue;
            }

            let page = self.pager.read_page_mut(page_id)?;
            if let Some(slot_id) = SlottedPage::insert(page.data_mut(), encoded)? {
                return Ok(RecordId { page_id, slot_id });
            }
        }

        // Ninguna página existente tiene espacio: asignamos una nueva página al final.
        let new_page_id = self.pager.allocate_page()?;
        {
            let new_page = self.pager.read_page_mut(new_page_id)?;
            SlottedPage::init(new_page.data_mut());
        }

        if let Some(&prev_tail) = self.page_chain.last() {
            let tail_page = self.pager.read_page_mut(prev_tail)?;
            SlottedPage::set_next_page(tail_page.data_mut(), new_page_id);
        } else {
            self.pager.set_first_data_page(new_page_id)?;
        }
        self.page_chain.push(new_page_id);

        let new_page = self.pager.read_page_mut(new_page_id)?;
        let slot_id = SlottedPage::insert(new_page.data_mut(), encoded)?.ok_or(
            DbError::RecordTooLarge {
                size: encoded.len(),
                max: MAX_RECORD_SIZE,
            },
        )?;

        Ok(RecordId {
            page_id: new_page_id,
            slot_id,
        })
    }
}
