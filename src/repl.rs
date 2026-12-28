use std::io::{self, BufRead, Write};
use std::path::Path;

use crate::command::parse_command;
use crate::csv::{export_table_to_csv, import_csv_into_table};
use crate::error::{DbError, Result};
use crate::executor::{ExecutionResult, Executor};
use crate::inspect::{render_btree, render_pages, render_stats};

/// Prompt principal de la consola miniDB.
pub const PROMPT: &str = "minidb > ";

/// Prompt de continuación para consultas SQL multilínea hasta encontrar `;`.
pub const CONTINUATION_PROMPT: &str = "   ...> ";

const HELP_TEXT: &str = "\
=== miniDB — Guía Rápida ===
SQL:
  CREATE TABLE <t> (<col> INT|TEXT|BOOL [PRIMARY KEY], ...);
  CREATE INDEX <idx> ON <t> (<col_int>);
  INSERT INTO <t> [(cols...)] VALUES (...);
  UPDATE <t> SET col = val [, ...] [WHERE ...];
  DELETE FROM <t> [WHERE ...];
  SELECT <cols | * | COUNT/SUM/AVG/MIN/MAX> FROM <t> [INNER JOIN <t2> ON ...] [WHERE ...] [GROUP BY ...] [ORDER BY ... ASC|DESC] [LIMIT N];
  EXPLAIN <consulta>;
  BEGIN [TRANSACTION]; | COMMIT; | ROLLBACK;
  SHOW TABLES; | DROP TABLE <t>;

Modo Rayos X y utilidades (dot-commands):
  .pages                    Mapa visual de todas las páginas de 4 KiB
  .btree <tabla> <col>      Dibuja el B+ Tree real en ASCII
  .stats                    Estadísticas de almacenamiento y Buffer Pool LRU
  .import <csv> <tabla>     Importa un archivo CSV de forma atómica
  .export <tabla> <csv>     Exporta una tabla a formato CSV (RFC 4180)
  .read <archivo.sql>       Ejecuta un script SQL completo desde disco
  .help                     Muestra esta ayuda

Comandos KV (Fases 1–2):
  SET <clave> <valor> | GET <clave> | DELETE <clave> | EXIT";

/// Consola interactiva (Read-Eval-Print Loop) de miniDB.
#[derive(Debug, Default)]
pub struct Repl {
    executor: Executor,
}

impl Repl {
    /// Crea una nueva sesión de consola con una base de datos en memoria limpia.
    pub fn new() -> Self {
        Self {
            executor: Executor::new(),
        }
    }

    /// Crea una sesión de consola conectada a un archivo `.db` persistente en disco.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Ok(Self {
            executor: Executor::open(path)?,
        })
    }

    /// Ejecuta el REPL conectado a la entrada y salida estándar (`stdin`/`stdout`).
    pub fn run_stdio(&mut self) -> Result<()> {
        let stdin = io::stdin();
        let stdout = io::stdout();
        self.run(stdin.lock(), stdout.lock())
    }

    /// Ejecuta el bucle lectura-evaluación-impresión sobre cualquier par `BufRead` / `Write`.
    pub fn run<R: BufRead, W: Write>(&mut self, mut reader: R, mut writer: W) -> Result<()> {
        let mut line = String::new();
        let mut sql_buffer = String::new();

        loop {
            let prompt = if sql_buffer.is_empty() {
                PROMPT
            } else {
                CONTINUATION_PROMPT
            };
            write!(writer, "{prompt}")?;
            writer.flush()?;

            line.clear();
            let bytes_read = reader.read_line(&mut line)?;
            if bytes_read == 0 {
                if !sql_buffer.trim().is_empty() {
                    let pending = std::mem::take(&mut sql_buffer);
                    let res = self.executor.execute_sql(&pending);
                    self.write_result(&mut writer, res)?;
                }
                writeln!(writer)?;
                break;
            }

            if sql_buffer.is_empty() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }

                if trimmed.eq_ignore_ascii_case("EXIT") || trimmed.eq_ignore_ascii_case("EXIT;") {
                    break;
                }

                // Comandos de diagnóstico "Rayos X" y CSV (`.pages`, `.btree`, `.stats`, `.import`, `.export`, `.help`)
                if trimmed.starts_with('.') {
                    match self.handle_dot_command(trimmed) {
                        Ok(output) => writeln!(writer, "{output}")?,
                        Err(err) => writeln!(writer, "Error: {err}")?,
                    }
                    continue;
                }

                if looks_like_sql(trimmed) {
                    sql_buffer.push_str(&line);
                    if ends_with_semicolon_outside_quotes(&sql_buffer) {
                        let sql = std::mem::take(&mut sql_buffer);
                        let res = self.executor.execute_sql(&sql);
                        self.write_result(&mut writer, res)?;
                    }
                    continue;
                }

                let command = match parse_command(&line) {
                    Ok(cmd) => cmd,
                    Err(err) => {
                        writeln!(writer, "Error: {err}")?;
                        continue;
                    }
                };
                let res = self.executor.execute(command);
                if matches!(res, Ok(ExecutionResult::Exit)) {
                    break;
                }
                self.write_result(&mut writer, res)?;
            } else {
                sql_buffer.push_str(&line);
                if ends_with_semicolon_outside_quotes(&sql_buffer) {
                    let sql = std::mem::take(&mut sql_buffer);
                    let res = self.executor.execute_sql(&sql);
                    self.write_result(&mut writer, res)?;
                }
            }
        }

        Ok(())
    }

    fn handle_dot_command(&mut self, trimmed: &str) -> Result<String> {
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        match parts[0].to_ascii_lowercase().as_str() {
            ".help" => Ok(HELP_TEXT.to_string()),
            ".stats" => {
                if parts.len() != 1 {
                    return Err(DbError::SyntaxError("uso: .stats".into()));
                }
                Ok(render_stats(self.executor.database()))
            }
            ".pages" => {
                if parts.len() != 1 {
                    return Err(DbError::SyntaxError("uso: .pages".into()));
                }
                render_pages(self.executor.database_mut())
            }
            ".btree" => {
                if parts.len() != 3 {
                    return Err(DbError::SyntaxError(
                        "uso: .btree <tabla> <columna>".into(),
                    ));
                }
                render_btree(self.executor.database_mut(), parts[1], parts[2])
            }
            ".import" => {
                if parts.len() != 3 {
                    return Err(DbError::SyntaxError(
                        "uso: .import <archivo.csv> <tabla>".into(),
                    ));
                }
                let count = import_csv_into_table(self.executor.database_mut(), parts[1], parts[2])?;
                let label = if count == 1 {
                    "fila importada"
                } else {
                    "filas importadas"
                };
                Ok(format!("OK ({count} {label} en '{}')", parts[2]))
            }
            ".export" => {
                if parts.len() != 3 {
                    return Err(DbError::SyntaxError(
                        "uso: .export <tabla> <archivo.csv>".into(),
                    ));
                }
                let count = export_table_to_csv(self.executor.database_mut(), parts[1], parts[2])?;
                let label = if count == 1 {
                    "fila exportada"
                } else {
                    "filas exportadas"
                };
                Ok(format!("OK ({count} {label} a '{}')", parts[2]))
            }
            ".read" => {
                if parts.len() != 2 {
                    return Err(DbError::SyntaxError(
                        "uso: .read <archivo.sql>".into(),
                    ));
                }
                let results = self.executor.execute_sql_file(parts[1])?;
                let mut buf = Vec::new();
                for res in results {
                    write_execution_result(&mut buf, Ok(res))?;
                }
                Ok(String::from_utf8_lossy(&buf).trim_end().to_string())
            }
            other => Err(DbError::UnknownCommand(other.to_string())),
        }
    }

    fn write_result<W: Write>(&self, writer: &mut W, res: Result<ExecutionResult>) -> Result<()> {
        write_execution_result(writer, res)
    }
}

