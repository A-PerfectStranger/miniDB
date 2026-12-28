use crate::error::{DbError, Result};
use crate::storage::pager::{PAGE_SIZE, PageId};

/// Tipo de página correspondiente a una página de registros de longitud variable.
pub const PAGE_TYPE_SLOTTED_DATA: u8 = 1;

/// Tamaño en bytes de la cabecera interna de una Slotted Page.
pub const SLOTTED_HEADER_SIZE: usize = 16;

/// Tamaño en bytes de cada entrada del directorio de ranuras: `(offset: u16, length: u16)`.
pub const SLOT_SIZE: usize = 4;

/// Tamaño máximo de un registro individual dentro de una página de 4 KiB.
pub const MAX_RECORD_SIZE: usize = PAGE_SIZE - SLOTTED_HEADER_SIZE - SLOT_SIZE;

/// Dirección física estable de un registro: `(página, ranura)`.
///
/// Incluso si la página se compacta internamente para desfragmentar espacio,
/// `slot_id` nunca cambia; solo se actualiza el `offset` guardado en esa ranura.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RecordId {
    pub page_id: PageId,
    pub slot_id: u16,
}

/// Operaciones sobre una página de tamaño fijo con diseño *Slotted Page*.
///
/// Distribución interna de los 4096 bytes:
/// ```text
/// +---------------------------------------------------------------+
/// | Cabecera (16 B):                                              |
/// |   [0]      page_type  (u8 = 1)                                |
/// |   [1..4]   reservado  ([0, 0, 0])                             |
/// |   [4..8]   next_page  (u32 LE, 0 = última página)             |
/// |   [8..10]  slot_count (u16 LE)                                |
/// |   [10..12] free_start (u16 LE, crece hacia adelante ->)       |
/// |   [12..14] free_end   (u16 LE, crece hacia atrás    <-)       |
/// |   [14..16] live_count (u16 LE, ranuras activas no borradas)   |
/// +---------------------------------------------------------------+
/// | Directorio de ranuras (4 B por ranura: offset u16, len u16)   |
/// +---------------------------------------------------------------+
/// |                  <--- ESPACIO LIBRE --->                      |
/// +---------------------------------------------------------------+
/// |  Datos de registros (empaquetados desde el final de página)   |
/// +---------------------------------------------------------------+
/// ```
pub struct SlottedPage;

impl SlottedPage {
    /// Inicializa un buffer de 4 KiB como una Slotted Page vacía válida.
    pub fn init(buf: &mut [u8; PAGE_SIZE]) {
        buf.fill(0);
        buf[0] = PAGE_TYPE_SLOTTED_DATA;
        write_u32(buf, 4, 0);
        write_u16(buf, 8, 0);
        write_u16(buf, 10, SLOTTED_HEADER_SIZE as u16);
        write_u16(buf, 12, PAGE_SIZE as u16);
        write_u16(buf, 14, 0);
    }

    /// Verifica todas las invariantes estructurales de la página para detectar corrupción.
    pub fn validate(buf: &[u8; PAGE_SIZE]) -> Result<()> {
        if buf[0] != PAGE_TYPE_SLOTTED_DATA {
            return Err(DbError::CorruptData(format!(
                "tipo de página inválido: {} (esperado: {PAGE_TYPE_SLOTTED_DATA})",
                buf[0]
            )));
        }

        let slot_count = Self::slot_count(buf);
        let free_start = usize::from(Self::free_start(buf));
        let free_end = usize::from(Self::free_end(buf));
        let expected_free_start = SLOTTED_HEADER_SIZE + usize::from(slot_count) * SLOT_SIZE;

        if free_start != expected_free_start {
            return Err(DbError::CorruptData(format!(
                "free_start ({free_start}) inconsistente con slot_count ({slot_count})"
            )));
        }
        if free_start > free_end || free_end > PAGE_SIZE {
            return Err(DbError::CorruptData(format!(
                "punteros de espacio libre inválidos: free_start={free_start}, free_end={free_end}"
            )));
        }

        let mut occupied = [false; PAGE_SIZE];
        let mut counted_live: u16 = 0;
        for slot_id in 0..slot_count {
            let (offset, length) = read_slot(buf, slot_id);
            if length == 0 {
                continue;
            }
            counted_live = counted_live.saturating_add(1);
            let start = usize::from(offset);
            let end = start + usize::from(length);
            if start < free_end || end > PAGE_SIZE {
                return Err(DbError::CorruptData(format!(
                    "ranura {slot_id} apunta fuera del área de datos ({start}..{end}, free_end={free_end})"
                )));
            }
            if occupied[start..end].contains(&true) {
                return Err(DbError::CorruptData(format!(
                    "ranura {slot_id} superpuesta"
                )));
            }
            occupied[start..end].fill(true);
        }

        let live_count = Self::live_count(buf);
        if counted_live != live_count {
            return Err(DbError::CorruptData(format!(
                "live_count ({live_count}) no coincide con ranuras activas ({counted_live})"
            )));
        }

        Ok(())
    }

