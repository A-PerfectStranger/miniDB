use std::cmp::Ordering;
use std::path::Path;

use crate::command::Command;
use crate::error::{DbError, Result};
use crate::parser::{BinaryOp, Parser};
use crate::planner::{BoundExpr, BoundOrderBy, Plan, Planner};
use crate::storage::{Database, Row, Value};

/// Resultado estructurado que produce el motor al ejecutar un comando o consulta SQL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutionResult {
    /// Operación completada con éxito (`SET`, `CREATE TABLE`, `CREATE INDEX`, `INSERT`, `DROP TABLE`).
    Ok,
    /// Resultado de una lectura KV (`GET`): `Some(valor)` o `None` si no existe.
    Value(Option<String>),
    /// Resultado de un borrado KV (`DELETE <clave>`): `true` si la clave existía.
    Deleted(bool),
    /// Resultado tabular de una consulta `SELECT`.
    QueryResult {
        columns: Vec<String>,
        rows: Vec<Vec<Value>>,
    },
    /// Número de filas afectadas por una sentencia SQL `DELETE FROM`.
    RowsAffected(usize),
    /// Listado de tablas existentes (`SHOW TABLES`).
    TableList(Vec<String>),
    /// Descripción textual del plan elegido por el planificador (`EXPLAIN`).
    Explain(String),
    /// Señal de cierre de sesión (`EXIT`).
    Exit,
    /// Línea vacía; no genera salida.
    NoOp,
}

/// Motor de ejecución unificado de `miniDB` (KV + SQL + Índices B+ Tree).
#[derive(Debug, Default)]
pub struct Executor {
    db: Database,
}

impl Executor {
    /// Crea un ejecutor respaldado por una base de datos en memoria.
    pub fn new() -> Self {
        Self {
            db: Database::in_memory(),
        }
    }

