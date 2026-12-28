use std::collections::{HashMap, HashSet};

use crate::error::{DbError, Result};
use crate::index::KeyRange;
use crate::parser::{BinaryOp, DataType, Expr, Literal, OrderByClause, SelectColumns, Statement};
use crate::storage::{ColumnSchema, PageId, Row, TableSchema, TableStore, Value};

/// Expresión `WHERE` ya resuelta contra el esquema de la tabla.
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

/// Cláusula `ORDER BY` resuelta al índice exacto de columna.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundOrderBy {
    pub column_index: usize,
    pub column_name: String,
    pub ascending: bool,
}

/// Plan lógico/físico de ejecución validado semánticamente contra el catálogo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    CreateTable {
        name: String,
        columns: Vec<ColumnSchema>,
    },
    CreateIndex {
        name: String,
        table_name: String,
        column_index: usize,
    },
    Insert {
        table_name: String,
        row: Row,
        primary_key_col: Option<usize>,
        primary_key_index_root: Option<PageId>,
    },
    /// Escaneo secuencial completo de todas las páginas de la tabla.
    SeqScan {
        table_name: String,
        projection: Vec<(usize, String)>,
        filter: Option<BoundExpr>,
        order_by: Option<BoundOrderBy>,
        limit: Option<usize>,
    },
    /// Escaneo acelerado por un índice B+ Tree (`O(log N + k)`).
    IndexScan {
        table_name: String,
        index_name: String,
        root_page: PageId,
        range: KeyRange,
        projection: Vec<(usize, String)>,
        residual_filter: Option<BoundExpr>,
        order_by: Option<BoundOrderBy>,
        limit: Option<usize>,
    },
    Delete {
        table_name: String,
        filter: Option<BoundExpr>,
    },
    DropTable {
        table_name: String,
    },
    ShowTables,
    Begin,
    Commit,
    Rollback,
    Explain(Box<Plan>),
}

impl Plan {
    /// Produce una descripción legible del plan de ejecución para `EXPLAIN`.
    pub fn describe(&self) -> String {
        match self {
            Plan::SeqScan {
                table_name,
                filter,
                order_by,
                limit,
                ..
            } => {
                let mut parts = vec![format!("SeqScan(table={table_name})")];
                if filter.is_some() {
                    parts.push("Filter".into());
                }
                if let Some(ord) = order_by {
                    let dir = if ord.ascending { "ASC" } else { "DESC" };
                    parts.push(format!("Sort({} {dir})", ord.column_name));
                }
                if let Some(n) = limit {
                    parts.push(format!("Limit({n})"));
                }
                parts.join(" -> ")
            }
            Plan::IndexScan {
                table_name,
                index_name,
                range,
                order_by,
                limit,
                ..
            } => {
                let lo = match range.min {
                    Some((v, true)) => format!("[{v}"),
                    Some((v, false)) => format!("({v}"),
                    None => "(-inf".into(),
                };
                let hi = match range.max {
                    Some((v, true)) => format!("{v}]"),
                    Some((v, false)) => format!("{v})"),
                    None => "+inf)".into(),
                };
                let mut parts = vec![format!(
                    "IndexScan(table={table_name}, index={index_name}, range={lo}, {hi})"
                )];
                if let Some(ord) = order_by {
                    let dir = if ord.ascending { "ASC" } else { "DESC" };
                    parts.push(format!("Sort({} {dir})", ord.column_name));
                }
                if let Some(n) = limit {
                    parts.push(format!("Limit({n})"));
                }
                parts.join(" -> ")
            }
            Plan::Delete { table_name, .. } => format!("Delete(table={table_name})"),
            Plan::Insert { table_name, .. } => format!("Insert(table={table_name})"),
            Plan::CreateTable { name, .. } => format!("CreateTable({name})"),
            Plan::CreateIndex {
                name, table_name, ..
            } => format!("CreateIndex({name} ON {table_name})"),
            Plan::DropTable { table_name } => format!("DropTable({table_name})"),
            Plan::ShowTables => "ShowTables".into(),
            Plan::Begin => "BeginTransaction".into(),
            Plan::Commit => "CommitTransaction".into(),
            Plan::Rollback => "RollbackTransaction".into(),
            Plan::Explain(inner) => inner.describe(),
        }
    }
}

/// Planificador lógico/físico que transforma un AST ([`Statement`]) en un [`Plan`].
pub struct Planner;