    pub fn next_page(buf: &[u8; PAGE_SIZE]) -> PageId {
        read_u32(buf, 4)
    }

    pub fn set_next_page(buf: &mut [u8; PAGE_SIZE], next: PageId) {
        write_u32(buf, 4, next);
    }

    pub fn slot_count(buf: &[u8; PAGE_SIZE]) -> u16 {
        read_u16(buf, 8)
    }

    pub fn free_start(buf: &[u8; PAGE_SIZE]) -> u16 {
        read_u16(buf, 10)
    }

    pub fn free_end(buf: &[u8; PAGE_SIZE]) -> u16 {
        read_u16(buf, 12)
    }

    pub fn live_count(buf: &[u8; PAGE_SIZE]) -> u16 {
        read_u16(buf, 14)
    }

    /// Espacio libre contiguo disponible inmediatamente sin compactar.
    pub fn contiguous_free_space(buf: &[u8; PAGE_SIZE]) -> usize {
        usize::from(Self::free_end(buf)).saturating_sub(usize::from(Self::free_start(buf)))
    }

    /// Espacio libre total que quedaría disponible tras compactar registros muertos.
    pub fn reclaimable_free_space(buf: &[u8; PAGE_SIZE]) -> usize {
        let slot_count = Self::slot_count(buf);
        let live_payload_bytes: usize = (0..slot_count)
            .map(|slot_id| usize::from(read_slot(buf, slot_id).1))
            .sum();
        let header_and_slots = usize::from(Self::free_start(buf));
        PAGE_SIZE.saturating_sub(header_and_slots + live_payload_bytes)
    }

    /// Inserta un registro en la página.
    ///
    /// - Reutiliza ranuras borradas (*tombstones*) si existen.
    /// - Compacta automáticamente la página si hay espacio fragmentado recuperable.
    /// - Devuelve `Ok(Some(slot_id))` si cupo, o `Ok(None)` si la página está llena.
    pub fn insert(buf: &mut [u8; PAGE_SIZE], record: &[u8]) -> Result<Option<u16>> {
        validate_record_len(record.len())?;

        let reusable_slot = find_tombstone_slot(buf);
        let extra_slot_bytes = if reusable_slot.is_some() {
            0
        } else {
            SLOT_SIZE
        };
        let needed = record.len() + extra_slot_bytes;

        if Self::contiguous_free_space(buf) < needed {
            if Self::reclaimable_free_space(buf) < needed {
                return Ok(None);
            }
            Self::compact(buf);
        }

        let new_free_end = usize::from(Self::free_end(buf)) - record.len();
        buf[new_free_end..new_free_end + record.len()].copy_from_slice(record);
        write_u16(buf, 12, new_free_end as u16);

        let slot_id = match reusable_slot {
            Some(id) => id,
            None => {
                let id = Self::slot_count(buf);
                write_u16(buf, 8, id + 1);
                write_u16(buf, 10, Self::free_start(buf) + SLOT_SIZE as u16);
                id
            }
        };

        write_slot(buf, slot_id, new_free_end as u16, record.len() as u16);
        write_u16(buf, 14, Self::live_count(buf) + 1);

        Ok(Some(slot_id))
    }

