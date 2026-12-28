use crate::command::Command;
use crate::error::Result;
use crate::storage::MemoryStore;

/// Resultado estructurado que produce el motor al ejecutar un comando.
///
/// Separar el resultado del formato de impresión mantiene al ejecutor
/// independiente de la terminal (más adelante facilitará devolver tablas
/// completas en `SELECT` o usarlo como librería embebida).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutionResult {
    /// Operación completada con éxito (por ejemplo `SET`).
    Ok,
    /// Resultado de una lectura (`GET`): `Some(valor)` o `None` si no existe.
    Value(Option<String>),
    /// Resultado de un borrado (`DELETE`): `true` si la clave existía.
    Deleted(bool),
    /// Señal de cierre de sesión (`EXIT`).
    Exit,
    /// Línea vacía; no genera salida.
    NoOp,
}

/// Motor de ejecución de miniDB.
#[derive(Debug, Default)]
pub struct Executor {
    store: MemoryStore,
}

impl Executor {
    /// Crea un ejecutor respaldado por un almacén en memoria vacío.
    pub fn new() -> Self {
        Self {
            store: MemoryStore::new(),
        }
    }

    /// Ejecuta un [`Command`] sobre el almacén actual.
    pub fn execute(&mut self, command: Command) -> Result<ExecutionResult> {
        match command {
            Command::Set { key, value } => {
                self.store.set(key, value);
                Ok(ExecutionResult::Ok)
            }
            Command::Get { key } => {
                let value = self.store.get(&key).map(ToOwned::to_owned);
                Ok(ExecutionResult::Value(value))
            }
            Command::Delete { key } => {
                let removed = self.store.delete(&key);
                Ok(ExecutionResult::Deleted(removed))
            }
            Command::Exit => Ok(ExecutionResult::Exit),
            Command::Empty => Ok(ExecutionResult::NoOp),
        }
    }

    /// Expone una vista de solo lectura al almacén (útil para diagnóstico y pruebas).
    pub fn store(&self) -> &MemoryStore {
        &self.store
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executes_full_crud_lifecycle() {
        let mut executor = Executor::new();

        assert_eq!(executor.execute(Command::Empty).unwrap(), ExecutionResult::NoOp);
        assert_eq!(
            executor
                .execute(Command::Set {
                    key: "nombre".into(),
                    value: "Andres".into(),
                })
                .unwrap(),
            ExecutionResult::Ok
        );
        assert_eq!(
            executor
                .execute(Command::Get {
                    key: "nombre".into(),
                })
                .unwrap(),
            ExecutionResult::Value(Some("Andres".into()))
        );
        assert_eq!(
            executor
                .execute(Command::Delete {
                    key: "nombre".into(),
                })
                .unwrap(),
            ExecutionResult::Deleted(true)
        );
        assert_eq!(
            executor
                .execute(Command::Delete {
                    key: "nombre".into(),
                })
                .unwrap(),
            ExecutionResult::Deleted(false)
        );
        assert_eq!(
            executor
                .execute(Command::Get {
                    key: "nombre".into(),
                })
                .unwrap(),
            ExecutionResult::Value(None)
        );
        assert_eq!(executor.execute(Command::Exit).unwrap(), ExecutionResult::Exit);
    }
}
