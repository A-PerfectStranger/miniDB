use crate::error::{DbError, Result};

/// Representación interna (mini-AST) de los comandos de la Fase 1.
///
/// En la Fase 3 este tipo evolucionará a un AST completo de SQL generado por
/// un `Lexer` y un `Parser` reales.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Guarda o actualiza un par clave-valor (`SET <clave> <valor>`).
    Set { key: String, value: String },
    /// Recupera el valor asociado a una clave (`GET <clave>`).
    Get { key: String },
    /// Elimina una clave del almacén (`DELETE <clave>`).
    Delete { key: String },
    /// Cierra la consola de forma ordenada (`EXIT`).
    Exit,
    /// Línea vacía o con solo espacios; no realiza ninguna operación.
    Empty,
}

/// Separa el primer token delimitado por espacio en blanco del resto de la cadena.
///
/// A diferencia de `split_whitespace()`, preserva los espacios internos en el
/// resto de la línea (por ejemplo, en valores con varias palabras como `Andres Perez`).
fn split_first_token(input: &str) -> (&str, &str) {
    let trimmed = input.trim_start();
    match trimmed.find(char::is_whitespace) {
        Some(idx) => (&trimmed[..idx], trimmed[idx..].trim_start()),
        None => (trimmed, ""),
    }
}

/// Analiza una línea de texto ingresada en el REPL y la convierte en un [`Command`].
pub fn parse_command(input: &str) -> Result<Command> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(Command::Empty);
    }

    let (keyword, rest) = split_first_token(trimmed);
    match keyword.to_ascii_uppercase().as_str() {
        "SET" => {
            if rest.is_empty() {
                return Err(DbError::SyntaxError(
                    "uso: SET <clave> <valor>".to_string(),
                ));
            }
            let (key, value) = split_first_token(rest);
            let value = value.trim_end();
            if value.is_empty() {
                return Err(DbError::SyntaxError(
                    "uso: SET <clave> <valor>".to_string(),
                ));
            }
            Ok(Command::Set {
                key: key.to_string(),
                value: value.to_string(),
            })
        }
        "GET" => {
            if rest.is_empty() {
                return Err(DbError::SyntaxError("uso: GET <clave>".to_string()));
            }
            let (key, extra) = split_first_token(rest);
            if !extra.is_empty() {
                return Err(DbError::SyntaxError(
                    "uso: GET <clave> (demasiados argumentos)".to_string(),
                ));
            }
            Ok(Command::Get {
                key: key.to_string(),
            })
        }
        "DELETE" => {
            if rest.is_empty() {
                return Err(DbError::SyntaxError("uso: DELETE <clave>".to_string()));
            }
            let (key, extra) = split_first_token(rest);
            if !extra.is_empty() {
                return Err(DbError::SyntaxError(
                    "uso: DELETE <clave> (demasiados argumentos)".to_string(),
                ));
            }
            Ok(Command::Delete {
                key: key.to_string(),
            })
        }
        "EXIT" => {
            if !rest.is_empty() {
                return Err(DbError::SyntaxError(
                    "uso: EXIT (no acepta argumentos)".to_string(),
                ));
            }
            Ok(Command::Exit)
        }
        _ => Err(DbError::UnknownCommand(keyword.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_set_single_and_multiword_values() {
        assert_eq!(
            parse_command("SET nombre Andres").unwrap(),
            Command::Set {
                key: "nombre".into(),
                value: "Andres".into(),
            }
        );

        assert_eq!(
            parse_command("  set   usuario   Carlos   Perez  \r\n").unwrap(),
            Command::Set {
                key: "usuario".into(),
                value: "Carlos   Perez".into(),
            }
        );
    }

    #[test]
    fn parses_get_delete_exit_case_insensitively() {
        assert_eq!(
            parse_command("get nombre").unwrap(),
            Command::Get {
                key: "nombre".into(),
            }
        );
        assert_eq!(
            parse_command("DeLeTe nombre").unwrap(),
            Command::Delete {
                key: "nombre".into(),
            }
        );
        assert_eq!(parse_command("exit").unwrap(), Command::Exit);
        assert_eq!(parse_command("   \t\n").unwrap(), Command::Empty);
    }

    #[test]
    fn preserves_key_case() {
        assert_eq!(
            parse_command("GET Nombre").unwrap(),
            Command::Get {
                key: "Nombre".into(),
            }
        );
    }

    #[test]
    fn rejects_invalid_syntax_and_unknown_commands() {
        assert!(matches!(parse_command("SET"), Err(DbError::SyntaxError(_))));
        assert!(matches!(
            parse_command("SET solo_clave"),
            Err(DbError::SyntaxError(_))
        ));
        assert!(matches!(parse_command("GET"), Err(DbError::SyntaxError(_))));
        assert!(matches!(
            parse_command("GET a b"),
            Err(DbError::SyntaxError(_))
        ));
        assert!(matches!(
            parse_command("DELETE"),
            Err(DbError::SyntaxError(_))
        ));
        assert!(matches!(
            parse_command("DELETE a b"),
            Err(DbError::SyntaxError(_))
        ));
        assert!(matches!(
            parse_command("EXIT now"),
            Err(DbError::SyntaxError(_))
        ));
        assert!(matches!(
            parse_command("SELECT * FROM users"),
            Err(DbError::UnknownCommand(cmd)) if cmd == "SELECT"
        ));
    }
}
