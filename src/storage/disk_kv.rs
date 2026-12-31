use std::path::Path;

use crate::error::Result;
use crate::storage::Database;

/// Almacén clave-valor persistente respaldado por páginas de 4 KiB en disco.
///
/// Delega todo el almacenamiento, paginación y durabilidad WAL en [`Database`].
#[derive(Debug)]
pub struct DiskKvStore {
    db: Database,
}

impl DiskKvStore {
    /// Abre una base de datos persistente existente o crea una nueva en `path`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Ok(Self {
            db: Database::open(path)?,
        })
    }

    /// Inserta o actualiza `key -> value` en disco y sincroniza los cambios.
    /// Devuelve el valor anterior si la clave ya existía.
    pub fn set(&mut self, key: String, value: String) -> Result<Option<String>> {
        self.db.kv_set(key, value)
    }

    /// Recupera el valor de `key` leyendo la página exacta donde reside su `RecordId`.
    pub fn get(&mut self, key: &str) -> Result<Option<String>> {
        self.db.kv_get(key)
    }

    /// Marca como borrado el registro de `key` en su página y sincroniza en disco.
    /// Devuelve `true` si la clave existía.
    pub fn delete(&mut self, key: &str) -> Result<bool> {
        self.db.kv_delete(key)
    }

    /// Número de claves activas almacenadas.
    pub fn len(&self) -> usize {
        self.db.kv_len()
    }

    /// Indica si no hay claves activas.
    pub fn is_empty(&self) -> bool {
        self.db.kv_len() == 0
    }

    /// Número total de páginas en el archivo `.db` (incluyendo la página 0 de cabecera).
    pub fn page_count(&self) -> u32 {
        self.db.page_count()
    }
}
