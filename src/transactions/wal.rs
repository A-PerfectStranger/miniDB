use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::error::{DbError, Result};
use crate::files::open_locked;
use crate::storage::{PAGE_SIZE, PageId};

/// Firma mágica de 8 bytes al inicio del archivo `.wal`.
pub const WAL_MAGIC: [u8; 8] = *b"MWAL0001";

/// Versión del formato binario del Write-Ahead Log.
pub const WAL_VERSION: u32 = 1;

/// Tamaño en bytes de la cabecera fija del archivo `.wal` (`magic` 8B + `version` 4B).
const WAL_HEADER_SIZE: usize = 12;

/// Tamaño en bytes del encabezado de cada registro WAL:
/// `record_type (1) + lsn (8) + tx_id (8) + payload_len (4) = 21 bytes`.
const RECORD_HEADER_SIZE: usize = 21;
const CHECKSUM_SIZE: usize = 4;

const REC_BEGIN: u8 = 1;
const REC_PAGE_IMAGE: u8 = 2;
const REC_COMMIT: u8 = 3;
const REC_ROLLBACK: u8 = 4;

/// Calcula la ruta del archivo `.wal` asociado a una base de datos (`foo.db` -> `foo.db.wal`).
pub fn wal_path_for(db_path: &Path) -> PathBuf {
    let mut os = OsString::from(db_path.as_os_str());
    os.push(".wal");
    PathBuf::from(os)
}

/// Tabla precalculada en tiempo de compilación para CRC32 estándar (IEEE 802.3, polinomio `0xEDB88320`).
const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut j = 0;
        while j < 8 {
            if c & 1 != 0 {
                c = 0xEDB8_8320 ^ (c >> 1);
            } else {
                c >>= 1;
            }
            j += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

/// Calcula el checksum **CRC32** de un bloque de bytes sin dependencias externas.
///
/// Cada registro WAL lleva su propio CRC32 al final para detectar escrituras
/// parciales (*torn writes*) o corrupción de bits tras un apagón inesperado.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        let idx = ((crc ^ u32::from(b)) & 0xFF) as usize;
        crc = (crc >> 8) ^ CRC32_TABLE[idx];
    }
    !crc
}

/// Resumen estructurado producido al ejecutar recuperación tras fallos (*Crash Recovery*).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    /// Cantidad de transacciones confirmadas (`COMMIT`) reaplicadas (*REDO*) al `.db`.
    pub committed_txs: usize,
    /// Total de imágenes de página reaplicadas al archivo `.db`.
    pub replayed_pages: usize,
    /// Transacciones incompletas (sin `COMMIT`) descartadas de forma segura.
    pub discarded_uncommitted_txs: usize,
    /// `true` si se detectó y descartó una cola truncada o corrupta al final del WAL.
    pub truncated_tail: bool,
}

/// Gestor del **Write-Ahead Log (WAL)** de `miniDB`.
///
/// Regla fundamental de durabilidad:
/// 1. Antes de sobrescribir páginas en el archivo `.db`, escribimos las imágenes
///    completas de todas las páginas modificadas + el registro `COMMIT` de forma
///    secuencial en el `.wal` y forzamos `sync_data()`.
/// 2. Una vez confirmado en `.wal`, aplicamos las páginas al `.db`, sincronizamos
///    el `.db` y hacemos `checkpoint()` (truncando el `.wal`).
/// 3. Si ocurre un fallo entre (1) y (2), [`Wal::recover_into_db_file`] reaplica
///    automáticamente las transacciones confirmadas al volver a abrir la base.
#[derive(Debug)]
pub struct Wal {
    file: crate::files::LockedFile,
    next_lsn: u64,
    next_tx_id: u64,
    fail_next_write_after_batches: Option<usize>,
}

impl Wal {
    /// Abre o inicializa un archivo `.wal` en `path`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let mut file = open_locked(path.as_ref())?;
        let len = file.metadata()?.len();
        if len == 0 {
            write_wal_header(&mut file)?;
            file.sync_data()?;
        } else {
            validate_wal_header(&mut file)?;
            file.seek(SeekFrom::End(0))?;
        }