    /// Lee los bytes de un registro por su `slot_id` sin copiar memoria.
    pub fn get(buf: &[u8; PAGE_SIZE], slot_id: u16) -> Result<Option<&[u8]>> {
        if slot_id >= Self::slot_count(buf) {
            return Ok(None);
        }
        if buf[0] != PAGE_TYPE_SLOTTED_DATA
            || usize::from(slot_id) >= (PAGE_SIZE - SLOTTED_HEADER_SIZE) / SLOT_SIZE
        {
            return Err(DbError::CorruptData(
                "ranura fuera del directorio de página".into(),
            ));
        }
        let (offset, length) = read_slot(buf, slot_id);
        if length == 0 {
            return Ok(None);
        }
        let start = usize::from(offset);
        let end = start + usize::from(length);
        if end > PAGE_SIZE || start < usize::from(Self::free_end(buf)) {
            return Err(DbError::CorruptData(format!(
                "ranura {slot_id} corrupta al leer ({start}..{end})"
            )));
        }
        Ok(Some(&buf[start..end]))
    }

    /// Actualiza un registro manteniendo el mismo `slot_id` si cabe en esta página.
    ///
    /// Devuelve `Ok(true)` si se actualizó en esta página, o `Ok(false)` si no hay
    /// espacio suficiente (en cuyo caso la página queda intacta para que el llamador
    /// reubique el registro en otra página).
    pub fn update(buf: &mut [u8; PAGE_SIZE], slot_id: u16, new_record: &[u8]) -> Result<bool> {
        validate_record_len(new_record.len())?;

        if slot_id >= Self::slot_count(buf) {
            return Err(DbError::CorruptData(format!(
                "intento de actualizar ranura inexistente {slot_id}"
            )));
        }
        let (old_offset, old_len) = read_slot(buf, slot_id);
        if old_len == 0 {
            return Err(DbError::CorruptData(format!(
                "intento de actualizar ranura borrada {slot_id}"
            )));
        }

        // Caso rápido: el nuevo registro cabe dentro del espacio actual (sin mover nada).
        if new_record.len() <= usize::from(old_len) {
            let start = usize::from(old_offset);
            buf[start..start + new_record.len()].copy_from_slice(new_record);
            write_slot(buf, slot_id, old_offset, new_record.len() as u16);
            return Ok(true);
        }

        // Caso 2: hay espacio contiguo libre en la página para colocar la versión más grande.
        if Self::contiguous_free_space(buf) >= new_record.len() {
            let new_free_end = usize::from(Self::free_end(buf)) - new_record.len();
            buf[new_free_end..new_free_end + new_record.len()].copy_from_slice(new_record);
            write_u16(buf, 12, new_free_end as u16);
            write_slot(buf, slot_id, new_free_end as u16, new_record.len() as u16);
            return Ok(true);
        }

        // Caso 3: si liberamos el registro anterior y compactamos, ¿cabe en la misma página?
        if Self::reclaimable_free_space(buf) + usize::from(old_len) >= new_record.len() {
            // Anulamos temporalmente el slot para que `compact()` no copie los bytes viejos.
            write_slot(buf, slot_id, 0, 0);
            Self::compact(buf);

            let new_free_end = usize::from(Self::free_end(buf)) - new_record.len();
            buf[new_free_end..new_free_end + new_record.len()].copy_from_slice(new_record);
            write_u16(buf, 12, new_free_end as u16);
            write_slot(buf, slot_id, new_free_end as u16, new_record.len() as u16);
            return Ok(true);
        }

        Ok(false)
    }

    /// Marca una ranura como borrada (*tombstone*) en tiempo O(1).
    /// Devuelve `true` si la ranura estaba activa.
    pub fn delete(buf: &mut [u8; PAGE_SIZE], slot_id: u16) -> bool {
        if slot_id >= Self::slot_count(buf) {
            return false;
        }
        let (_, length) = read_slot(buf, slot_id);
        if length == 0 {
            return false;
        }
        write_slot(buf, slot_id, 0, 0);
        write_u16(buf, 14, Self::live_count(buf) - 1);
        true
    }