    /// Crea un ejecutor respaldado por un archivo `.db` persistente en disco.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Ok(Self {
            db: Database::open(path)?,
        })
    }

    /// Crea un ejecutor persistente con una capacidad personalizada para el Buffer Pool LRU.
    pub fn open_with_cache_capacity(path: impl AsRef<Path>, cache_capacity: usize) -> Result<Self> {
        Ok(Self {
            db: Database::open_with_cache_capacity(path, cache_capacity)?,
        })
    }

    /// Ejecuta un comando KV/meta de las Fases 1–2 (`SET`, `GET`, `DELETE`, `EXIT`).
    pub fn execute(&mut self, command: Command) -> Result<ExecutionResult> {
        match command {
            Command::Set { key, value } => {
                self.db.kv_set(key, value)?;
                Ok(ExecutionResult::Ok)
            }
            Command::Get { key } => {
                let value = self.db.kv_get(&key)?;
                Ok(ExecutionResult::Value(value))
            }
            Command::Delete { key } => {
                let removed = self.db.kv_delete(&key)?;
                Ok(ExecutionResult::Deleted(removed))
            }
            Command::Exit => Ok(ExecutionResult::Exit),
            Command::Empty => Ok(ExecutionResult::NoOp),
        }
    }

    /// Ejecuta una consulta SQL completa recorriendo todo el pipeline:
    /// `Lexer -> Parser -> Planner -> Executor -> Storage / B+ Tree`.
    pub fn execute_sql(&mut self, sql: &str) -> Result<ExecutionResult> {
        let stmt = Parser::parse_sql(sql)?;
        let plan = Planner::plan(stmt, self.db.catalog())?;
        self.execute_plan(plan)
    }

    /// Ejecuta un [`Plan`] ya validado por el planificador.
    pub fn execute_plan(&mut self, plan: Plan) -> Result<ExecutionResult> {
        match plan {
            Plan::CreateTable { name, columns } => {
                self.db.create_table(name, columns)?;
                Ok(ExecutionResult::Ok)
            }
            Plan::CreateIndex {
                name,
                table_name,
                column_index,
            } => {
                self.db.create_index(name, &table_name, column_index)?;
                Ok(ExecutionResult::Ok)
            }
            Plan::Insert {
                table_name,
                row,
                primary_key_col,
                primary_key_index_root,
            } => {
                if let Some(pk_idx) = primary_key_col {
                    let pk_val = &row.values[pk_idx];
                    let duplicate = match (pk_val, primary_key_index_root) {
                        // Verificación O(log N) usando el B+ Tree automático de la PK.
                        (Value::Int(k), Some(root_page)) => {
                            self.db.index_contains_key(root_page, *k)?
                        }
                        // Fallback para PK de tipo TEXT/BOOL.
                        _ => {
                            let existing = self.db.scan_table(&table_name)?;
                            existing.iter().any(|(_, r)| &r.values[pk_idx] == pk_val)
                        }
                    };
                    if duplicate {
                        return Err(DbError::ExecutionError(format!(
                            "violación de PRIMARY KEY en '{table_name}': el valor {pk_val} ya existe"
                        )));
                    }
                }
                self.db.insert_row(&table_name, &row)?;
                Ok(ExecutionResult::Ok)
            }
            Plan::SeqScan {
                table_name,
                projection,
                filter,
                order_by,
                limit,
            } => {
                let candidates = self.db.scan_table(&table_name)?;
                finish_select(candidates, projection, filter.as_ref(), order_by, limit)
            }
            Plan::IndexScan {
                root_page,
                range,
                projection,
                residual_filter,
                order_by,
                limit,
                ..
            } => {
                let candidates = self.db.index_scan(root_page, range)?;
                finish_select(
                    candidates,
                    projection,
                    residual_filter.as_ref(),
                    order_by,
                    limit,
                )
            }
            Plan::Delete { table_name, filter } => {
                let scanned = self.db.scan_table(&table_name)?;
                let mut to_delete = Vec::new();
                for (rid, row) in scanned {
                    let matches = match &filter {
                        Some(expr) => eval_predicate(expr, &row)?,
                        None => true,
                    };
                    if matches {
                        to_delete.push(rid);
                    }
                }
                let deleted = self.db.delete_rows(&table_name, &to_delete)?;
                Ok(ExecutionResult::RowsAffected(deleted))
            }
            Plan::DropTable { table_name } => {
                self.db.drop_table(&table_name)?;
                Ok(ExecutionResult::Ok)
            }
            Plan::ShowTables => Ok(ExecutionResult::TableList(self.db.table_names())),
            Plan::Begin => {
                self.db.begin_transaction()?;
                Ok(ExecutionResult::Ok)
            }
            Plan::Commit => {
                self.db.commit_transaction()?;
                Ok(ExecutionResult::Ok)
            }
            Plan::Rollback => {
                self.db.rollback_transaction()?;
                Ok(ExecutionResult::Ok)
            }
            Plan::Explain(inner) => Ok(ExecutionResult::Explain(inner.describe())),
        }
    }

    /// Expone acceso de solo lectura a la base de datos subyacente (útil para pruebas/benchmarks).
    pub fn database(&self) -> &Database {
        &self.db
    }

    /// Expone acceso mutable a la base de datos subyacente (útil para pruebas de crash recovery).
    pub fn database_mut(&mut self) -> &mut Database {
        &mut self.db
    }
}

/// Filtra, ordena (`ORDER BY`), trunca (`LIMIT`) y proyecta las filas candidatas.
///
/// Ordenamos las filas completas *antes* de proyectar para que `SELECT name FROM users ORDER BY age DESC`
/// funcione correctamente incluso cuando la columna de ordenamiento no está en `SELECT`.
fn finish_select(
    candidates: Vec<(crate::storage::RecordId, Row)>,
    projection: Vec<(usize, String)>,
    filter: Option<&BoundExpr>,
    order_by: Option<BoundOrderBy>,
    limit: Option<usize>,
) -> Result<ExecutionResult> {
    let mut matched_rows = Vec::new();
    for (_, row) in candidates {
        let passes = match filter {
            Some(expr) => eval_predicate(expr, &row)?,
            None => true,
        };
        if passes {
            matched_rows.push(row);
        }
    }

    if let Some(ord) = order_by {
        matched_rows.sort_by(|a, b| {
            compare_for_sort(
                &a.values[ord.column_index],
                &b.values[ord.column_index],
                ord.ascending,
            )
        });
    }

    if let Some(max_rows) = limit {
        matched_rows.truncate(max_rows);
    }

    let columns: Vec<String> = projection.iter().map(|(_, name)| name.clone()).collect();
    let out_rows: Vec<Vec<Value>> = matched_rows
        .into_iter()
        .map(|row| {
            projection
                .iter()
                .map(|(idx, _)| row.values[*idx].clone())
                .collect()
        })
        .collect();

    Ok(ExecutionResult::QueryResult {
        columns,
        rows: out_rows,
    })
}