        Ok(Self {
            file,
            next_lsn: 1,
            next_tx_id: 1,
            fail_next_write_after_batches: None,
        })
    }

    /// Inyecta un error de E/S en la siguiente llamada a `log_pages` tras escribir
    /// `after_batches` lotes completos de 16 páginas (para pruebas de fallo en `COMMIT`).
    #[doc(hidden)]
    pub fn fail_next_write_after_batches_for_test(&mut self, after_batches: usize) {
        self.fail_next_write_after_batches = Some(after_batches);
    }

    /// Registra una transacción completa (`BEGIN`, todas las `PageImage`, y `COMMIT`)
    /// de manera secuencial y duradera (`sync_data()`).
    pub fn log_committed_transaction(
        &mut self,
        pages: &[(PageId, &[u8; PAGE_SIZE])],
    ) -> Result<u64> {
        self.log_pages(pages, true)
    }

    /// Registra un BEGIN sin COMMIT para simular un fallo a mitad de transacción.
    pub fn log_uncommitted_pages(&mut self, pages: &[(PageId, &[u8; PAGE_SIZE])]) -> Result<u64> {
        self.log_pages(pages, false)
    }

    fn log_pages(&mut self, pages: &[(PageId, &[u8; PAGE_SIZE])], commit: bool) -> Result<u64> {
        let tx_id = self.next_tx_id;
        self.next_tx_id += 1;

        let start_len = self.file.metadata()?.len();
        self.file.seek(SeekFrom::Start(start_len))?;
        let fail_after = self.fail_next_write_after_batches.take();

        let write_result: Result<()> = (|| {
            // Escribir en lotes acotados sin duplicar toda la transacción en memoria.
            const BATCH: usize = 16;
            let mut buffer = Vec::with_capacity(
                (RECORD_HEADER_SIZE + CHECKSUM_SIZE) * 2
                    + pages.len().min(BATCH) * (RECORD_HEADER_SIZE + 4 + PAGE_SIZE + CHECKSUM_SIZE),
            );
            let mut batches_written = 0usize;
            encode_record(&mut buffer, REC_BEGIN, self.alloc_lsn(), tx_id, &[]);
            let mut payload = [0u8; 4 + PAGE_SIZE];
            for (i, &(page_id, data)) in pages.iter().enumerate() {
                if i > 0 && i.is_multiple_of(BATCH) {
                    if fail_after == Some(batches_written) {
                        return Err(DbError::Io(std::io::Error::other(
                            "fallo simulado de E/S durante escritura WAL",
                        )));
                    }
                    self.file.write_all(&buffer)?;
                    buffer.clear();
                    batches_written += 1;
                }
                payload[..4].copy_from_slice(&page_id.to_le_bytes());
                payload[4..].copy_from_slice(data);
                encode_record(
                    &mut buffer,
                    REC_PAGE_IMAGE,
                    self.alloc_lsn(),
                    tx_id,
                    &payload,
                );
            }
            if commit {
                encode_record(&mut buffer, REC_COMMIT, self.alloc_lsn(), tx_id, &[]);
            }
            if fail_after.is_some_and(|n| batches_written >= n) {
                return Err(DbError::Io(std::io::Error::other(
                    "fallo simulado de E/S durante escritura WAL",
                )));
            }
            self.file.write_all(&buffer)?;
            self.file.sync_data()?;
            Ok(())
        })();

        if let Err(err) = write_result {
            // Revertir cualquier lote escrito parcialmente para no dejar una cola corrupta en `.wal`.
            let _ = self.file.set_len(start_len);
            let _ = self.file.seek(SeekFrom::Start(start_len));
            let _ = self.file.sync_data();
            return Err(err);
        }
        Ok(tx_id)
    }

    /// Trunca el archivo `.wal` de vuelta a su cabecera limpia una vez que el `.db` ya fue sincronizado.
    pub fn checkpoint(&mut self) -> Result<()> {
        self.file.set_len(WAL_HEADER_SIZE as u64)?;
        self.file.seek(SeekFrom::Start(WAL_HEADER_SIZE as u64))?;
        self.file.sync_data()?;
        Ok(())
    }

    /// Ejecuta la fase de recuperación (*REDO*) al abrir una base de datos:
    ///
    /// - Lee y valida el CRC32 de todos los registros en `wal_path`.
    /// - Ignora de forma segura cualquier cola truncada o corrupta (*torn write*).
    /// - Reaplica al archivo `db_path` únicamente las transacciones con registro `COMMIT` válido.
    /// - Descarta transacciones sin `COMMIT` o con `ROLLBACK`.
    /// - Finalmente limpia el archivo `.wal` (*checkpoint*).
    pub fn recover_into_db_file(db_path: &Path, wal_path: &Path) -> Result<RecoveryReport> {
        if !wal_path.try_exists()? {
            return Ok(RecoveryReport::default());
        }
        let mut db_file = open_locked(db_path)?;
        let (_, report) = Self::open_and_recover(&mut db_file, wal_path)?;
        Ok(report)
    }

    pub(crate) fn open_and_recover(
        db_file: &mut File,
        wal_path: &Path,
    ) -> Result<(Self, RecoveryReport)> {
        let mut file = open_locked(wal_path)?;
        let len = file.metadata()?.len();
        let mut report = RecoveryReport::default();
        if len < WAL_HEADER_SIZE as u64 {
            if len != 0 {
                let mut prefix = [0u8; WAL_HEADER_SIZE];
                let prefix = &mut prefix[..len as usize];
                file.read_exact(prefix)?;
                if !wal_header().starts_with(prefix) {
                    return Err(DbError::CorruptData("prefijo WAL inválido".into()));
                }
                report.truncated_tail = true;
            }
            write_wal_header(&mut file)?;
            file.sync_data()?;
        } else {
            validate_wal_header(&mut file)?;
            if len > WAL_HEADER_SIZE as u64 {
                report = replay(db_file, &mut file)?;
                file.set_len(WAL_HEADER_SIZE as u64)?;
                file.seek(SeekFrom::Start(WAL_HEADER_SIZE as u64))?;
                file.sync_data()?;
            }
        }
        Ok((
            Self {
                file,
                next_lsn: 1,
                next_tx_id: 1,
                fail_next_write_after_batches: None,
            },
            report,
        ))
    }

    fn alloc_lsn(&mut self) -> u64 {
        let lsn = self.next_lsn;
        self.next_lsn += 1;
        lsn
    }
}