impl Planner {
    pub fn plan(stmt: Statement, catalog: &TableStore) -> Result<Plan> {
        match stmt {
            Statement::CreateTable { name, columns } => {
                Self::plan_create_table(name, columns, catalog)
            }
            Statement::CreateIndex {
                name,
                table,
                column,
            } => Self::plan_create_index(name, table, column, catalog),
            Statement::Insert {
                table,
                columns,
                values,
            } => Self::plan_insert(table, columns, values, catalog),
            Statement::Select {
                columns,
                table,
                filter,
                order_by,
                limit,
            } => Self::plan_select(columns, table, filter, order_by, limit, catalog),
            Statement::Delete { table, filter } => Self::plan_delete(table, filter, catalog),
            Statement::DropTable { name } => {
                let schema = require_table(catalog, &name)?;
                Ok(Plan::DropTable {
                    table_name: schema.name.clone(),
                })
            }
            Statement::ShowTables => Ok(Plan::ShowTables),
            Statement::Begin => Ok(Plan::Begin),
            Statement::Commit => Ok(Plan::Commit),
            Statement::Rollback => Ok(Plan::Rollback),
            Statement::Explain(inner) => {
                let inner_plan = Self::plan(*inner, catalog)?;
                Ok(Plan::Explain(Box::new(inner_plan)))
            }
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

    fn plan_create_index(
        name: String,
        table: String,
        column: String,
        catalog: &TableStore,
    ) -> Result<Plan> {
        if catalog.has_index_named(&name) {
            return Err(DbError::ExecutionError(format!(
                "el índice '{name}' ya existe"
            )));
        }
        let schema = require_table(catalog, &table)?;
        let (col_idx, col_schema) = schema.find_column(&column).ok_or_else(|| {
            DbError::ExecutionError(format!(
                "la columna '{column}' no existe en la tabla '{}'",
                schema.name
            ))
        })?;
        if col_schema.data_type != DataType::Int {
            return Err(DbError::ExecutionError(format!(
                "los índices B+ Tree solo soportan columnas INT (la columna '{}' es {:?})",
                col_schema.name, col_schema.data_type
            )));
        }
        if schema.find_index_for_column(col_idx).is_some() {
            return Err(DbError::ExecutionError(format!(
                "la columna '{}' de la tabla '{}' ya está indexada",
                col_schema.name, schema.name
            )));
        }

        Ok(Plan::CreateIndex {
            name,
            table_name: schema.name.clone(),
            column_index: col_idx,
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
        let mut primary_key_index_root = None;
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
                primary_key_index_root = schema
                    .find_index_for_column(idx)
                    .map(|idx_schema| idx_schema.root_page);
            }
        }

        Ok(Plan::Insert {
            table_name: schema.name.clone(),
            row: Row::new(ordered_values),
            primary_key_col,
            primary_key_index_root,
        })
    }

    fn plan_select(
        columns: SelectColumns,
        table: String,
        filter: Option<Expr>,
        order_by: Option<OrderByClause>,
        limit: Option<usize>,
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

        let bound_order_by = order_by
            .map(|ord| {
                let (idx, col) = schema.find_column(&ord.column).ok_or_else(|| {
                    DbError::ExecutionError(format!(
                        "la columna '{}' de ORDER BY no existe en la tabla '{}'",
                        ord.column, schema.name
                    ))
                })?;
                Ok::<_, DbError>(BoundOrderBy {
                    column_index: idx,
                    column_name: col.name.clone(),
                    ascending: ord.ascending,
                })
            })
            .transpose()?;

        // Optimización del planificador: si el filtro `WHERE` restringe una columna
        // indexada con un B+ Tree (por igualdad o rango), elegimos `IndexScan`.
        if let Some(ref expr) = bound_filter
            && let Some((idx_schema, range)) = choose_best_index(schema, expr)
        {
            return Ok(Plan::IndexScan {
                table_name: schema.name.clone(),
                index_name: idx_schema.name.clone(),
                root_page: idx_schema.root_page,
                range,
                projection,
                residual_filter: bound_filter,
                order_by: bound_order_by,
                limit,
            });
        }

        Ok(Plan::SeqScan {
            table_name: schema.name.clone(),
            projection,
            filter: bound_filter,
            order_by: bound_order_by,
            limit,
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

/// Analiza las conjunciones `AND` del predicado `WHERE` para extraer cotas sobre
/// columnas `INT` indexadas y elegir el mejor índice B+ Tree disponible.
fn choose_best_index<'a>(
    schema: &'a TableSchema,
    filter: &BoundExpr,
) -> Option<(&'a crate::storage::IndexSchema, KeyRange)> {
    if schema.indexes.is_empty() {
        return None;
    }

    let mut conjuncts = Vec::new();
    collect_and_conjuncts(filter, &mut conjuncts);

    let mut bounds_by_col: HashMap<usize, KeyRange> = HashMap::new();
    for expr in conjuncts {
        let Some((col_idx, op, val)) = extract_int_comparison(expr) else {
            continue;
        };
        if schema.find_index_for_column(col_idx).is_none() {
            continue;
        }
        let range = bounds_by_col.entry(col_idx).or_insert(KeyRange {
            min: None,
            max: None,
        });
        tighten_range(range, op, val);
    }

    // Preferimos búsqueda puntual (`min == max`) sobre búsquedas por rango abierto.
    let mut best: Option<(&crate::storage::IndexSchema, KeyRange, u8)> = None;
    for (col_idx, range) in bounds_by_col {
        if range.min.is_none() && range.max.is_none() {
            continue;
        }
        let idx_schema = schema.find_index_for_column(col_idx)?;
        let priority = match (range.min, range.max) {
            (Some((lo, true)), Some((hi, true))) if lo == hi => 3, // Igualdad exacta `=`
            (Some(_), Some(_)) => 2,                               // Rango acotado por ambos lados
            _ => 1,                                                // Rango semi-abierto (`>`, `<`)
        };
        if best.is_none_or(|(_, _, best_prio)| priority > best_prio) {
            best = Some((idx_schema, range, priority));
        }
    }

    best.map(|(idx, range, _)| (idx, range))
}

fn collect_and_conjuncts<'a>(expr: &'a BoundExpr, out: &mut Vec<&'a BoundExpr>) {
    match expr {
        BoundExpr::Binary {
            left,
            op: BinaryOp::And,
            right,
        } => {
            collect_and_conjuncts(left, out);
            collect_and_conjuncts(right, out);
        }
        other => out.push(other),
    }
}

fn extract_int_comparison(expr: &BoundExpr) -> Option<(usize, BinaryOp, i64)> {
    let BoundExpr::Binary { left, op, right } = expr else {
        return None;
    };
    if !matches!(
        op,
        BinaryOp::Eq | BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq
    ) {
        return None;
    }

    match (left.as_ref(), right.as_ref()) {
        (BoundExpr::Column(col), BoundExpr::Literal(Value::Int(val))) => Some((*col, *op, *val)),
        (BoundExpr::Literal(Value::Int(val)), BoundExpr::Column(col)) => {
            let flipped = match op {
                BinaryOp::Eq => BinaryOp::Eq,
                BinaryOp::Lt => BinaryOp::Gt,
                BinaryOp::LtEq => BinaryOp::GtEq,
                BinaryOp::Gt => BinaryOp::Lt,
                BinaryOp::GtEq => BinaryOp::LtEq,
                _ => return None,
            };
            Some((*col, flipped, *val))
        }
        _ => None,
    }
}

fn tighten_range(range: &mut KeyRange, op: BinaryOp, val: i64) {
    match op {
        BinaryOp::Eq => {
            tighten_min(range, val, true);
            tighten_max(range, val, true);
        }
        BinaryOp::Gt => tighten_min(range, val, false),
        BinaryOp::GtEq => tighten_min(range, val, true),
        BinaryOp::Lt => tighten_max(range, val, false),
        BinaryOp::LtEq => tighten_max(range, val, true),
        _ => {}
    }
}

fn tighten_min(range: &mut KeyRange, val: i64, inclusive: bool) {
    range.min = match range.min {
        None => Some((val, inclusive)),
        Some((cur, cur_inc)) => {
            if val > cur || (val == cur && !inclusive && cur_inc) {
                Some((val, inclusive))
            } else {
                Some((cur, cur_inc))
            }
        }
    };
}

fn tighten_max(range: &mut KeyRange, val: i64, inclusive: bool) {
    range.max = match range.max {
        None => Some((val, inclusive)),
        Some((cur, cur_inc)) => {
            if val < cur || (val == cur && !inclusive && cur_inc) {
                Some((val, inclusive))
            } else {
                Some((cur, cur_inc))
            }
        }
    };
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
