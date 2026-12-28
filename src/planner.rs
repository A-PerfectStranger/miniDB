use std::collections::HashSet;

use crate::error::{DbError, Result};
use crate::parser::{BinaryOp, Expr, Literal, SelectColumns, Statement};
use crate::storage::{ColumnSchema, Row, TableSchema, TableStore, Value};

/// Expresión `WHERE` ya resuelta contra el esquema de la tabla.
///
/// En lugar de buscar columnas por nombre (`String`) en cada fila durante el escaneo,
/// el planificador traduce cada columna a su índice numérico (`usize`) una sola vez.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundExpr {
    Column(usize),
    Literal(Value),
    UnaryNot(Box<BoundExpr>),
    Binary {
        left: Box<BoundExpr>,
        op: BinaryOp,
        right: Box<BoundExpr>,
    },
}

/// Plan lógico de ejecución validado semánticamente contra el catálogo.
///
/// En la Fase 4 el planificador podrá elegir entre [`Plan::SeqScan`] y un nuevo
/// `Plan::IndexScan` cuando exista un índice B+ Tree utilizable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    CreateTable {
        name: String,
        columns: Vec<ColumnSchema>,
    },
    Insert {
        table_name: String,
        row: Row,
        primary_key_col: Option<usize>,
    },
    SeqScan {
        table_name: String,
        /// Pares `(índice_en_fila, nombre_para_cabecera)` en el orden proyectado.
        projection: Vec<(usize, String)>,
        filter: Option<BoundExpr>,
    },
    Delete {
        table_name: String,
        filter: Option<BoundExpr>,
    },
    DropTable {
        table_name: String,
    },
    ShowTables,
}

/// Planificador lógico que transforma un AST ([`Statement`]) en un [`Plan`] validado.
pub struct Planner;

impl Planner {
    pub fn plan(stmt: Statement, catalog: &TableStore) -> Result<Plan> {
        match stmt {
            Statement::CreateTable { name, columns } => Self::plan_create_table(name, columns, catalog),
            Statement::Insert {
                table,
                columns,
                values,
            } => Self::plan_insert(table, columns, values, catalog),
            Statement::Select {
                columns,
                table,
                filter,
            } => Self::plan_select(columns, table, filter, catalog),
            Statement::Delete { table, filter } => Self::plan_delete(table, filter, catalog),
            Statement::DropTable { name } => {
                let schema = require_table(catalog, &name)?;
                Ok(Plan::DropTable {
                    table_name: schema.name.clone(),
                })
            }
            Statement::ShowTables => Ok(Plan::ShowTables),
        }
    }

    fn plan_create_table(
        name: String,
        columns: Vec<crate::parser::ColumnDef>,
        catalog: &TableStore,
    ) -> Result<Plan> {
        if catalog.get_schema(&name).is_some() {
            return Err(DbError::ExecutionError(format!(
                "la tabla '{name}' ya existe"
            )));
        }
        if columns.is_empty() {
            return Err(DbError::ExecutionError(
                "una tabla debe tener al menos una columna".into(),
            ));
        }

        let mut seen = HashSet::new();
        let mut pk_count = 0usize;
        let mut schema_cols = Vec::with_capacity(columns.len());
        for col in columns {
            let key = col.name.to_ascii_lowercase();
            if !seen.insert(key) {
                return Err(DbError::ExecutionError(format!(
                    "columna duplicada '{}' en la tabla '{name}'",
                    col.name
                )));
            }
            if col.primary_key {
                pk_count += 1;
            }
            schema_cols.push(ColumnSchema::from(col));
        }

        if pk_count > 1 {
            return Err(DbError::ExecutionError(format!(
                "la tabla '{name}' solo puede tener una columna PRIMARY KEY"
            )));
        }

        Ok(Plan::CreateTable {
            name,
            columns: schema_cols,
        })
    }

