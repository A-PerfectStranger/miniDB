use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::error::{DbError, Result};
use crate::transactions::{RecoveryReport, Wal, wal_path_for};

/// Tamaño fijo de cada página en disco y en memoria: 4 KiB (4096 bytes).
///
/// Coincide con el tamaño de página estándar del sistema operativo y los
/// bloques de SSD/NVMe modernos, minimizando lecturas parciales.
pub const PAGE_SIZE: usize = 4096;

/// Capacidad por defecto de la caché LRU de páginas (64 páginas = 256 KiB).
pub const DEFAULT_CACHE_CAPACITY: usize = 64;

/// Identificador lógico de una página dentro del archivo `.db`.
/// La página `0` siempre está reservada para la cabecera ([`DbHeader`]).
pub type PageId = u32;

/// Firma mágica de 8 bytes al inicio del archivo para identificar archivos `miniDB`.
pub const MAGIC: [u8; 8] = *b"MINIDB01";

/// Versión actual del formato binario en disco.
pub const FORMAT_VERSION: u32 = 1;

/// Estadísticas observables del Buffer Pool LRU (útiles para pruebas y benchmarks).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// Lecturas satisfechas directamente desde RAM sin ir al backend.
    pub hits: u64,
    /// Lecturas que obligaron a cargar la página desde disco (o almacenamiento respaldo).
    pub misses: u64,
    /// Páginas desalojadas de la caché al alcanzar `cache_capacity`.
    pub evictions: u64,
    /// Páginas sucias que debieron escribirse al backend antes de desalojarse.
    pub dirty_evictions: u64,
}

/// Metadatos globales de la base de datos almacenados en la página 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DbHeader {
    pub version: u32,
    pub page_size: u32,
    pub page_count: u32,
    pub first_data_page: PageId,
    pub catalog_page: PageId,
    pub free_list_head: PageId,
}

impl DbHeader {
    /// Crea la cabecera inicial de una base de datos vacía (solo página 0).
    pub fn new() -> Self {
        Self {
            version: FORMAT_VERSION,
            page_size: PAGE_SIZE as u32,
            page_count: 1,
            first_data_page: 0,
            catalog_page: 0,
            free_list_head: 0,
        }
    }

    /// Serializa la cabecera al principio de una página de 4 KiB en formato Little-Endian.
    pub fn write_to_page(&self, buf: &mut [u8; PAGE_SIZE]) {
        buf[0..8].copy_from_slice(&MAGIC);
        buf[8..12].copy_from_slice(&self.version.to_le_bytes());
        buf[12..16].copy_from_slice(&self.page_size.to_le_bytes());
        buf[16..20].copy_from_slice(&self.page_count.to_le_bytes());
        buf[20..24].copy_from_slice(&self.first_data_page.to_le_bytes());
        buf[24..28].copy_from_slice(&self.catalog_page.to_le_bytes());
        buf[28..32].copy_from_slice(&self.free_list_head.to_le_bytes());
    }

    /// Lee y valida la cabecera desde los bytes de la página 0.
    pub fn read_from_page(buf: &[u8; PAGE_SIZE]) -> Result<Self> {
        if buf[0..8] != MAGIC {
            return Err(DbError::CorruptData(
                "cabecera mágica inválida: el archivo no es una base de datos miniDB".into(),
            ));
        }

        let version = u32::from_le_bytes(buf[8..12].try_into().unwrap());
        if version != FORMAT_VERSION {
            return Err(DbError::CorruptData(format!(
                "versión de formato no soportada: {version} (esperada: {FORMAT_VERSION})"
            )));
        }

        let page_size = u32::from_le_bytes(buf[12..16].try_into().unwrap());
        if page_size as usize != PAGE_SIZE {
            return Err(DbError::CorruptData(format!(
                "tamaño de página incompatible: {page_size} (esperado: {PAGE_SIZE})"
            )));
        }

        let page_count = u32::from_le_bytes(buf[16..20].try_into().unwrap());
        if page_count == 0 {
            return Err(DbError::CorruptData(
                "page_count inválido: debe ser al menos 1".into(),
            ));
        }

        let first_data_page = u32::from_le_bytes(buf[20..24].try_into().unwrap());
        let catalog_page = u32::from_le_bytes(buf[24..28].try_into().unwrap());
        let free_list_head = u32::from_le_bytes(buf[28..32].try_into().unwrap());

        if first_data_page >= page_count && first_data_page != 0 {
            return Err(DbError::CorruptData(format!(
                "first_data_page ({first_data_page}) fuera de rango (page_count={page_count})"
            )));
        }
        if catalog_page >= page_count && catalog_page != 0 {
            return Err(DbError::CorruptData(format!(
                "catalog_page ({catalog_page}) fuera de rango (page_count={page_count})"
            )));
        }
        if free_list_head >= page_count && free_list_head != 0 {
            return Err(DbError::CorruptData(format!(
                "free_list_head ({free_list_head}) fuera de rango (page_count={page_count})"
            )));
        }

        Ok(Self {
            version,
            page_size,
            page_count,
            first_data_page,
            catalog_page,
            free_list_head,
        })
    }
}

