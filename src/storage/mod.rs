use std::collections::HashMap;

/// Almacén clave-valor completamente en memoria para la Fase 1.
///
/// Encapsular el `HashMap` detrás de una estructura propia nos da una frontera
/// limpia de almacenamiento: en la Fase 2 introduciremos el `Pager` y el formato
/// binario en disco dentro de este mismo módulo `storage/`.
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