    /// Desfragmenta la página reempaquetando todos los registros vivos al final
    /// del buffer, preservando intactos sus `slot_id`.
    pub fn compact(buf: &mut [u8; PAGE_SIZE]) {
        let mut compacted = [0u8; PAGE_SIZE];
        // Copiar cabecera y directorio de ranuras.
        let free_start = usize::from(Self::free_start(buf));
        compacted[..free_start].copy_from_slice(&buf[..free_start]);

        let slot_count = Self::slot_count(buf);
        let mut write_cursor = PAGE_SIZE;

        for slot_id in 0..slot_count {
            let (offset, length) = read_slot(buf, slot_id);
            if length == 0 {
                continue;
            }
            let len = usize::from(length);
            let old_start = usize::from(offset);
            write_cursor -= len;
            compacted[write_cursor..write_cursor + len]
                .copy_from_slice(&buf[old_start..old_start + len]);
            write_slot(&mut compacted, slot_id, write_cursor as u16, length);
        }

        write_u16(&mut compacted, 12, write_cursor as u16);
        buf.copy_from_slice(&compacted);
    }

    /// Devuelve todos los registros activos `(slot_id, &[u8])` presentes en la página.
    pub fn live_records(buf: &[u8; PAGE_SIZE]) -> Result<Vec<(u16, &[u8])>> {
        let slot_count = Self::slot_count(buf);
        let mut records = Vec::with_capacity(usize::from(Self::live_count(buf)));
        for slot_id in 0..slot_count {
            if let Some(slice) = Self::get(buf, slot_id)? {
                records.push((slot_id, slice));
            }
        }
        Ok(records)
    }
}

fn validate_record_len(len: usize) -> Result<()> {
    if len == 0 {
        return Err(DbError::CorruptData(
            "no se pueden almacenar registros vacíos de 0 bytes".into(),
        ));
    }
    if len > MAX_RECORD_SIZE {
        return Err(DbError::RecordTooLarge {
            size: len,
            max: MAX_RECORD_SIZE,
        });
    }
    Ok(())
}

fn find_tombstone_slot(buf: &[u8; PAGE_SIZE]) -> Option<u16> {
    let slot_count = SlottedPage::slot_count(buf);
    if slot_count == SlottedPage::live_count(buf) {
        return None;
    }
    (0..slot_count).find(|&slot_id| read_slot(buf, slot_id).1 == 0)
}

fn read_slot(buf: &[u8; PAGE_SIZE], slot_id: u16) -> (u16, u16) {
    let base = SLOTTED_HEADER_SIZE + usize::from(slot_id) * SLOT_SIZE;
    (read_u16(buf, base), read_u16(buf, base + 2))
}

fn write_slot(buf: &mut [u8; PAGE_SIZE], slot_id: u16, offset: u16, length: u16) {
    let base = SLOTTED_HEADER_SIZE + usize::from(slot_id) * SLOT_SIZE;
    write_u16(buf, base, offset);
    write_u16(buf, base + 2, length);
}

fn read_u16(buf: &[u8; PAGE_SIZE], offset: usize) -> u16 {
    u16::from_le_bytes([buf[offset], buf[offset + 1]])
}

fn write_u16(buf: &mut [u8; PAGE_SIZE], offset: usize, value: u16) {
    let bytes = value.to_le_bytes();
    buf[offset] = bytes[0];
    buf[offset + 1] = bytes[1];
}

fn read_u32(buf: &[u8; PAGE_SIZE], offset: usize) -> u32 {
    u32::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ])
}

