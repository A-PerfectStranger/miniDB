use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::error::{DbError, Result};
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

/// Registro físico almacenado secuencialmente en el Write-Ahead Log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WalRecord {
    Begin {
        lsn: u64,
        tx_id: u64,
    },
    PageImage {
        lsn: u64,
        tx_id: u64,
        page_id: PageId,
        data: Box<[u8; PAGE_SIZE]>,
    },
    Commit {
        lsn: u64,
        tx_id: u64,
    },
    Rollback {
        lsn: u64,
        tx_id: u64,
    },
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
    file: File,
    next_lsn: u64,
    next_tx_id: u64,
}

impl Wal {
    /// Abre o inicializa un archivo `.wal` en `path`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;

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
        })
    }

    /// Registra una transacción completa (`BEGIN`, todas las `PageImage`, y `COMMIT`)
    /// de manera secuencial y duradera (`sync_data()`).
    pub fn log_committed_transaction(
        &mut self,
        pages: &[(PageId, &[u8; PAGE_SIZE])],
    ) -> Result<u64> {
        let tx_id = self.next_tx_id;
        self.next_tx_id += 1;

        let mut buffer = Vec::with_capacity(
            (RECORD_HEADER_SIZE + CHECKSUM_SIZE) * 2
                + pages.len() * (RECORD_HEADER_SIZE + 4 + PAGE_SIZE + CHECKSUM_SIZE),
        );

        let begin_lsn = self.alloc_lsn();
        encode_record(&mut buffer, REC_BEGIN, begin_lsn, tx_id, &[]);

        for &(page_id, data) in pages {
            let lsn = self.alloc_lsn();
            let mut payload = Vec::with_capacity(4 + PAGE_SIZE);
            payload.extend_from_slice(&page_id.to_le_bytes());
            payload.extend_from_slice(data);
            encode_record(&mut buffer, REC_PAGE_IMAGE, lsn, tx_id, &payload);
        }

        let commit_lsn = self.alloc_lsn();
        encode_record(&mut buffer, REC_COMMIT, commit_lsn, tx_id, &[]);

        self.file.write_all(&buffer)?;
        self.file.sync_data()?;
        Ok(tx_id)
    }

    /// Registra un `BEGIN` + páginas sin `COMMIT` (útil para simular fallos a mitad de transacción en tests).
    pub fn log_uncommitted_pages(&mut self, pages: &[(PageId, &[u8; PAGE_SIZE])]) -> Result<u64> {
        let tx_id = self.next_tx_id;
        self.next_tx_id += 1;

        let mut buffer = Vec::new();
        let begin_lsn = self.alloc_lsn();
        encode_record(&mut buffer, REC_BEGIN, begin_lsn, tx_id, &[]);

        for &(page_id, data) in pages {
            let lsn = self.alloc_lsn();
            let mut payload = Vec::with_capacity(4 + PAGE_SIZE);
            payload.extend_from_slice(&page_id.to_le_bytes());
            payload.extend_from_slice(data);
            encode_record(&mut buffer, REC_PAGE_IMAGE, lsn, tx_id, &payload);
        }

        self.file.write_all(&buffer)?;
        self.file.sync_data()?;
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
        if !wal_path.exists() {
            return Ok(RecoveryReport::default());
        }

        let mut wal_file = OpenOptions::new().read(true).write(true).open(wal_path)?;
        let len = wal_file.metadata()?.len() as usize;
        if len == 0 {
            write_wal_header(&mut wal_file)?;
            wal_file.sync_data()?;
            return Ok(RecoveryReport::default());
        }
        if len < WAL_HEADER_SIZE {
            // Cabecera truncada en un archivo WAL recién creado antes de cualquier commit.
            write_wal_header(&mut wal_file)?;
            wal_file.set_len(WAL_HEADER_SIZE as u64)?;
            wal_file.sync_data()?;
            return Ok(RecoveryReport {
                truncated_tail: true,
                ..RecoveryReport::default()
            });
        }

        validate_wal_header(&mut wal_file)?;
        if len == WAL_HEADER_SIZE {
            return Ok(RecoveryReport::default());
        }

        let mut raw = Vec::with_capacity(len - WAL_HEADER_SIZE);
        wal_file.read_to_end(&mut raw)?;

        let (records, truncated_tail) = decode_wal_records(&raw);

        type PageImageEntry = (PageId, Box<[u8; PAGE_SIZE]>);
        let mut pending_pages: HashMap<u64, Vec<PageImageEntry>> = HashMap::new();
        let mut active_txs: HashSet<u64> = HashSet::new();
        let mut committed_order: Vec<u64> = Vec::new();
        let mut committed_set: HashSet<u64> = HashSet::new();

        for rec in records {
            match rec {
                WalRecord::Begin { tx_id, .. } => {
                    active_txs.insert(tx_id);
                    pending_pages.entry(tx_id).or_default();
                }
                WalRecord::PageImage {
                    tx_id,
                    page_id,
                    data,
                    ..
                } => {
                    active_txs.insert(tx_id);
                    pending_pages
                        .entry(tx_id)
                        .or_default()
                        .push((page_id, data));
                }
                WalRecord::Commit { tx_id, .. } => {
                    active_txs.remove(&tx_id);
                    if committed_set.insert(tx_id) {
                        committed_order.push(tx_id);
                    }
                }
                WalRecord::Rollback { tx_id, .. } => {
                    active_txs.remove(&tx_id);
                    pending_pages.remove(&tx_id);
                }
            }
        }

        let discarded_uncommitted_txs = active_txs.len();
        let mut replayed_pages = 0usize;

        if !committed_order.is_empty() {
            let mut db_file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(db_path)?;

            for &tx_id in &committed_order {
                if let Some(images) = pending_pages.remove(&tx_id) {
                    for (page_id, data) in images {
                        let offset = u64::from(page_id) * PAGE_SIZE as u64;
                        db_file.seek(SeekFrom::Start(offset))?;
                        db_file.write_all(data.as_ref())?;
                        replayed_pages += 1;
                    }
                }
            }
            db_file.sync_data()?;
        }

        // Checkpoint del WAL tras completar la recuperación.
        wal_file.set_len(WAL_HEADER_SIZE as u64)?;
        wal_file.sync_data()?;

        Ok(RecoveryReport {
            committed_txs: committed_order.len(),
            replayed_pages,
            discarded_uncommitted_txs,
            truncated_tail,
        })
    }

    fn alloc_lsn(&mut self) -> u64 {
        let lsn = self.next_lsn;
        self.next_lsn += 1;
        lsn
    }
}