impl Default for DbHeader {
    fn default() -> Self {
        Self::new()
    }
}

/// Representación en memoria de una página de 4 KiB alojada en el heap.
#[derive(Debug, Clone)]
pub struct Page {
    id: PageId,
    data: Box<[u8; PAGE_SIZE]>,
}

impl Page {
    /// Crea una página inicializada con ceros en el heap.
    pub fn zeroed(id: PageId) -> Self {
        Self {
            id,
            data: Box::new([0u8; PAGE_SIZE]),
        }
    }

    pub fn id(&self) -> PageId {
        self.id
    }

    pub fn data(&self) -> &[u8; PAGE_SIZE] {
        &self.data
    }

    pub fn data_mut(&mut self) -> &mut [u8; PAGE_SIZE] {
        &mut self.data
    }
}

#[derive(Debug)]
struct CachedPage {
    page: Page,
    dirty: bool,
    /// Marca lógica del último acceso para la política de reemplazo LRU.
    last_used: u64,
}

#[derive(Debug)]
enum PagerBackend {
    File {
        wal: Wal,
        file: crate::files::LockedFile,
    },
    /// Modo `:memory:` con almacenamiento respaldo por página.
    Memory(Vec<Box<[u8; PAGE_SIZE]>>),
}

/// Gestor de páginas de 4 KiB con **Buffer Pool LRU**, **WAL** y transacciones **NO-STEAL**.
///
/// - Fuera de una transacción explícita, cada `flush_all()` registra las páginas
///   modificadas en el WAL (`sync_data`), las aplica al `.db` (`sync_data`) y hace `checkpoint()`.
/// - Dentro de una transacción (`BEGIN`), las páginas sucias se retienen en RAM
///   (*NO-STEAL*) y `flush_all()` difiere la escritura hasta `COMMIT`, permitiendo
///   `ROLLBACK` atómico al instante y commits de múltiples operaciones en una sola entrada WAL.
#[derive(Debug)]
pub struct Pager {
    backend: PagerBackend,
    header: DbHeader,
    pages: HashMap<PageId, CachedPage>,
    cache_capacity: usize,
    access_clock: u64,
    stats: CacheStats,
    in_transaction: bool,
    last_recovery: RecoveryReport,
}

impl Pager {
    /// Crea un `Pager` en memoria con la capacidad LRU por defecto.
    pub fn in_memory() -> Self {
        Self::in_memory_with_capacity(DEFAULT_CACHE_CAPACITY)
    }

    /// Crea un `Pager` en memoria con una capacidad LRU explícita (mínimo 2 páginas).
    pub fn in_memory_with_capacity(capacity: usize) -> Self {
        let cache_capacity = capacity.max(2);
        let header = DbHeader::new();
        let mut page0 = Page::zeroed(0);
        header.write_to_page(page0.data_mut());
        let backing = vec![page0.data.clone()];

        let mut pages = HashMap::with_capacity(cache_capacity);
        pages.insert(
            0,
            CachedPage {
                page: page0,
                dirty: false,
                last_used: 1,
            },
        );
        Self {
            backend: PagerBackend::Memory(backing),
            header,
            pages,
            cache_capacity,
            access_clock: 1,
            stats: CacheStats::default(),
            in_transaction: false,
            last_recovery: RecoveryReport::default(),
        }
    }