/// Formatea un [`ExecutionResult`] (o error) hacia cualquier destino `Write`.
pub fn write_execution_result<W: Write>(
    writer: &mut W,
    res: Result<ExecutionResult>,
) -> Result<()> {
    match res {
        Ok(ExecutionResult::Ok) => writeln!(writer, "OK")?,
        Ok(ExecutionResult::Value(Some(val))) => writeln!(writer, "{val}")?,
        Ok(ExecutionResult::Value(None)) => writeln!(writer, "(nil)")?,
        Ok(ExecutionResult::Deleted(_)) => writeln!(writer, "OK")?,
        Ok(ExecutionResult::RowsAffected(n)) => {
            let label = if n == 1 {
                "fila eliminada"
            } else {
                "filas eliminadas"
            };
            writeln!(writer, "OK ({n} {label})")?;
        }
        Ok(ExecutionResult::RowsUpdated(n)) => {
            let label = if n == 1 {
                "fila actualizada"
            } else {
                "filas actualizadas"
            };
            writeln!(writer, "OK ({n} {label})")?;
        }
        Ok(ExecutionResult::TableList(tables)) => {
            if tables.is_empty() {
                writeln!(writer, "(sin tablas)")?;
            } else {
                for name in tables {
                    writeln!(writer, "{name}")?;
                }
            }
        }
        Ok(ExecutionResult::QueryResult { columns, rows }) => {
            writeln!(writer, "{}", columns.join("\t"))?;
            if rows.is_empty() {
                writeln!(writer, "(0 filas)")?;
            } else {
                for row in rows {
                    let formatted: Vec<String> = row.iter().map(ToString::to_string).collect();
                    writeln!(writer, "{}", formatted.join("\t"))?;
                }
            }
        }
        Ok(ExecutionResult::Explain(desc)) => writeln!(writer, "{desc}")?,
        Ok(ExecutionResult::NoOp) | Ok(ExecutionResult::Exit) => {}
        Err(err) => writeln!(writer, "Error: {err}")?,
    }
    Ok(())
}

/// Detecta si una línea inicia una consulta SQL (y la distingue de `DELETE <clave>` KV).
fn looks_like_sql(trimmed: &str) -> bool {
    if trimmed.starts_with("--") {
        return true;
    }
    let mut parts = trimmed.split_whitespace();
    let Some(first) = parts.next() else {
        return false;
    };
    let first_upper = first.trim_end_matches(';').to_ascii_uppercase();
    match first_upper.as_str() {
        "CREATE" | "INSERT" | "UPDATE" | "SELECT" | "DROP" | "SHOW" | "EXPLAIN" | "BEGIN"
        | "COMMIT" | "ROLLBACK" => true,
        // `DELETE FROM tabla ...` es SQL; `DELETE clave` es KV.
        "DELETE" => parts
            .next()
            .is_some_and(|second| second.eq_ignore_ascii_case("FROM")),
        _ => false,
    }
}

/// Comprueba si el buffer SQL termina en `;` fuera de cadenas `'...'` y comentarios `--`.
fn ends_with_semicolon_outside_quotes(input: &str) -> bool {
    let bytes = input.as_bytes();
    let mut i = 0;
    let mut in_string = false;
    let mut last_significant: Option<u8> = None;

    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_string = false;
            }
            i += 1;
            continue;
        }

        if b == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        if b == b'\'' {
            in_string = true;
            last_significant = Some(b);
        } else if !b.is_ascii_whitespace() {
            last_significant = Some(b);
        }
        i += 1;
    }

    !in_string && last_significant == Some(b';')
}