fn write_wal_header(file: &mut File) -> Result<()> {
    file.seek(SeekFrom::Start(0))?;
    let mut header = [0u8; WAL_HEADER_SIZE];
    header[0..8].copy_from_slice(&WAL_MAGIC);
    header[8..12].copy_from_slice(&WAL_VERSION.to_le_bytes());
    file.write_all(&header)?;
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

fn decode_wal_records(raw: &[u8]) -> (Vec<WalRecord>, bool) {
    let mut records = Vec::new();
    let mut pos = 0;

    while pos < raw.len() {
        if raw.len() - pos < RECORD_HEADER_SIZE + CHECKSUM_SIZE {
            return (records, true);
        }

        let rec_type = raw[pos];
        let lsn = u64::from_le_bytes(raw[pos + 1..pos + 9].try_into().unwrap());
        let tx_id = u64::from_le_bytes(raw[pos + 9..pos + 17].try_into().unwrap());
        let payload_len = u32::from_le_bytes(raw[pos + 17..pos + 21].try_into().unwrap()) as usize;

        let total_len = match RECORD_HEADER_SIZE
            .checked_add(payload_len)
            .and_then(|v| v.checked_add(CHECKSUM_SIZE))
        {
            Some(v) => v,
            None => return (records, true),
        };

        if raw.len() - pos < total_len {
            return (records, true);
        }

        let body_end = pos + RECORD_HEADER_SIZE + payload_len;
        let expected_crc = u32::from_le_bytes(raw[body_end..body_end + 4].try_into().unwrap());
        let actual_crc = crc32(&raw[pos..body_end]);
        if actual_crc != expected_crc {
            return (records, true);
        }

        let payload = &raw[pos + RECORD_HEADER_SIZE..body_end];
        let parsed = match rec_type {
            REC_BEGIN if payload.is_empty() => WalRecord::Begin { lsn, tx_id },
            REC_COMMIT if payload.is_empty() => WalRecord::Commit { lsn, tx_id },
            REC_ROLLBACK if payload.is_empty() => WalRecord::Rollback { lsn, tx_id },
            REC_PAGE_IMAGE if payload.len() == 4 + PAGE_SIZE => {
                let page_id = u32::from_le_bytes(payload[0..4].try_into().unwrap());
                let mut data = Box::new([0u8; PAGE_SIZE]);
                data.copy_from_slice(&payload[4..4 + PAGE_SIZE]);
                WalRecord::PageImage {
                    lsn,
                    tx_id,
                    page_id,
                    data,
                }
            }
            _ => return (records, true),
        };

        records.push(parsed);
        pos += total_len;
    }

    (records, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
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