    /// Abre un archivo `.db` existente o crea uno nuevo con capacidad LRU por defecto.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_capacity(path, DEFAULT_CACHE_CAPACITY)
    }

    /// Abre un archivo `.db`, ejecuta primero recuperación WAL si había transacciones
    /// pendientes tras un fallo y configura el Buffer Pool LRU con `capacity`.
    pub fn open_with_capacity(path: impl AsRef<Path>, capacity: usize) -> Result<Self> {
        let db_path = path.as_ref();
        let wal_path = wal_path_for(db_path);

        let mut file = crate::files::open_locked(db_path)?;
        let (wal, last_recovery) = Wal::open_and_recover(&mut file, &wal_path)?;
        let cache_capacity = capacity.max(2);

        let file_len = file.metadata()?.len();
        let mut pages = HashMap::with_capacity(cache_capacity);

        let header = if file_len == 0 {
            let header = DbHeader::new();
            let mut page0 = Page::zeroed(0);
            header.write_to_page(page0.data_mut());
            write_raw_page(&mut file, 0, page0.data())?;
            file.sync_data()?;
            pages.insert(
                0,
                CachedPage {
                    page: page0,
                    dirty: false,
                    last_used: 1,
                },
            );
            header
        } else {
            if !file_len.is_multiple_of(PAGE_SIZE as u64) {
                return Err(DbError::CorruptData(format!(
                    "el tamaño del archivo ({file_len} bytes) no es múltiplo de {PAGE_SIZE}"
                )));
            }

            let actual_pages = file_len / PAGE_SIZE as u64;
            let page0 = read_raw_page(&mut file, 0)?;
            let header = DbHeader::read_from_page(page0.data())?;

            if u64::from(header.page_count) != actual_pages {
                return Err(DbError::CorruptData(format!(
                    "page_count en cabecera ({}) no coincide con las páginas reales en disco ({actual_pages})",
                    header.page_count
                )));
            }

            pages.insert(
                0,
                CachedPage {
                    page: page0,
                    dirty: false,
                    last_used: 1,
                },
            );
            header
        };

        Ok(Self {
            backend: PagerBackend::File { file, wal },
            header,
            pages,
            cache_capacity,
            access_clock: 1,
            stats: CacheStats::default(),
            in_transaction: false,
            last_recovery,
        })
    }

    pub fn header(&self) -> DbHeader {
        self.header
    }

    pub fn page_count(&self) -> u32 {
        self.header.page_count
    }

    pub fn cache_capacity(&self) -> usize {
        self.cache_capacity
    }

    pub fn cached_page_count(&self) -> usize {
        self.pages.len()
    }

    pub fn dirty_page_count(&self) -> usize {
        self.pages.values().filter(|entry| entry.dirty).count()
    }

    pub fn stats(&self) -> CacheStats {
        self.stats
    }

    pub fn in_transaction(&self) -> bool {
        self.in_transaction
    }

    pub fn last_recovery(&self) -> RecoveryReport {
        self.last_recovery
    }

    /// Inicia una transacción explícita (`BEGIN`).
    pub fn begin_transaction(&mut self) -> Result<()> {
        if self.in_transaction {
            return Err(DbError::ExecutionError(
                "ya hay una transacción activa".into(),
            ));
        }
        // Asegurar que no haya páginas sucias previas sin confirmar.
        self.flush_all()?;
        self.in_transaction = true;
        Ok(())
    }

    /// Confirma la transacción activa escribiendo atómicamente en el WAL y aplicando al `.db`.
    pub fn commit_transaction(&mut self) -> Result<()> {
        if !self.in_transaction {
            return Err(DbError::ExecutionError(
                "no hay ninguna transacción activa para confirmar (COMMIT)".into(),
            ));
        }
        self.flush_dirty_pages()?;
        self.in_transaction = false;
        Ok(())
    }

    /// Inyecta un error de E/S en el siguiente registro WAL tras `after_batches` lotes
    /// completos de 16 páginas (para pruebas de fallo durante `COMMIT`).
    #[doc(hidden)]
    pub fn fail_next_wal_write_after_batches_for_test(&mut self, after_batches: usize) {
        if let PagerBackend::File { wal, .. } = &mut self.backend {
            wal.fail_next_write_after_batches_for_test(after_batches);
        }
    }

    /// Escribe la transacción activa en el WAL con `COMMIT` y `sync_data`, pero **omite**
    /// escribir el `.db` y hacer checkpoint (simula un apagón justo después de `COMMIT`).
    pub fn commit_to_wal_only_for_crash_test(&mut self) -> Result<()> {
        if !self.in_transaction {
            return Err(DbError::ExecutionError(
                "no hay transacción activa para simular fallo tras WAL commit".into(),
            ));
        }
        let mut dirty_ids: Vec<PageId> = self
            .pages
            .iter()
            .filter_map(|(&id, entry)| entry.dirty.then_some(id))
            .collect();
        dirty_ids.sort_unstable();

        if let PagerBackend::File { wal, .. } = &mut self.backend {
            let wal_pages: Vec<(PageId, &[u8; PAGE_SIZE])> = dirty_ids
                .iter()
                .map(|&id| (id, self.pages[&id].page.data()))
                .collect();
            wal.log_committed_transaction(&wal_pages)?;
        }
        self.in_transaction = false;
        Ok(())
    }

    /// Revierte la transacción activa descartando todas las páginas sucias en RAM
    /// y restaurando la cabecera desde el estado confirmado del backend.
    pub fn rollback_transaction(&mut self) -> Result<()> {
        if !self.in_transaction {
            return Err(DbError::ExecutionError(
                "no hay ninguna transacción activa para revertir (ROLLBACK)".into(),
            ));
        }
        self.in_transaction = false;
        self.pages.clear();

        let page0 = match &mut self.backend {
            PagerBackend::File { file, .. } => read_raw_page(file, 0)?,
            PagerBackend::Memory(store) => Page {
                id: 0,
                data: store[0].clone(),
            },
        };
        let clean_header = DbHeader::read_from_page(page0.data())?;
        if let PagerBackend::Memory(store) = &mut self.backend {
            store.truncate(clean_header.page_count as usize);
        }

        self.header = clean_header;
        let tick = self.next_tick();
        self.pages.insert(
            0,
            CachedPage {
                page: page0,
                dirty: false,
                last_used: tick,
            },
        );
        Ok(())
    }

    pub fn set_first_data_page(&mut self, page_id: PageId) -> Result<()> {
        if page_id != 0 && page_id >= self.header.page_count {
            return Err(DbError::CorruptData(format!(
                "no se puede apuntar first_data_page a la página inexistente {page_id}"
            )));
        }
        self.header.first_data_page = page_id;
        self.sync_header_into_page0()
    }

    pub fn set_catalog_page(&mut self, page_id: PageId) -> Result<()> {
        if page_id != 0 && page_id >= self.header.page_count {
            return Err(DbError::CorruptData(format!(
                "no se puede apuntar catalog_page a la página inexistente {page_id}"
            )));
        }
        self.header.catalog_page = page_id;
        self.sync_header_into_page0()
    }

    /// Libera una página poniéndola completamente en ceros y encadenándola en la freelist.
    pub fn free_page(&mut self, page_id: PageId) -> Result<()> {
        if page_id == 0 || page_id >= self.header.page_count {
            return Err(DbError::CorruptData(format!(
                "intento de liberar página inválida: {page_id} (page_count={})",
                self.header.page_count
            )));
        }
        let next_free = self.header.free_list_head;
        {
            let page = self.read_page_mut(page_id)?;
            let buf = page.data_mut();
            buf.fill(0);
            buf[4..8].copy_from_slice(&next_free.to_le_bytes());
        }
        self.header.free_list_head = page_id;
        self.sync_header_into_page0()
    }

    pub fn allocate_page(&mut self) -> Result<PageId> {
        if self.header.free_list_head != 0 {
            let reused_id = self.header.free_list_head;
            let page_count = self.header.page_count;
            let next_free = {
                let page = self.read_page_mut(reused_id)?;
                let buf = page.data_mut();
                if buf[0] != 0 {
                    return Err(DbError::CorruptData(format!(
                        "página libre {reused_id} en freelist tiene tipo inesperado {}",
                        buf[0]
                    )));
                }
                let next = u32::from_le_bytes(buf[4..8].try_into().unwrap());
                if next != 0 && (next >= page_count || next == reused_id) {
                    return Err(DbError::CorruptData(format!(
                        "puntero freelist inválido ({next}) en página {reused_id}"
                    )));
                }
                buf.fill(0);
                next
            };
            self.header.free_list_head = next_free;
            self.sync_header_into_page0()?;
            return Ok(reused_id);
        }

        let new_id = self.header.page_count;
        let next_count = self.header.page_count.checked_add(1).ok_or_else(|| {
            DbError::CorruptData("se alcanzó el límite máximo de páginas (u32::MAX)".into())
        })?;

        self.evict_if_full(None);

        let new_page = Page::zeroed(new_id);
        self.header.page_count = next_count;
        let tick = self.next_tick();
        self.pages.insert(
            new_id,
            CachedPage {
                page: new_page,
                dirty: true,
                last_used: tick,
            },
        );
        self.sync_header_into_page0()?;
        Ok(new_id)
    }

    pub fn read_page(&mut self, page_id: PageId) -> Result<&Page> {
        self.ensure_loaded(page_id)?;
        let tick = self.next_tick();
        let entry = self.pages.get_mut(&page_id).expect("página recién cargada");
        entry.last_used = tick;
        Ok(&entry.page)
    }

    pub fn read_page_mut(&mut self, page_id: PageId) -> Result<&mut Page> {
        self.ensure_loaded(page_id)?;
        let tick = self.next_tick();
        let entry = self.pages.get_mut(&page_id).expect("página recién cargada");
        entry.dirty = true;
        entry.last_used = tick;
        Ok(&mut entry.page)
    }

    /// Escribe todas las páginas `dirty` mediante WAL + aplicación al `.db` + checkpoint.
    /// Si hay una transacción explícita activa, difiere la escritura hasta `COMMIT`.
    pub fn flush_all(&mut self) -> Result<()> {
        if self.in_transaction {
            return Ok(());
        }
        self.flush_dirty_pages()
    }

    fn flush_dirty_pages(&mut self) -> Result<()> {
        let mut dirty_ids: Vec<PageId> = self
            .pages
            .iter()
            .filter_map(|(&id, entry)| entry.dirty.then_some(id))
            .collect();

        if dirty_ids.is_empty() {
            return Ok(());
        }

        dirty_ids.sort_unstable();
        let has_page0 = dirty_ids.first() == Some(&0);

        match &mut self.backend {
            PagerBackend::Memory(store) => {
                for &id in &dirty_ids {
                    let entry = self.pages.get_mut(&id).expect("página dirty existe");
                    write_memory_page(store, id, entry.page.data());
                    entry.dirty = false;
                }
                Ok(())
            }
            PagerBackend::File { file, wal } => {
                // 1. Write-Ahead Log: registrar páginas + COMMIT y sincronizar `.wal` primero.
                let wal_pages: Vec<(PageId, &[u8; PAGE_SIZE])> = dirty_ids
                    .iter()
                    .map(|&id| (id, self.pages[&id].page.data()))
                    .collect();
                wal.log_committed_transaction(&wal_pages)?;

                // 2. Aplicar páginas al `.db` (datos primero, página 0 al final) y sincronizar.
                for &id in dirty_ids.iter().filter(|&&id| id != 0) {
                    let entry = self.pages.get(&id).expect("página dirty existe");
                    write_raw_page(file, id, entry.page.data())?;
                }
                if has_page0 {
                    let entry = self.pages.get(&0).expect("página 0 existe");
                    write_raw_page(file, 0, entry.page.data())?;
                }
                file.sync_data()?;

                for &id in &dirty_ids {
                    if let Some(entry) = self.pages.get_mut(&id) {
                        entry.dirty = false;
                    }
                }

                // 3. Checkpoint: truncar el `.wal` ahora que `.db` está completamente al día.
                wal.checkpoint()?;
                Ok(())
            }
        }
    }

    fn next_tick(&mut self) -> u64 {
        self.access_clock += 1;
        self.access_clock
    }

    fn ensure_loaded(&mut self, page_id: PageId) -> Result<()> {
        if page_id >= self.header.page_count {
            return Err(DbError::CorruptData(format!(
                "intento de leer página fuera de rango: {page_id} (page_count={})",
                self.header.page_count
            )));
        }
        if self.pages.contains_key(&page_id) {
            self.stats.hits += 1;
            return Ok(());
        }

        self.stats.misses += 1;
        self.evict_if_full(Some(page_id));

        let page = match &mut self.backend {
            PagerBackend::File { file, .. } => read_raw_page(file, page_id)?,
            PagerBackend::Memory(store) => {
                let raw = store.get(page_id as usize).ok_or_else(|| {
                    DbError::CorruptData(format!("página en memoria inexistente: {page_id}"))
                })?;
                Page {
                    id: page_id,
                    data: raw.clone(),
                }
            }
        };

        let tick = self.next_tick();
        self.pages.insert(
            page_id,
            CachedPage {
                page,
                dirty: false,
                last_used: tick,
            },
        );
        Ok(())
    }

    /// Política LRU con garantía **NO-STEAL** estricta: nunca escribe páginas sucias
    /// directamente al `.db` saltándose el WAL; solo desaloja páginas limpias.
    fn evict_if_full(&mut self, protected: Option<PageId>) {
        while self.pages.len() >= self.cache_capacity {
            let victim_id = self
                .pages
                .iter()
                .filter(|&(&id, entry)| id != 0 && Some(id) != protected && !entry.dirty)
                .min_by_key(|&(_, entry)| entry.last_used)
                .map(|(&id, _)| id);

            let Some(victim_id) = victim_id else {
                break;
            };

            self.pages.remove(&victim_id).expect("víctima existe");
            self.stats.evictions += 1;
        }
    }

    fn sync_header_into_page0(&mut self) -> Result<()> {
        let header = self.header;
        let page0 = self.read_page_mut(0)?;
        header.write_to_page(page0.data_mut());
        Ok(())
    }
}

