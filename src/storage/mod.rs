pub mod disk_kv;
pub mod pager;
pub mod row;
pub mod slotted_page;

use std::collections::HashMap;
use std::path::Path;

use crate::error::Result;

pub use disk_kv::DiskKvStore;
pub use pager::{DbHeader, PAGE_SIZE, Page, PageId, Pager};
pub use row::KvRecord;
pub use slotted_page::{MAX_RECORD_SIZE, RecordId, SlottedPage};

/// Almacén clave-valor completamente en memoria (usado cuando `minidb` se abre sin archivo).
#[derive(Debug, Default)]
pub struct MemoryStore {
    data: HashMap<String, String>,
}

impl MemoryStore {
    /// Crea un almacén vacío en memoria.
    pub fn new() -> Self {
        Self {
            data: HashMap::new(),
        }
    }

    /// Inserta o actualiza el valor de `key`.
    /// Devuelve el valor anterior si la clave ya existía.
    pub fn set(&mut self, key: String, value: String) -> Option<String> {
        self.data.insert(key, value)
    }

    /// Obtiene una referencia inmutable al valor asociado a `key`, sin copiar memoria.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.data.get(key).map(String::as_str)
    }

    /// Elimina `key` del almacén. Devuelve `true` si la clave existía.
    pub fn delete(&mut self, key: &str) -> bool {
        self.data.remove(key).is_some()
    }

    /// Cantidad de entradas almacenadas actualmente.
    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// Indica si el almacén no contiene entradas.
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }
}

/// Fachada unificada de almacenamiento: soporta modo en memoria y modo persistente en disco.
///
/// Usar un `enum` en lugar de un trait object (`Box<dyn ...>`) nos da despacho
/// estático sin costo en tiempo de ejecución ni indirecciones innecesarias.
#[derive(Debug)]
pub enum KvStore {
    Memory(MemoryStore),
    Disk(DiskKvStore),
}

impl Default for KvStore {
    fn default() -> Self {
        Self::in_memory()
    }
}

impl KvStore {
    /// Crea un almacén temporal en memoria.
    pub fn in_memory() -> Self {
        Self::Memory(MemoryStore::new())
    }

    /// Abre o crea un almacén persistente respaldado por un archivo `.db`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Ok(Self::Disk(DiskKvStore::open(path)?))
    }

    pub fn set(&mut self, key: String, value: String) -> Result<Option<String>> {
        match self {
            Self::Memory(mem) => Ok(mem.set(key, value)),
            Self::Disk(disk) => disk.set(key, value),
        }
    }

    pub fn get(&mut self, key: &str) -> Result<Option<String>> {
        match self {
            Self::Memory(mem) => Ok(mem.get(key).map(ToOwned::to_owned)),
            Self::Disk(disk) => disk.get(key),
        }
    }

    pub fn delete(&mut self, key: &str) -> Result<bool> {
        match self {
            Self::Memory(mem) => Ok(mem.delete(key)),
            Self::Disk(disk) => disk.delete(key),
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Self::Memory(mem) => mem.len(),
            Self::Disk(disk) => disk.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            Self::Memory(mem) => mem.is_empty(),
            Self::Disk(disk) => disk.is_empty(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_get_overwrite_and_delete() {
        let mut store = MemoryStore::new();
        assert!(store.is_empty());
        assert_eq!(store.get("nombre"), None);

        assert_eq!(store.set("nombre".into(), "Andres".into()), None);
        assert_eq!(store.len(), 1);
        assert_eq!(store.get("nombre"), Some("Andres"));

        assert_eq!(
            store.set("nombre".into(), "Laura".into()),
            Some("Andres".into())
        );
        assert_eq!(store.len(), 1);
        assert_eq!(store.get("nombre"), Some("Laura"));

        assert!(store.delete("nombre"));
        assert!(!store.delete("nombre"));
        assert!(store.is_empty());
        assert_eq!(store.get("nombre"), None);
    }
}
