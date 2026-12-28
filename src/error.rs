use std::fmt;
use std::io;

/// Alias de conveniencia para todos los resultados del motor miniDB.
pub type Result<T> = std::result::Result<T, DbError>;

/// Errores estructurados del motor miniDB.
///
/// Modelar los errores explícitamente evita `unwrap()` en código de producción
/// y permite que el REPL informe problemas sin cerrarse inesperadamente.
#[derive(Debug)]
pub enum DbError {
    /// El comando o consulta SQL no cumple la gramática esperada.
    SyntaxError(String),
    /// El usuario ingresó un comando que miniDB no reconoce.
    UnknownCommand(String),
    /// Error semántico o de ejecución (tabla inexistente, columna desconocida, tipos incompatibles).
    ExecutionError(String),
    /// El archivo de base de datos o una de sus páginas tiene formato inválido o corrupto.
    CorruptData(String),
    /// Un registro excede el tamaño máximo que cabe en una sola página.
    RecordTooLarge { size: usize, max: usize },
    /// Error de entrada/salida (terminal o archivo en disco).
    Io(io::Error),
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DbError::SyntaxError(msg) => write!(f, "error de sintaxis: {msg}"),
            DbError::UnknownCommand(cmd) => write!(f, "comando desconocido: '{cmd}'"),
            DbError::ExecutionError(msg) => write!(f, "error de ejecución: {msg}"),
            DbError::CorruptData(msg) => write!(f, "datos corruptos: {msg}"),
            DbError::RecordTooLarge { size, max } => {
                write!(
                    f,
                    "registro demasiado grande: {size} bytes (máximo permitido: {max} bytes)"
                )
            }
            DbError::Io(err) => write!(f, "error de E/S: {err}"),
        }
    }
}

impl std::error::Error for DbError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DbError::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for DbError {
    fn from(err: io::Error) -> Self {
        DbError::Io(err)
    }
}