fn write_memory_page(
    store: &mut Vec<Box<[u8; PAGE_SIZE]>>,
    page_id: PageId,
    data: &[u8; PAGE_SIZE],
) {
    let idx = page_id as usize;
    if idx >= store.len() {
        store.resize_with(idx + 1, || Box::new([0u8; PAGE_SIZE]));
    }
    store[idx].copy_from_slice(data);
}

fn read_raw_page(file: &mut File, page_id: PageId) -> Result<Page> {
    let offset = u64::from(page_id) * PAGE_SIZE as u64;
    file.seek(SeekFrom::Start(offset))?;
    let mut page = Page::zeroed(page_id);
    file.read_exact(page.data_mut())?;
    Ok(page)
}

fn write_raw_page(file: &mut File, page_id: PageId, data: &[u8; PAGE_SIZE]) -> Result<()> {
    let offset = u64::from(page_id) * PAGE_SIZE as u64;
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(data)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_db_path(label: &str) -> PathBuf {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "minidb_pager_{label}_{}_{id}.db",
            std::process::id()
        ))
    }

    fn cleanup(path: &Path) {
        let _ = fs::remove_file(path);
        let _ = fs::remove_file(wal_path_for(path));
    }

    #[test]
    fn in_memory_pager_allocates_and_tracks_dirty_pages() {
        let mut pager = Pager::in_memory();
        assert_eq!(pager.page_count(), 1);
        let p1 = pager.allocate_page().unwrap();
        assert_eq!(p1, 1);
        pager.read_page_mut(p1).unwrap().data_mut()[0] = 42;
        assert_eq!(pager.dirty_page_count(), 2);
        pager.flush_all().unwrap();
        assert_eq!(pager.dirty_page_count(), 0);
        assert_eq!(pager.read_page(p1).unwrap().data()[0], 42);
    }

    #[test]
    fn lru_buffer_pool_evicts_clean_pages_and_never_steals_dirty_pages() {
        let path = temp_db_path("lru_eviction");
        cleanup(&path);

        // 1. Escribir más páginas sucias que `cache_capacity` y caer sin `flush_all()`
        //    NO debe escribir páginas al `.db` ni corromper el archivo al reabrir.
        {
            let mut pager = Pager::open_with_capacity(&path, 4).unwrap();
            for i in 1..=8u8 {
                let id = pager.allocate_page().unwrap();
                pager.read_page_mut(id).unwrap().data_mut()[0] = i * 10;
            }
            assert_eq!(pager.stats().dirty_evictions, 0);
            assert_eq!(fs::metadata(&path).unwrap().len(), PAGE_SIZE as u64);
        }
        {
            let pager = Pager::open_with_capacity(&path, 4).unwrap();
            assert_eq!(pager.page_count(), 1);
        }

        // 2. Con `flush_all()` entre escrituras, las páginas limpias se desalojan respetando LRU.
        {
            let mut pager = Pager::open_with_capacity(&path, 4).unwrap();
            let mut ids = Vec::new();
            for i in 1..=8u8 {
                let id = pager.allocate_page().unwrap();
                pager.read_page_mut(id).unwrap().data_mut()[0] = i * 10;
                pager.flush_all().unwrap();
                ids.push(id);
                assert!(
                    pager.cached_page_count() <= 4,
                    "la caché nunca debe superar cache_capacity cuando hay páginas limpias"
                );
            }

            assert!(pager.stats().evictions >= 5);
            assert_eq!(pager.stats().dirty_evictions, 0);

            for (idx, &id) in ids.iter().enumerate() {
                let val = pager.read_page(id).unwrap().data()[0];
                assert_eq!(val, ((idx as u8) + 1) * 10);
            }
            assert!(pager.stats().misses > 0);
        }

        {
            let mut pager = Pager::open_with_capacity(&path, 3).unwrap();
            assert_eq!(pager.page_count(), 9);
            for i in 1..=8u32 {
                assert_eq!(pager.read_page(i).unwrap().data()[0], (i as u8) * 10);
            }
        }

        cleanup(&path);
    }

    #[test]
    fn creates_allocates_flushes_and_reopens_pages() {
        let path = temp_db_path("basic");
        cleanup(&path);

        {
            let mut pager = Pager::open(&path).unwrap();
            assert_eq!(pager.page_count(), 1);
            assert_eq!(pager.dirty_page_count(), 0);

            let p1 = pager.allocate_page().unwrap();
            assert_eq!(p1, 1);
            pager.set_first_data_page(p1).unwrap();
            pager.read_page_mut(p1).unwrap().data_mut()[0..5].copy_from_slice(b"HELLO");

            assert_eq!(pager.dirty_page_count(), 2);
            pager.flush_all().unwrap();
            assert_eq!(pager.dirty_page_count(), 0);
        }

        assert_eq!(fs::metadata(&path).unwrap().len(), (2 * PAGE_SIZE) as u64);

        {
            let mut pager = Pager::open(&path).unwrap();
            assert_eq!(pager.page_count(), 2);
            assert_eq!(pager.header().first_data_page, 1);
            let page1 = pager.read_page(1).unwrap();
            assert_eq!(&page1.data()[0..5], b"HELLO");
        }

        cleanup(&path);
    }

    #[test]
    fn rejects_invalid_magic_and_truncated_files() {
        let bad_magic = temp_db_path("bad_magic");
        cleanup(&bad_magic);
        fs::write(&bad_magic, vec![0xAA; PAGE_SIZE]).unwrap();
        assert!(matches!(
            Pager::open(&bad_magic),
            Err(DbError::CorruptData(_))
        ));
        cleanup(&bad_magic);

        let truncated = temp_db_path("truncated");
        cleanup(&truncated);
        fs::write(&truncated, vec![0u8; 100]).unwrap();
        assert!(matches!(
            Pager::open(&truncated),
            Err(DbError::CorruptData(_))
        ));
        cleanup(&truncated);
    }

    #[test]
    fn rejects_mismatched_page_count_header() {
        let path = temp_db_path("bad_count");
        cleanup(&path);

        {
            let mut pager = Pager::open(&path).unwrap();
            let _ = pager.allocate_page().unwrap();
            pager.flush_all().unwrap();
        }
        let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(PAGE_SIZE as u64).unwrap();

        assert!(matches!(Pager::open(&path), Err(DbError::CorruptData(_))));
        cleanup(&path);
    }
}