/// Compara dos valores para `ORDER BY` ubicando `NULL` consistentemente al final (`NULLS LAST`).
fn compare_for_sort(a: &Value, b: &Value, ascending: bool) -> Ordering {
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Greater,
        (_, Value::Null) => Ordering::Less,
        (Value::Int(x), Value::Int(y)) => {
            if ascending {
                x.cmp(y)
            } else {
                y.cmp(x)
            }
        }
        (Value::Text(x), Value::Text(y)) => {
            if ascending {
                x.cmp(y)
            } else {
                y.cmp(x)
            }
        }
        (Value::Bool(x), Value::Bool(y)) => {
            if ascending {
                x.cmp(y)
            } else {
                y.cmp(x)
            }
        }
        _ => Ordering::Equal,
    }
}

fn eval_predicate(expr: &BoundExpr, row: &Row) -> Result<bool> {
    match eval_expr(expr, row)? {
        Value::Bool(b) => Ok(b),
        Value::Null => Ok(false),
        other => Err(DbError::ExecutionError(format!(
            "la cláusula WHERE debe evaluar a un booleano, no a {}",
            other.type_name()
        ))),
    }
}

fn eval_expr(expr: &BoundExpr, row: &Row) -> Result<Value> {
    match expr {
        BoundExpr::Column(idx) => Ok(row.values[*idx].clone()),
        BoundExpr::Literal(val) => Ok(val.clone()),
        BoundExpr::UnaryNot(inner) => match eval_expr(inner, row)? {
            Value::Bool(b) => Ok(Value::Bool(!b)),
            Value::Null => Ok(Value::Null),
            other => Err(DbError::ExecutionError(format!(
                "el operador NOT requiere un booleano, se recibió {}",
                other.type_name()
            ))),
        },
        BoundExpr::Binary { left, op, right } => match op {
            BinaryOp::And => {
                let lhs = eval_predicate(left, row)?;
                if !lhs {
                    return Ok(Value::Bool(false));
                }
                Ok(Value::Bool(eval_predicate(right, row)?))
            }
            BinaryOp::Or => {
                let lhs = eval_predicate(left, row)?;
                if lhs {
                    return Ok(Value::Bool(true));
                }
                Ok(Value::Bool(eval_predicate(right, row)?))
            }
            _ => {
                let lval = eval_expr(left, row)?;
                let rval = eval_expr(right, row)?;
                compare_values(&lval, *op, &rval)
            }
        },
    }
}

fn compare_values(left: &Value, op: BinaryOp, right: &Value) -> Result<Value> {
    if matches!(left, Value::Null) || matches!(right, Value::Null) {
        return Ok(Value::Null);
    }

    let ordering = match (left, right) {
        (Value::Int(a), Value::Int(b)) => a.cmp(b),
        (Value::Text(a), Value::Text(b)) => a.cmp(b),
        (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
        _ => {
            return Err(DbError::ExecutionError(format!(
                "no se pueden comparar valores de tipos distintos: {} y {}",
                left.type_name(),
                right.type_name()
            )));
        }
    };

    let matched = match op {
        BinaryOp::Eq => ordering == Ordering::Equal,
        BinaryOp::NotEq => ordering != Ordering::Equal,
        BinaryOp::Lt => ordering == Ordering::Less,
        BinaryOp::LtEq => ordering != Ordering::Greater,
        BinaryOp::Gt => ordering == Ordering::Greater,
        BinaryOp::GtEq => ordering != Ordering::Less,
        BinaryOp::And | BinaryOp::Or => unreachable!(),
    };
    Ok(Value::Bool(matched))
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

    #[test]
    fn executes_sql_create_insert_select_where() {
        let mut executor = Executor::new();

        assert_eq!(
            executor
                .execute_sql("CREATE TABLE users (id INT, name TEXT, age INT);")
                .unwrap(),
            ExecutionResult::Ok
        );
        assert_eq!(
            executor
                .execute_sql("INSERT INTO users VALUES (1, 'Carlos', 22);")
                .unwrap(),
            ExecutionResult::Ok
        );
        assert_eq!(
            executor
                .execute_sql("INSERT INTO users VALUES (2, 'Laura', 25);")
                .unwrap(),
            ExecutionResult::Ok
        );

        let result = executor
            .execute_sql("SELECT * FROM users WHERE age > 23;")
            .unwrap();
        assert_eq!(
            result,
            ExecutionResult::QueryResult {
                columns: vec!["id".into(), "name".into(), "age".into()],
                rows: vec![vec![
                    Value::Int(2),
                    Value::Text("Laura".into()),
                    Value::Int(25),
                ]],
            }
        );
    }
}