fn write_u32(buf: &mut [u8; PAGE_SIZE], offset: usize, value: u32) {
    let bytes = value.to_le_bytes();
    buf[offset..offset + 4].copy_from_slice(&bytes);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_get_delete_and_reuse_slot() {
        let mut page = [0u8; PAGE_SIZE];
        SlottedPage::init(&mut page);
        SlottedPage::validate(&page).unwrap();

        let s0 = SlottedPage::insert(&mut page, b"primero").unwrap().unwrap();
        let s1 = SlottedPage::insert(&mut page, b"segundo").unwrap().unwrap();
        assert_eq!((s0, s1), (0, 1));
        assert_eq!(
            SlottedPage::get(&page, s0).unwrap(),
            Some(b"primero".as_slice())
        );
        assert_eq!(
            SlottedPage::get(&page, s1).unwrap(),
            Some(b"segundo".as_slice())
        );

        assert!(SlottedPage::delete(&mut page, s0));
        assert!(!SlottedPage::delete(&mut page, s0));
        assert_eq!(SlottedPage::get(&page, s0).unwrap(), None);
        assert_eq!(SlottedPage::live_count(&page), 1);

        // El siguiente insert reutiliza la ranura 0 en lugar de crecer slot_count.
        let reused = SlottedPage::insert(&mut page, b"reusado").unwrap().unwrap();
        assert_eq!(reused, s0);
        assert_eq!(SlottedPage::slot_count(&page), 2);
        assert_eq!(SlottedPage::live_count(&page), 2);
        assert_eq!(
            SlottedPage::get(&page, reused).unwrap(),
            Some(b"reusado".as_slice())
        );
        SlottedPage::validate(&page).unwrap();
    }

    #[test]
    fn compaction_reclaims_space_while_preserving_slot_ids() {
        let mut page = [0u8; PAGE_SIZE];
        SlottedPage::init(&mut page);

        let chunk = vec![b'A'; 1000];
        let s0 = SlottedPage::insert(&mut page, &chunk).unwrap().unwrap();
        let s1 = SlottedPage::insert(&mut page, b"sobreviviente")
            .unwrap()
            .unwrap();
        let s2 = SlottedPage::insert(&mut page, &chunk).unwrap().unwrap();
        let s3 = SlottedPage::insert(&mut page, &chunk).unwrap().unwrap();

        // Borramos los tres bloques grandes: queda espacio fragmentado, no contiguo.
        assert!(SlottedPage::delete(&mut page, s0));
        assert!(SlottedPage::delete(&mut page, s2));
        assert!(SlottedPage::delete(&mut page, s3));

        // Insertar un bloque de 2500 bytes debe disparar compactación automática y caber.
        let big = vec![b'Z'; 2500];
        let new_slot = SlottedPage::insert(&mut page, &big).unwrap().unwrap();
        assert_eq!(
            SlottedPage::get(&page, new_slot).unwrap(),
            Some(big.as_slice())
        );
        // El registro sobreviviente conserva exactamente su slot_id = 1.
        assert_eq!(
            SlottedPage::get(&page, s1).unwrap(),
            Some(b"sobreviviente".as_slice())
        );
        SlottedPage::validate(&page).unwrap();
    }

    #[test]
    fn updates_smaller_larger_and_reports_when_full() {
        let mut page = [0u8; PAGE_SIZE];
        SlottedPage::init(&mut page);

        let s0 = SlottedPage::insert(&mut page, &vec![b'x'; 2000])
            .unwrap()
            .unwrap();
        let s1 = SlottedPage::insert(&mut page, &vec![b'y'; 1500])
            .unwrap()
            .unwrap();

        // Actualizar por algo más corto (in-place).
        assert!(SlottedPage::update(&mut page, s0, b"corto").unwrap());
        assert_eq!(
            SlottedPage::get(&page, s0).unwrap(),
            Some(b"corto".as_slice())
        );

        // Ahora s1 puede crecer a 3000 bytes gracias a que la compactación reclama el espacio de s0.
        let grown = vec![b'G'; 3000];
        assert!(SlottedPage::update(&mut page, s1, &grown).unwrap());
        assert_eq!(SlottedPage::get(&page, s1).unwrap(), Some(grown.as_slice()));
        assert_eq!(
            SlottedPage::get(&page, s0).unwrap(),
            Some(b"corto".as_slice())
        );

        // Si intentamos crecer más allá del espacio real de la página, devuelve false sin corromper nada.
        let too_big_for_remaining = vec![b'Q'; 4070];
        assert!(!SlottedPage::update(&mut page, s0, &too_big_for_remaining).unwrap());
        assert_eq!(
            SlottedPage::get(&page, s0).unwrap(),
            Some(b"corto".as_slice())
        );
        SlottedPage::validate(&page).unwrap();
    }

    #[test]
    fn rejects_oversized_records() {
        let mut page = [0u8; PAGE_SIZE];
        SlottedPage::init(&mut page);
        let huge = vec![0u8; MAX_RECORD_SIZE + 1];
        assert!(matches!(
            SlottedPage::insert(&mut page, &huge),
            Err(DbError::RecordTooLarge { .. })
        ));
    }
}
