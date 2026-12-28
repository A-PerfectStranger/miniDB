use std::collections::HashSet;
use std::fs;
use std::io::{BufWriter, Write};
use std::path::Path;

use crate::error::{DbError, Result};
use crate::parser::DataType;
use crate::storage::{Database, Row, Value};

/// Exporta todas las filas de `table_name` a un archivo CSV estándar (RFC 4180).
/// Devuelve la cantidad de filas exportadas (sin contar la cabecera).
pub fn export_table_to_csv(
    db: &mut Database,
    table_name: &str,
    csv_path: impl AsRef<Path>,
) -> Result<usize> {
    let schema = db
        .catalog()
        .get_schema(table_name)
        .ok_or_else(|| DbError::ExecutionError(format!("la tabla '{table_name}' no existe")))?
        .clone();

    let mut count = 0;
    let file = crate::files::private_options()
        .create_new(true)
        .open(csv_path)?;
    let mut writer = BufWriter::new(file);

    // Cabecera CSV
    let headers: Vec<String> = schema
        .columns
        .iter()
        .map(|c| escape_csv_field(&c.name))
        .collect();
    writeln!(writer, "{}", headers.join(","))?;

    db.visit_table(&schema.name, |_, row| {
        let fields: Vec<String> = row
            .values
            .iter()
            .map(|v| match v {
                Value::Null => String::new(),
                other => escape_csv_field(&other.to_string()),
            })
            .collect();
        writeln!(writer, "{}", fields.join(","))?;
        count += 1;
        Ok(true)
    })?;
    writer.flush()?;
    Ok(count)
}

/// Importa filas desde un archivo CSV estándar (RFC 4180) hacia `table_name`.
///
/// - Detecta automáticamente si la primera fila es una cabecera con los nombres de columnas.
/// - Envuelve la importación completa en una transacción atómica (si no había una ya activa):
///   si cualquier fila falla validación o viola `PRIMARY KEY`, revierte todo limpiamente.
pub fn import_csv_into_table(
    db: &mut Database,
    csv_path: impl AsRef<Path>,
    table_name: &str,
) -> Result<usize> {
    let schema = db
        .catalog()
        .get_schema(table_name)
        .ok_or_else(|| DbError::ExecutionError(format!("la tabla '{table_name}' no existe")))?
        .clone();

    let content = fs::read_to_string(csv_path)?;
    let records = parse_csv(&content)?;
    if records.is_empty() {
        return Ok(0);
    }

    // Detectar cabecera si coincide con los nombres de las columnas de la tabla.
    let start_idx = if records[0].len() == schema.columns.len()
        && records[0]
            .iter()
            .zip(schema.columns.iter())
            .all(|(cell, col)| cell.trim().eq_ignore_ascii_case(&col.name))
    {
        1
    } else {
        0
    };

    // Preparar set de PK existentes para validar unicidad antes/durante la inserción masiva.
    let pk_col = schema.columns.iter().position(|c| c.primary_key);
    let mut existing_pks: HashSet<Value> = HashSet::new();
    if let Some(pk_idx) = pk_col {
        db.visit_table(&schema.name, |_, mut row| {
            existing_pks.insert(row.values.swap_remove(pk_idx));
            Ok(true)
        })?;
    }

    let mut parsed_rows = Vec::with_capacity(records.len().saturating_sub(start_idx));
    for (offset, fields) in records[start_idx..].iter().enumerate() {
        let line_no = start_idx + offset + 1;
        if fields.len() != schema.columns.len() {
            return Err(DbError::ExecutionError(format!(
                "CSV línea {line_no}: se esperaban {} columnas para '{}', se encontraron {}",
                schema.columns.len(),
                schema.name,
                fields.len()
            )));
        }

        let mut values = Vec::with_capacity(schema.columns.len());
        for (col_idx, (raw, col)) in fields.iter().zip(schema.columns.iter()).enumerate() {
            let val = parse_csv_value(raw, col.data_type, &col.name, line_no)?;
            if col.primary_key {
                if matches!(val, Value::Null) {
                    return Err(DbError::ExecutionError(format!(
                        "CSV línea {line_no}: la columna PRIMARY KEY '{}' no puede ser vacía/NULL",
                        col.name
                    )));
                }
                if !existing_pks.insert(val.clone()) {
                    return Err(DbError::ExecutionError(format!(
                        "CSV línea {line_no}: PRIMARY KEY duplicada ({val}) en columna '{}'",
                        schema.columns[col_idx].name
                    )));
                }
            }
            values.push(val);
        }
        parsed_rows.push(Row::new(values));
    }

    let managed_tx = !db.in_transaction();
    if managed_tx {
        db.begin_transaction()?;
    }

    for row in &parsed_rows {
        if let Err(err) = db.insert_row(&schema.name, row) {
            if managed_tx {
                let _ = db.rollback_transaction();
            }
            return Err(err);
        }
    }

    if managed_tx {
        db.commit_transaction()?;
    }

    Ok(parsed_rows.len())
}