fn wal_header() -> [u8; WAL_HEADER_SIZE] {
    let mut header = [0u8; WAL_HEADER_SIZE];
    header[0..8].copy_from_slice(&WAL_MAGIC);
    header[8..12].copy_from_slice(&WAL_VERSION.to_le_bytes());
    header
}

fn write_wal_header(file: &mut File) -> Result<()> {
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&wal_header())?;
    Ok(())
}

fn validate_wal_header(file: &mut File) -> Result<()> {
    file.seek(SeekFrom::Start(0))?;
    let mut header = [0u8; WAL_HEADER_SIZE];
    file.read_exact(&mut header)?;
    if header[0..8] != WAL_MAGIC {
        return Err(DbError::CorruptData(
            "cabecera mágica inválida en archivo WAL".into(),
        ));
    }
    let version = u32::from_le_bytes(header[8..12].try_into().unwrap());
    if version != WAL_VERSION {
        return Err(DbError::CorruptData(format!(
            "versión de WAL no soportada: {version} (esperada: {WAL_VERSION})"
        )));
    }
    Ok(())
}

fn encode_record(out: &mut Vec<u8>, rec_type: u8, lsn: u64, tx_id: u64, payload: &[u8]) {
    let start = out.len();
    out.push(rec_type);
    out.extend_from_slice(&lsn.to_le_bytes());
    out.extend_from_slice(&tx_id.to_le_bytes());
    let payload_len = u32::try_from(payload.len()).expect("payload WAL excede u32::MAX");
    out.extend_from_slice(&payload_len.to_le_bytes());
    out.extend_from_slice(payload);
    let checksum = crc32(&out[start..]);
    out.extend_from_slice(&checksum.to_le_bytes());
}

