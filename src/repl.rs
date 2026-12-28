use std::io::{self, BufRead, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use crate::command::parse_command;
use crate::csv::{export_table_to_csv, import_csv_into_table};
use crate::error::{DbError, Result};
use crate::executor::{ExecutionResult, Executor};
use crate::inspect::{render_btree, render_pages, render_stats};
use crate::storage::Value;

/// Prompt principal de la consola miniDB.
pub const PROMPT: &str = "minidb > ";

/// Prompt de continuación para consultas SQL multilínea hasta encontrar `;`.
pub const CONTINUATION_PROMPT: &str = "   ...> ";

/// Formato de salida para los resultados de `SELECT` en el REPL.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OutputMode {
    /// Valores separados por tabulador (`\t`), formato ligero por defecto.
    #[default]
    Tsv,
    /// Tabla visual con bordes Unicode (`┌───┬───────┐`).
    Table,
    /// Arreglo de objetos JSON por fila.
    Json,
    /// Formato CSV estándar (RFC 4180).
    Csv,
}

const HELP_TEXT: &str = "\
=== miniDB — Guía Rápida ===
SQL:
  CREATE TABLE [IF NOT EXISTS] <t> (<col> INT|TEXT|BOOL [PRIMARY KEY], ...);
  ALTER TABLE <t> ADD [COLUMN] <col> INT|TEXT|BOOL;
  CREATE INDEX [IF NOT EXISTS] <idx> ON <t> (<col_int>);
  DROP TABLE [IF EXISTS] <t>; | DROP INDEX [IF EXISTS] <idx>;
  INSERT INTO <t> [(cols...)] VALUES (...);
  UPDATE <t> SET col = val [, ...] [WHERE ...];
  DELETE FROM <t> [WHERE ...];
  SELECT [DISTINCT] <cols | * | COUNT/SUM/AVG/MIN/MAX>
    FROM <t> [[INNER | LEFT] JOIN <t2> ON ...]
    [WHERE ... (AND/OR/NOT/IS NULL/LIKE/BETWEEN)]
    [GROUP BY ... [HAVING ...]]
    [ORDER BY ... ASC|DESC] [LIMIT N];
  EXPLAIN <consulta>;
  BEGIN [TRANSACTION]; | COMMIT; | ROLLBACK; | SHOW TABLES;

Modo Rayos X y utilidades (dot-commands):
  .pages                         Mapa visual de todas las páginas de 4 KiB
  .btree <tabla> <col>           Dibuja el B+ Tree real en ASCII
  .stats                         Estadísticas de almacenamiento y Buffer Pool LRU
  .mode tsv|table|json|csv       Cambia el formato de salida de SELECT
  .timer on|off                  Muestra el tiempo de ejecución por consulta
  .import <csv> <tabla>          Importa un archivo CSV de forma atómica
  .export <tabla> <csv>          Exporta una tabla a formato CSV (RFC 4180)
  .read <archivo.sql>            Ejecuta un script SQL completo desde disco
  .help                          Muestra esta ayuda

Comandos KV (Fases 1–2):
  SET <clave> <valor> | GET <clave> | DELETE <clave> | EXIT";

/// Consola interactiva (Read-Eval-Print Loop) de miniDB.
#[derive(Debug, Default)]
pub struct Repl {
    executor: Executor,
    mode: OutputMode,
    timer: bool,
}

impl Repl {
    pub fn new() -> Self {
        Self {
            executor: Executor::new(),
            mode: OutputMode::Tsv,
            timer: false,
        }
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Ok(Self {
            executor: Executor::open(path)?,
            mode: OutputMode::Tsv,
            timer: false,
        })
    }