fn parse_csv_value(
    raw: &str,
    data_type: DataType,
    col_name: &str,
    line_no: usize,
) -> Result<Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("NULL") {
        return Ok(Value::Null);
    }

    match data_type {
        DataType::Int => trimmed.parse::<i64>().map(Value::Int).map_err(|_| {
            DbError::ExecutionError(format!(
                "CSV línea {line_no}: valor '{trimmed}' inválido para columna INT '{col_name}'"
            ))
        }),
        DataType::Bool => match trimmed.to_ascii_lowercase().as_str() {
            "true" | "1" => Ok(Value::Bool(true)),
            "false" | "0" => Ok(Value::Bool(false)),
            _ => Err(DbError::ExecutionError(format!(
                "CSV línea {line_no}: valor '{trimmed}' inválido para columna BOOL '{col_name}'"
            ))),
        },
        DataType::Text => Ok(Value::Text(raw.to_string())),
    }
}

fn escape_csv_field(field: &str) -> String {
    if field.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_string()
    }
}

/// Parser CSV compatible con RFC 4180 (comillas dobles, escapes `""`, saltos `\r\n` y `\n`).
pub fn parse_csv(input: &str) -> Result<Vec<Vec<String>>> {
    let mut rows = Vec::new();
    let mut current_row = Vec::new();
    let mut field = String::new();
    let mut chars = input.chars().peekable();
    let mut in_quotes = false;
    let mut field_started = false;

    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(ch);
            }
            continue;
        }

        match ch {
            '"' if !field_started && field.is_empty() => {
                in_quotes = true;
                field_started = true;
            }
            ',' => {
                current_row.push(std::mem::take(&mut field));
                field_started = false;
            }
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                if !current_row.is_empty() || field_started || !field.is_empty() {
                    current_row.push(std::mem::take(&mut field));
                    rows.push(std::mem::take(&mut current_row));
                }
                field_started = false;
            }
            '\n' => {
                if !current_row.is_empty() || field_started || !field.is_empty() {
                    current_row.push(std::mem::take(&mut field));
                    rows.push(std::mem::take(&mut current_row));
                }
                field_started = false;
            }
            other => {
                field.push(other);
                field_started = true;
            }
        }
    }

    if in_quotes {
        return Err(DbError::SyntaxError(
            "archivo CSV inválido: campo entre comillas sin cerrar".into(),
        ));
    }

    if !current_row.is_empty() || field_started || !field.is_empty() {
        current_row.push(field);
        rows.push(current_row);
    }

    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rfc4180_quoted_commas_and_escaped_quotes() {
        let csv = "id,name,bio\n1,\"Pérez, Carlos\",\"Dijo \"\"hola\"\"\"\n2,Laura,\n";
        let parsed = parse_csv(csv).unwrap();
        assert_eq!(
            parsed,
            vec![
                vec!["id", "name", "bio"],
                vec!["1", "Pérez, Carlos", "Dijo \"hola\""],
                vec!["2", "Laura", ""],
            ]
        );
    }
}