    fn plan_insert(
        table: String,
        target_columns: Option<Vec<String>>,
        literals: Vec<Literal>,
        catalog: &TableStore,
    ) -> Result<Plan> {
        let schema = require_table(catalog, &table)?;
        let values: Vec<Value> = literals.into_iter().map(literal_to_value).collect();

        let ordered_values = match target_columns {
            None => {
                if values.len() != schema.columns.len() {
                    return Err(DbError::ExecutionError(format!(
                        "la tabla '{}' espera {} valores, pero se recibieron {}",
                        schema.name,
                        schema.columns.len(),
                        values.len()
                    )));
                }
                values
            }
            Some(col_names) => {
                if col_names.len() != values.len() {
                    return Err(DbError::ExecutionError(format!(
                        "se especificaron {} columnas pero {} valores",
                        col_names.len(),
                        values.len()
                    )));
                }
                let mut row_vals = vec![Value::Null; schema.columns.len()];
                let mut assigned = vec![false; schema.columns.len()];

                for (col_name, val) in col_names.into_iter().zip(values) {
                    let (idx, _) = schema.find_column(&col_name).ok_or_else(|| {
                        DbError::ExecutionError(format!(
                            "la columna '{col_name}' no existe en la tabla '{}'",
                            schema.name
                        ))
                    })?;
                    if assigned[idx] {
                        return Err(DbError::ExecutionError(format!(
                            "la columna '{col_name}' fue especificada más de una vez en INSERT"
                        )));
                    }
                    assigned[idx] = true;
                    row_vals[idx] = val;
                }
                row_vals
            }
        };

        let mut primary_key_col = None;
        for (idx, (val, col_schema)) in ordered_values.iter().zip(schema.columns.iter()).enumerate() {
            if !val.matches_type(col_schema.data_type) {
                return Err(DbError::ExecutionError(format!(
                    "tipo incompatible para la columna '{}': se esperaba {:?}, se recibió {}",
                    col_schema.name,
                    col_schema.data_type,
                    val.type_name()
                )));
            }
            if col_schema.primary_key {
                if matches!(val, Value::Null) {
                    return Err(DbError::ExecutionError(format!(
                        "la columna PRIMARY KEY '{}' no puede ser NULL",
                        col_schema.name
                    )));
                }
                primary_key_col = Some(idx);
            }
        }

        Ok(Plan::Insert {
            table_name: schema.name.clone(),
            row: Row::new(ordered_values),
            primary_key_col,
        })
    }

    fn plan_select(
        columns: SelectColumns,
        table: String,
        filter: Option<Expr>,
        catalog: &TableStore,
    ) -> Result<Plan> {
        let schema = require_table(catalog, &table)?;

        let projection = match columns {
            SelectColumns::All => schema
                .columns
                .iter()
                .enumerate()
                .map(|(i, col)| (i, col.name.clone()))
                .collect(),
            SelectColumns::Named(names) => {
                let mut proj = Vec::with_capacity(names.len());
                for name in names {
                    let (idx, col) = schema.find_column(&name).ok_or_else(|| {
                        DbError::ExecutionError(format!(
                            "la columna '{name}' no existe en la tabla '{}'",
                            schema.name
                        ))
                    })?;
                    proj.push((idx, col.name.clone()));
                }
                proj
            }
        };

        let bound_filter = filter.map(|expr| bind_expr(expr, schema)).transpose()?;

        Ok(Plan::SeqScan {
            table_name: schema.name.clone(),
            projection,
            filter: bound_filter,
        })
    }

    fn plan_delete(table: String, filter: Option<Expr>, catalog: &TableStore) -> Result<Plan> {
        let schema = require_table(catalog, &table)?;
        let bound_filter = filter.map(|expr| bind_expr(expr, schema)).transpose()?;
        Ok(Plan::Delete {
            table_name: schema.name.clone(),
            filter: bound_filter,
        })
    }
}

fn require_table<'a>(catalog: &'a TableStore, name: &str) -> Result<&'a TableSchema> {
    catalog
        .get_schema(name)
        .ok_or_else(|| DbError::ExecutionError(format!("la tabla '{name}' no existe")))
}

fn literal_to_value(lit: Literal) -> Value {
    match lit {
        Literal::Int(n) => Value::Int(n),
        Literal::Text(s) => Value::Text(s),
        Literal::Bool(b) => Value::Bool(b),
        Literal::Null => Value::Null,
    }
}

fn bind_expr(expr: Expr, schema: &TableSchema) -> Result<BoundExpr> {
    match expr {
        Expr::Column(name) => {
            let (idx, _) = schema.find_column(&name).ok_or_else(|| {
                DbError::ExecutionError(format!(
                    "la columna '{name}' no existe en la tabla '{}'",
                    schema.name
                ))
            })?;
            Ok(BoundExpr::Column(idx))
        }
        Expr::Literal(lit) => Ok(BoundExpr::Literal(literal_to_value(lit))),
        Expr::UnaryNot(inner) => Ok(BoundExpr::UnaryNot(Box::new(bind_expr(*inner, schema)?))),
        Expr::Binary { left, op, right } => Ok(BoundExpr::Binary {
            left: Box::new(bind_expr(*left, schema)?),
            op,
            right: Box::new(bind_expr(*right, schema)?),
        }),
    }
}
