use std::io::{self, BufRead, Write};
use std::path::Path;

use crate::command::parse_command;
use crate::error::Result;
use crate::executor::{ExecutionResult, Executor};

/// Prompt principal de la consola miniDB.
pub const PROMPT: &str = "minidb > ";

/// Prompt de continuación para consultas SQL multilínea hasta encontrar `;`.
pub const CONTINUATION_PROMPT: &str = "   ...> ";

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
    ///
    /// Soporta tanto comandos KV de una línea (`SET`, `GET`, `DELETE <clave>`, `EXIT`)
    /// como sentencias SQL de una o múltiples líneas terminadas en `;`.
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
            // `stdout` usa buffer por línea; sin `flush()`, el prompt no
            // aparecería antes de esperar la entrada del usuario.
            writer.flush()?;

            line.clear();
            let bytes_read = reader.read_line(&mut line)?;
            if bytes_read == 0 {
                // Si quedó una consulta SQL incompleta antes de EOF, la intentamos ejecutar.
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

                // Permitir `EXIT` o `EXIT;`
                if trimmed.eq_ignore_ascii_case("EXIT") || trimmed.eq_ignore_ascii_case("EXIT;") {
                    break;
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

                // Modo comandos KV de las Fases 1 y 2 (`SET`, `GET`, `DELETE <clave>`).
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

    fn write_result<W: Write>(&self, writer: &mut W, res: Result<ExecutionResult>) -> Result<()> {
        match res {
            Ok(ExecutionResult::Ok) => writeln!(writer, "OK")?,
            Ok(ExecutionResult::Value(Some(val))) => writeln!(writer, "{val}")?,
            Ok(ExecutionResult::Value(None)) => writeln!(writer, "(nil)")?,
            Ok(ExecutionResult::Deleted(_)) => writeln!(writer, "OK")?,
            Ok(ExecutionResult::RowsAffected(n)) => {
                let label = if n == 1 { "fila eliminada" } else { "filas eliminadas" };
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
        "CREATE" | "INSERT" | "SELECT" | "DROP" | "SHOW" | "EXPLAIN" | "BEGIN" | "COMMIT"
        | "ROLLBACK" => true,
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

        // Saltar comentarios SQL `-- ... \n`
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