    pub fn run_stdio(&mut self) -> Result<()> {
        let stdin = io::stdin();
        let stdout = io::stdout();
        self.run(stdin.lock(), stdout.lock())
    }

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
                    let start = Instant::now();
                    let res = self.executor.execute_sql(&pending);
                    self.write_result(&mut writer, res, Some(start.elapsed()))?;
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
                        let start = Instant::now();
                        let res = self.executor.execute_sql(&sql);
                        self.write_result(&mut writer, res, Some(start.elapsed()))?;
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
                let start = Instant::now();
                let res = self.executor.execute(command);
                if matches!(res, Ok(ExecutionResult::Exit)) {
                    break;
                }
                self.write_result(&mut writer, res, Some(start.elapsed()))?;
            } else {
                sql_buffer.push_str(&line);
                if ends_with_semicolon_outside_quotes(&sql_buffer) {
                    let sql = std::mem::take(&mut sql_buffer);
                    let start = Instant::now();
                    let res = self.executor.execute_sql(&sql);
                    self.write_result(&mut writer, res, Some(start.elapsed()))?;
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
                    return Err(DbError::SyntaxError("uso: .btree <tabla> <columna>".into()));
                }
                render_btree(self.executor.database_mut(), parts[1], parts[2])
            }
            ".mode" => {
                if parts.len() != 2 {
                    return Err(DbError::SyntaxError("uso: .mode tsv|table|json|csv".into()));
                }
                self.mode = match parts[1].to_ascii_lowercase().as_str() {
                    "tsv" => OutputMode::Tsv,
                    "table" => OutputMode::Table,
                    "json" => OutputMode::Json,
                    "csv" => OutputMode::Csv,
                    other => {
                        return Err(DbError::SyntaxError(format!(
                            "modo desconocido '{other}' (usa: tsv, table, json o csv)"
                        )));
                    }
                };
                Ok(format!("OK (modo: {:?})", self.mode))
            }
            ".timer" => {
                if parts.len() != 2 {
                    return Err(DbError::SyntaxError("uso: .timer on|off".into()));
                }
                self.timer = match parts[1].to_ascii_lowercase().as_str() {
                    "on" => true,
                    "off" => false,
                    other => {
                        return Err(DbError::SyntaxError(format!(
                            "opción inválida '{other}' (usa: on u off)"
                        )));
                    }
                };
                Ok(format!(
                    "OK (timer: {})",
                    if self.timer { "on" } else { "off" }
                ))
            }
            ".import" => {
                if parts.len() != 3 {
                    return Err(DbError::SyntaxError(
                        "uso: .import <archivo.csv> <tabla>".into(),
                    ));
                }
                let count =
                    import_csv_into_table(self.executor.database_mut(), parts[1], parts[2])?;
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
                    return Err(DbError::SyntaxError("uso: .read <archivo.sql>".into()));
                }
                let results = self.executor.execute_sql_file(parts[1])?;
                let mut buf = Vec::new();
                for res in results {
                    write_execution_result_with_mode(&mut buf, Ok(res), self.mode)?;
                }
                Ok(String::from_utf8_lossy(&buf).trim_end().to_string())
            }
            other => Err(DbError::UnknownCommand(other.to_string())),
        }
    }

    fn write_result<W: Write>(
        &self,
        writer: &mut W,
        res: Result<ExecutionResult>,
        elapsed: Option<Duration>,
    ) -> Result<()> {
        let show_timer =
            self.timer && !matches!(res, Ok(ExecutionResult::NoOp | ExecutionResult::Exit));
        write_execution_result_with_mode(writer, res, self.mode)?;
        if show_timer && let Some(dur) = elapsed {
            writeln!(writer, "Time: {}", format_duration(dur))?;
        }
        Ok(())
    }
}

fn format_duration(dur: Duration) -> String {
    let micros = dur.as_secs_f64() * 1_000_000.0;
    if micros < 1_000.0 {
        format!("{micros:.1} µs")
    } else {
        format!("{:.2} ms", micros / 1_000.0)
    }
}

/// Formatea un [`ExecutionResult`] en modo TSV por defecto.
pub fn write_execution_result<W: Write>(
    writer: &mut W,
    res: Result<ExecutionResult>,
) -> Result<()> {
    write_execution_result_with_mode(writer, res, OutputMode::Tsv)
}