fn replay(db: &mut File, file: &mut File) -> Result<RecoveryReport> {
    type Images = Vec<(PageId, Box<[u8; PAGE_SIZE]>)>;
    let mut pending: HashMap<u64, Images> = HashMap::new();
    let mut report = RecoveryReport::default();
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut record = [0u8; RECORD_HEADER_SIZE + 4 + PAGE_SIZE + CHECKSUM_SIZE];
    let mut remaining = reader
        .get_ref()
        .metadata()?
        .len()
        .saturating_sub(WAL_HEADER_SIZE as u64);
    while remaining > 0 {
        if remaining < (RECORD_HEADER_SIZE + CHECKSUM_SIZE) as u64 {
            report.truncated_tail = true;
            break;
        }
        reader.read_exact(&mut record[..RECORD_HEADER_SIZE])?;
        let tx_id = u64::from_le_bytes(record[9..17].try_into().unwrap());
        let size = u32::from_le_bytes(record[17..21].try_into().unwrap()) as usize;
        let valid = match record[0] {
            REC_BEGIN | REC_COMMIT | REC_ROLLBACK => size == 0,
            REC_PAGE_IMAGE => size == 4 + PAGE_SIZE,
            _ => false,
        };
        if !valid || remaining < (RECORD_HEADER_SIZE + size + CHECKSUM_SIZE) as u64 {
            report.truncated_tail = true;
            break;
        }
        let end = RECORD_HEADER_SIZE + size;
        let total = end + CHECKSUM_SIZE;
        reader.read_exact(&mut record[RECORD_HEADER_SIZE..total])?;
        if crc32(&record[..end]) != u32::from_le_bytes(record[end..total].try_into().unwrap()) {
            report.truncated_tail = true;
            break;
        }
        remaining -= total as u64;

        let invalid_tx =
            || DbError::CorruptData(format!("secuencia WAL inválida para transacción {tx_id}"));
        match record[0] {
            REC_BEGIN => {
                if pending.insert(tx_id, Vec::new()).is_some() {
                    return Err(invalid_tx());
                }
            }
            REC_PAGE_IMAGE => {
                let pages = pending.get_mut(&tx_id).ok_or_else(invalid_tx)?;
                let payload = &record[RECORD_HEADER_SIZE..end];
                let id = u32::from_le_bytes(payload[..4].try_into().unwrap());
                let mut data = Box::new([0; PAGE_SIZE]);
                data.copy_from_slice(&payload[4..]);
                pages.push((id, data));
            }
            REC_COMMIT => {
                let pages = pending.remove(&tx_id).ok_or_else(invalid_tx)?;
                // Una ampliación nunca debe dejar huecos sin imágenes de página.
                let existing = db.metadata()?.len() / PAGE_SIZE as u64;
                let added: HashSet<_> = pages
                    .iter()
                    .map(|(id, _)| u64::from(*id))
                    .filter(|&id| id >= existing)
                    .collect();
                if added.iter().any(|&id| id >= existing + added.len() as u64) {
                    return Err(DbError::CorruptData(
                        "extensión de páginas WAL no contigua".into(),
                    ));
                }
                for (id, data) in pages {
                    db.seek(SeekFrom::Start(u64::from(id) * PAGE_SIZE as u64))?;
                    db.write_all(data.as_ref())?;
                    report.replayed_pages += 1;
                }
                report.committed_txs += 1;
            }
            REC_ROLLBACK => {
                pending.remove(&tx_id).ok_or_else(invalid_tx)?;
            }
            _ => unreachable!(),
        }
    }
    if report.committed_txs != 0 {
        db.sync_data()?;
    }
    report.discarded_uncommitted_txs = pending.len();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_pair(label: &str) -> (PathBuf, PathBuf) {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let db =
            std::env::temp_dir().join(format!("minidb_wal_{label}_{}_{id}.db", std::process::id()));
        let wal = wal_path_for(&db);
        let _ = fs::remove_file(&db);
        let _ = fs::remove_file(&wal);
        (db, wal)
    }

    #[test]
    fn crc32_matches_standard_ieee_test_vector() {
        // Vector estándar ISO/IEEE 802.3: CRC32("123456789") == 0xCBF43926
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn recovers_committed_tx_discards_uncommitted_and_ignores_torn_tail() {
        let (db_path, wal_path) = temp_pair("recovery");

        let mut page0 = [0u8; PAGE_SIZE];
        page0[0..8].copy_from_slice(b"MINIDB01");
        let mut page1 = [0u8; PAGE_SIZE];
        page1[0..4].copy_from_slice(b"GOOD");

        let mut uncommitted_page1 = [0u8; PAGE_SIZE];
        uncommitted_page1[0..4].copy_from_slice(b"EVIL");

        {
            let mut wal = Wal::open(&wal_path).unwrap();
            wal.log_committed_transaction(&[(0, &page0), (1, &page1)])
                .unwrap();
            wal.log_uncommitted_pages(&[(1, &uncommitted_page1)])
                .unwrap();
        }

        // Inyectar basura truncada al final del WAL simulando apagón a mitad de escritura
        {
            let mut f = OpenOptions::new().append(true).open(&wal_path).unwrap();
            f.write_all(&[REC_COMMIT, 0x99, 0x88, 0x77, 0x66]).unwrap();
        }

        let report = Wal::recover_into_db_file(&db_path, &wal_path).unwrap();
        assert_eq!(report.committed_txs, 1);
        assert_eq!(report.replayed_pages, 2);
        assert_eq!(report.discarded_uncommitted_txs, 1);
        assert!(report.truncated_tail);

        // El archivo .db debe contener exactamente las páginas de la transacción confirmada
        let db_bytes = fs::read(&db_path).unwrap();
        assert_eq!(db_bytes.len(), 2 * PAGE_SIZE);
        assert_eq!(&db_bytes[0..8], b"MINIDB01");
        assert_eq!(&db_bytes[PAGE_SIZE..PAGE_SIZE + 4], b"GOOD");

        // Y el archivo .wal debe haber quedado limpio tras el checkpoint
        assert_eq!(
            fs::metadata(&wal_path).unwrap().len(),
            WAL_HEADER_SIZE as u64
        );

        let _ = fs::remove_file(&db_path);
        let _ = fs::remove_file(&wal_path);
    }
}