/// Formatea un [`ExecutionResult`] usando el [`OutputMode`] indicado.
pub fn write_execution_result_with_mode<W: Write>(
    writer: &mut W,
    res: Result<ExecutionResult>,
    mode: OutputMode,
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
        Ok(ExecutionResult::QueryResult { columns, rows }) => match mode {
            OutputMode::Tsv => {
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
            OutputMode::Table => write_unicode_table(writer, &columns, &rows)?,
            OutputMode::Json => write_json_rows(writer, &columns, &rows)?,
            OutputMode::Csv => write_csv_rows(writer, &columns, &rows)?,
        },
        Ok(ExecutionResult::Explain(desc)) => writeln!(writer, "{desc}")?,
        Ok(ExecutionResult::NoOp) | Ok(ExecutionResult::Exit) => {}
        Err(err) => writeln!(writer, "Error: {err}")?,
    }
    Ok(())
}

fn write_unicode_table<W: Write>(
    writer: &mut W,
    columns: &[String],
    rows: &[Vec<Value>],
) -> Result<()> {
    let formatted_rows: Vec<Vec<String>> = rows
        .iter()
        .map(|r| r.iter().map(ToString::to_string).collect())
        .collect();

    let mut widths: Vec<usize> = columns.iter().map(|c| c.chars().count()).collect();
    for row in &formatted_rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }

    let border = |left: &str, mid: &str, right: &str| -> String {
        let segs: Vec<String> = widths.iter().map(|&w| "─".repeat(w + 2)).collect();
        format!("{left}{}{right}", segs.join(mid))
    };

    writeln!(writer, "{}", border("┌", "┬", "┐"))?;
    let header_cells: Vec<String> = columns
        .iter()
        .enumerate()
        .map(|(i, c)| format!(" {:<width$} ", c, width = widths[i]))
        .collect();
    writeln!(writer, "│{}│", header_cells.join("│"))?;
    writeln!(writer, "{}", border("├", "┼", "┤"))?;

    for row in &formatted_rows {
        let cells: Vec<String> = row
            .iter()
            .enumerate()
            .map(|(i, c)| format!(" {:<width$} ", c, width = widths[i]))
            .collect();
        writeln!(writer, "│{}│", cells.join("│"))?;
    }

    writeln!(writer, "{}", border("└", "┴", "┘"))?;
    Ok(())
}

fn write_json_rows<W: Write>(
    writer: &mut W,
    columns: &[String],
    rows: &[Vec<Value>],
) -> Result<()> {
    writeln!(writer, "[")?;
    for (r_idx, row) in rows.iter().enumerate() {
        let pairs: Vec<String> = columns
            .iter()
            .zip(row.iter())
            .map(|(col, val)| format!("\"{}\": {}", escape_json_str(col), format_json_val(val)))
            .collect();
        let comma = if r_idx + 1 < rows.len() { "," } else { "" };
        writeln!(writer, "  {{{}}}{comma}", pairs.join(", "))?;
    }
    writeln!(writer, "]")?;
    Ok(())
}

fn format_json_val(val: &Value) -> String {
    match val {
        Value::Int(n) => n.to_string(),
        Value::Float(_) => val.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => "null".into(),
        Value::Text(s) => format!("\"{}\"", escape_json_str(s)),
    }
}

fn escape_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out
}

fn write_csv_rows<W: Write>(writer: &mut W, columns: &[String], rows: &[Vec<Value>]) -> Result<()> {
    let escape = |s: &str| {
        if s.contains([',', '"', '\n', '\r']) {
            format!("\"{}\"", s.replace('"', "\"\""))
        } else {
            s.to_string()
        }
    };
    let headers: Vec<String> = columns.iter().map(|c| escape(c)).collect();
    writeln!(writer, "{}", headers.join(","))?;
    for row in rows {
        let cells: Vec<String> = row
            .iter()
            .map(|v| match v {
                Value::Null => String::new(),
                other => escape(&other.to_string()),
            })
            .collect();
        writeln!(writer, "{}", cells.join(","))?;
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
        "CREATE" | "ALTER" | "INSERT" | "UPDATE" | "SELECT" | "DROP" | "SHOW" | "EXPLAIN"
        | "BEGIN" | "COMMIT" | "ROLLBACK" => true,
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
