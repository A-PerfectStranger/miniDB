use std::collections::{BTreeMap, HashSet};

use crate::error::{DbError, Result};
use crate::index::KeyRange;
use crate::parser::{
    AggFunc, BinaryOp, ColumnDef, ColumnRef, DataType, Expr, JoinKind, Literal, SelectItem,
    SelectStmt, Statement,
};
use crate::storage::{ColumnSchema, PageId, Row, TableSchema, TableStore, Value};

/// Expresión `WHERE` ya resuelta contra el esquema de la tabla (o del JOIN).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundExpr {
    Column(usize),
    Literal(Value),
    IsNull {
        expr: Box<BoundExpr>,
        negated: bool,
    },
    Between {
        expr: Box<BoundExpr>,
        low: Box<BoundExpr>,
        high: Box<BoundExpr>,
        negated: bool,
    },
    UnaryNot(Box<BoundExpr>),
    Binary {
        left: Box<BoundExpr>,
        op: BinaryOp,
        right: Box<BoundExpr>,
    },
}

/// Expresión `HAVING` evaluable sobre cada grupo agregado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundHavingExpr {
    GroupKey,
    Aggregate(BoundAggOp),
    Literal(Value),
    IsNull {
        expr: Box<BoundHavingExpr>,
        negated: bool,
    },
    Between {
        expr: Box<BoundHavingExpr>,
        low: Box<BoundHavingExpr>,
        high: Box<BoundHavingExpr>,
        negated: bool,
    },
    UnaryNot(Box<BoundHavingExpr>),
    Binary {
        left: Box<BoundHavingExpr>,
        op: BinaryOp,
        right: Box<BoundHavingExpr>,
    },
}

/// Cláusula `ORDER BY` resuelta al índice exacto de columna.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundOrderBy {
    pub column_index: usize,
    pub column_name: String,
    pub ascending: bool,
}

/// Operación de agregación ya resuelta a índices de columna.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundAggOp {
    CountStar,
    Count(usize),
    Sum(usize),
    Avg(usize),
    Min(usize),
    Max(usize),
}

/// Elemento proyectado en una consulta con agregaciones (`COUNT`/`SUM`/`AVG`/`MIN`/`MAX`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundAggItem {
    /// Columna de agrupación (`GROUP BY`).
    GroupKey { column_index: usize, header: String },
    /// Función agregada.
    Aggregate { op: BoundAggOp, header: String },
}

/// Plan de fuente de filas antes de proyección, agregación, ordenamiento o límite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanPlan {
    SeqScan {
        table_name: String,
        filter: Option<BoundExpr>,
    },
    IndexScan {
        table_name: String,
        index_name: String,
        root_page: PageId,
        indexed_col: usize,
        range: KeyRange,
        residual_filter: Option<BoundExpr>,
        /// Corte temprano en el B+ Tree cuando no hay `residual_filter` ni `ORDER BY` contrario.
        index_limit: Option<usize>,
    },
    /// Hash Join `O(N + M)` (`INNER` o `LEFT OUTER`) entre dos tablas sobre `left_col = right_col`.
    HashJoin {
        kind: JoinKind,
        left_table: String,
        right_table: String,
        left_key_col: usize,
        right_key_col: usize,
        right_col_count: usize,
        left_col_name: String,
        right_col_name: String,
        filter: Option<BoundExpr>,
    },
}

impl ScanPlan {
    pub fn describe(&self) -> String {
        match self {
            ScanPlan::SeqScan { table_name, filter } => {
                if filter.is_some() {
                    format!("SeqScan(table={table_name}) -> Filter")
                } else {
                    format!("SeqScan(table={table_name})")
                }
            }
            ScanPlan::IndexScan {
                table_name,
                index_name,
                range,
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
                format!("IndexScan(table={table_name}, index={index_name}, range={lo}, {hi})")
            }
            ScanPlan::HashJoin {
                kind,
                left_table,
                right_table,
                left_col_name,
                right_col_name,
                filter,
                ..
            } => {
                let kind_str = match kind {
                    JoinKind::Inner => "JOIN",
                    JoinKind::Left => "LEFT JOIN",
                };
                let base = format!(
                    "HashJoin({left_table} {kind_str} {right_table} ON {left_col_name} = {right_col_name})"
                );
                if filter.is_some() {
                    format!("{base} -> Filter")
                } else {
                    base
                }
            }
        }
    }
}

/// Plan lógico/físico de ejecución validado semánticamente contra el catálogo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    NoOp,
    CreateTable {
        name: String,
        columns: Vec<ColumnSchema>,
    },
    CreateIndex {
        name: String,
        table_name: String,
        column_index: usize,
    },
    AlterTableAddColumn {
        table_name: String,
        column: ColumnSchema,
    },
    Insert {
        table_name: String,
        row: Row,
        primary_key_col: Option<usize>,
        primary_key_index_root: Option<PageId>,
    },
    Update {
        table_name: String,
        assignments: Vec<(usize, Value)>,
        filter: Option<BoundExpr>,
        primary_key_col: Option<usize>,
    },
    /// Ruta ultra-rápida O(páginas) para `SELECT COUNT(*) FROM tabla;` sin filtro ni JOIN.
    FastCount {
        table_name: String,
        header: String,
    },
    Select {
        input: ScanPlan,
        distinct: bool,
        projection: Vec<(usize, String)>,
        order_by: Option<BoundOrderBy>,
        limit: Option<usize>,
    },
    Aggregate {
        input: ScanPlan,
        distinct: bool,
        group_by: Option<(usize, String)>,
        items: Vec<BoundAggItem>,
        having: Option<BoundHavingExpr>,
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
    DropIndex {
        index_name: String,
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
            Plan::NoOp => "NoOp".into(),
            Plan::FastCount { table_name, .. } => {
                format!("FastHeaderCount(table={table_name})")
            }
            Plan::Select {
                input,
                distinct,
                order_by,
                limit,
                ..
            } => {
                let mut parts = vec![input.describe()];
                if *distinct {
                    parts.push("Distinct".into());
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
            Plan::Aggregate {
                input,
                distinct,
                group_by,
                having,
                order_by,
                limit,
                ..
            } => {
                let mut parts = vec![input.describe()];
                match group_by {
                    Some((_, name)) => parts.push(format!("HashAggregate(group_by={name})")),
                    None => parts.push("Aggregate".into()),
                }
                if having.is_some() {
                    parts.push("Having".into());
                }
                if *distinct {
                    parts.push("Distinct".into());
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
            Plan::Update { table_name, .. } => format!("Update(table={table_name})"),
            Plan::Delete { table_name, .. } => format!("Delete(table={table_name})"),
            Plan::Insert { table_name, .. } => format!("Insert(table={table_name})"),
            Plan::CreateTable { name, .. } => format!("CreateTable({name})"),
            Plan::CreateIndex {
                name, table_name, ..
            } => format!("CreateIndex({name} ON {table_name})"),
            Plan::AlterTableAddColumn { table_name, column } => {
                format!("AlterTableAddColumn({table_name} + {})", column.name)
            }
            Plan::DropTable { table_name } => format!("DropTable({table_name})"),
            Plan::DropIndex { index_name } => format!("DropIndex({index_name})"),
            Plan::ShowTables => "ShowTables".into(),
            Plan::Begin => "BeginTransaction".into(),
            Plan::Commit => "CommitTransaction".into(),
            Plan::Rollback => "RollbackTransaction".into(),
            Plan::Explain(inner) => inner.describe(),
        }
    }
}

/// Esquema virtual unificado (sirve tanto para 1 tabla como para un JOIN de 2 tablas).
struct QuerySchema<'a> {
    columns: Vec<(&'a str, &'a ColumnSchema)>,
    is_join: bool,
}

impl<'a> QuerySchema<'a> {
    fn from_single(table: &'a TableSchema) -> Self {
        Self {
            columns: table
                .columns
                .iter()
                .map(|c| (table.name.as_str(), c))
                .collect(),
            is_join: false,
        }
    }

    fn from_join(left: &'a TableSchema, right: &'a TableSchema) -> Self {
        let mut columns = Vec::with_capacity(left.columns.len() + right.columns.len());
        for c in &left.columns {
            columns.push((left.name.as_str(), c));
        }
        for c in &right.columns {
            columns.push((right.name.as_str(), c));
        }
        Self {
            columns,
            is_join: true,
        }
    }

    fn resolve(&self, col_ref: &ColumnRef) -> Result<(usize, String, &'a ColumnSchema)> {
        if let Some(ref tbl) = col_ref.table {
            for (idx, &(t_name, col)) in self.columns.iter().enumerate() {
                if t_name.eq_ignore_ascii_case(tbl)
                    && col.name.eq_ignore_ascii_case(&col_ref.column)
                {
                    let header = if self.is_join {
                        format!("{t_name}.{}", col.name)
                    } else {
                        col.name.clone()
                    };
                    return Ok((idx, header, col));
                }
            }
            return Err(DbError::ExecutionError(format!(
                "la columna '{col_ref}' no existe en la consulta"
            )));
        }

        let matches: Vec<(usize, &str, &ColumnSchema)> = self
            .columns
            .iter()
            .enumerate()
            .filter(|(_, (_, col))| col.name.eq_ignore_ascii_case(&col_ref.column))
            .map(|(idx, &(t_name, col))| (idx, t_name, col))
            .collect();

        match matches.as_slice() {
            [] => Err(DbError::ExecutionError(format!(
                "la columna '{}' no existe en la tabla",
                col_ref.column
            ))),
            [(idx, t_name, col)] => {
                let header = if self.is_join {
                    format!("{t_name}.{}", col.name)
                } else {
                    col.name.clone()
                };
                Ok((*idx, header, *col))
            }
            _ => {
                let suggestions: Vec<String> = matches
                    .iter()
                    .map(|(_, t, c)| format!("{t}.{}", c.name))
                    .collect();
                Err(DbError::ExecutionError(format!(
                    "la columna '{}' es ambigua; califícala como {}",
                    col_ref.column,
                    suggestions.join(" o ")
                )))
            }
        }
    }
}

/// Planificador lógico/físico que transforma un AST ([`Statement`]) en un [`Plan`].
pub struct Planner;

impl Planner {
    pub fn plan(stmt: Statement, catalog: &TableStore) -> Result<Plan> {
        match stmt {
            Statement::CreateTable {
                name,
                if_not_exists,
                columns,
            } => Self::plan_create_table(name, if_not_exists, columns, catalog),
            Statement::CreateIndex {
                name,
                if_not_exists,
                table,
                column,
            } => Self::plan_create_index(name, if_not_exists, table, column, catalog),
            Statement::AlterTableAddColumn { table, column } => {
                Self::plan_alter_add_column(table, column, catalog)
            }
            Statement::Insert {
                table,
                columns,
                values,
            } => Self::plan_insert(table, columns, values, catalog),
            Statement::Update {
                table,
                assignments,
                filter,
            } => Self::plan_update(table, assignments, filter, catalog),
            Statement::Select(sel) => Self::plan_select(*sel, catalog),
            Statement::Delete { table, filter } => Self::plan_delete(table, filter, catalog),
            Statement::DropTable { name, if_exists } => match catalog.get_schema(&name) {
                Some(schema) => Ok(Plan::DropTable {
                    table_name: schema.name.clone(),
                }),
                None if if_exists => Ok(Plan::NoOp),
                None => Err(DbError::ExecutionError(format!(
                    "la tabla '{name}' no existe"
                ))),
            },
            Statement::DropIndex { name, if_exists } => {
                if catalog.has_index_named(&name) {
                    Ok(Plan::DropIndex { index_name: name })
                } else if if_exists {
                    Ok(Plan::NoOp)
                } else {
                    Err(DbError::ExecutionError(format!(
                        "el índice '{name}' no existe"
                    )))
                }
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
        if_not_exists: bool,
        columns: Vec<ColumnDef>,
        catalog: &TableStore,
    ) -> Result<Plan> {
        if catalog.get_schema(&name).is_some() {
            if if_not_exists {
                return Ok(Plan::NoOp);
            }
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
        if_not_exists: bool,
        table: String,
        column: String,
        catalog: &TableStore,
    ) -> Result<Plan> {
        if catalog.has_index_named(&name) {
            if if_not_exists {
                return Ok(Plan::NoOp);
            }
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
            if if_not_exists {
                return Ok(Plan::NoOp);
            }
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

    fn plan_alter_add_column(
        table: String,
        column: ColumnDef,
        catalog: &TableStore,
    ) -> Result<Plan> {
        let schema = require_table(catalog, &table)?;
        if schema.find_column(&column.name).is_some() {
            return Err(DbError::ExecutionError(format!(
                "la columna '{}' ya existe en la tabla '{}'",
                column.name, schema.name
            )));
        }
        if column.primary_key {
            return Err(DbError::ExecutionError(
                "ALTER TABLE ADD COLUMN no permite añadir PRIMARY KEY".into(),
            ));
        }
        Ok(Plan::AlterTableAddColumn {
            table_name: schema.name.clone(),
            column: ColumnSchema::from(column),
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
        for (idx, (val, col_schema)) in ordered_values.iter().zip(schema.columns.iter()).enumerate()
        {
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

    fn plan_update(
        table: String,
        assignments: Vec<(String, Literal)>,
        filter: Option<Expr>,
        catalog: &TableStore,
    ) -> Result<Plan> {
        let schema = require_table(catalog, &table)?;
        let qschema = QuerySchema::from_single(schema);

        let mut bound_assignments = Vec::with_capacity(assignments.len());
        let mut seen = HashSet::new();
        for (col_name, lit) in assignments {
            let (idx, col_schema) = schema.find_column(&col_name).ok_or_else(|| {
                DbError::ExecutionError(format!(
                    "la columna '{col_name}' no existe en la tabla '{}'",
                    schema.name
                ))
            })?;
            if !seen.insert(idx) {
                return Err(DbError::ExecutionError(format!(
                    "la columna '{}' se asigna más de una vez en UPDATE",
                    col_schema.name
                )));
            }
            let val = literal_to_value(lit);
            if !val.matches_type(col_schema.data_type) {
                return Err(DbError::ExecutionError(format!(
                    "tipo incompatible para la columna '{}': se esperaba {:?}, se recibió {}",
                    col_schema.name,
                    col_schema.data_type,
                    val.type_name()
                )));
            }
            if col_schema.primary_key && matches!(val, Value::Null) {
                return Err(DbError::ExecutionError(format!(
                    "la columna PRIMARY KEY '{}' no puede actualizarse a NULL",
                    col_schema.name
                )));
            }
            bound_assignments.push((idx, val));
        }

        let bound_filter = filter.map(|e| bind_expr(e, &qschema)).transpose()?;
        let primary_key_col = schema.columns.iter().position(|c| c.primary_key);

        Ok(Plan::Update {
            table_name: schema.name.clone(),
            assignments: bound_assignments,
            filter: bound_filter,
            primary_key_col,
        })
    }

    fn plan_select(sel: SelectStmt, catalog: &TableStore) -> Result<Plan> {
        let SelectStmt {
            distinct,
            items,
            table,
            join,
            filter,
            group_by,
            having,
            order_by,
            limit,
        } = sel;

        let left_schema = require_table(catalog, &table)?;

        // Ruta ultra-rápida O(páginas): `SELECT COUNT(*) FROM tabla;` sin filtro, JOIN, HAVING ni ORDER BY.
        if join.is_none()
            && limit != Some(0)
            && filter.is_none()
            && group_by.is_none()
            && having.is_none()
            && order_by.is_none()
            && items.len() == 1
            && matches!(items[0], SelectItem::Aggregate(AggFunc::CountStar))
        {
            return Ok(Plan::FastCount {
                table_name: left_schema.name.clone(),
                header: "COUNT(*)".into(),
            });
        }

        let (qschema, mut scan_plan) = match join {
            None => {
                let qschema = QuerySchema::from_single(left_schema);
                let bound_filter = filter.map(|e| bind_expr(e, &qschema)).transpose()?;
                let scan = if let Some(ref expr) = bound_filter
                    && let Some((idx_schema, range, exact_match)) =
                        choose_best_index(left_schema, expr)
                {
                    ScanPlan::IndexScan {
                        table_name: left_schema.name.clone(),
                        index_name: idx_schema.name.clone(),
                        root_page: idx_schema.root_page,
                        indexed_col: idx_schema.column_index,
                        range,
                        residual_filter: if exact_match { None } else { bound_filter },
                        index_limit: None,
                    }
                } else {
                    ScanPlan::SeqScan {
                        table_name: left_schema.name.clone(),
                        filter: bound_filter,
                    }
                };
                (qschema, scan)
            }
            Some(join_clause) => {
                let right_schema = require_table(catalog, &join_clause.table)?;
                if left_schema.name.eq_ignore_ascii_case(&right_schema.name) {
                    return Err(DbError::ExecutionError(
                        "self-JOIN sobre la misma tabla aún no está soportado".into(),
                    ));
                }
                let qschema = QuerySchema::from_join(left_schema, right_schema);
                let left_len = left_schema.columns.len();

                let (idx_a, name_a, col_a) = qschema.resolve(&join_clause.left)?;
                let (idx_b, name_b, col_b) = qschema.resolve(&join_clause.right)?;

                let (
                    left_key_col,
                    right_key_col,
                    left_col_name,
                    right_col_name,
                    left_type,
                    right_type,
                ) = if idx_a < left_len && idx_b >= left_len {
                    (
                        idx_a,
                        idx_b - left_len,
                        name_a,
                        name_b,
                        col_a.data_type,
                        col_b.data_type,
                    )
                } else if idx_b < left_len && idx_a >= left_len {
                    (
                        idx_b,
                        idx_a - left_len,
                        name_b,
                        name_a,
                        col_b.data_type,
                        col_a.data_type,
                    )
                } else {
                    return Err(DbError::ExecutionError(
                        "la condición ON del JOIN debe comparar una columna de cada tabla".into(),
                    ));
                };

                if left_type != right_type {
                    return Err(DbError::ExecutionError(format!(
                        "tipos incompatibles en la condición ON del JOIN: '{left_col_name}' ({left_type:?}) y '{right_col_name}' ({right_type:?})"
                    )));
                }

                let bound_filter = filter.map(|e| bind_expr(e, &qschema)).transpose()?;
                let scan = ScanPlan::HashJoin {
                    kind: join_clause.kind,
                    left_table: left_schema.name.clone(),
                    right_table: right_schema.name.clone(),
                    left_key_col,
                    right_key_col,
                    right_col_count: right_schema.columns.len(),
                    left_col_name,
                    right_col_name,
                    filter: bound_filter,
                };
                (qschema, scan)
            }
        };

        let has_aggregate = items
            .iter()
            .any(|item| matches!(item, SelectItem::Aggregate(_)))
            || group_by.is_some()
            || having.is_some();

        if has_aggregate {
            let bound_group_by = match group_by {
                Some(ref col_ref) => {
                    let (idx, header, _) = qschema.resolve(col_ref)?;
                    Some((idx, header))
                }
                None => None,
            };

            let mut agg_items = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    SelectItem::All => {
                        return Err(DbError::ExecutionError(
                            "no se puede usar '*' junto con funciones de agregación o GROUP BY"
                                .into(),
                        ));
                    }
                    SelectItem::Column(col_ref) => {
                        let (idx, header, _) = qschema.resolve(&col_ref)?;
                        match &bound_group_by {
                            Some((gb_idx, _)) if *gb_idx == idx => {
                                agg_items.push(BoundAggItem::GroupKey {
                                    column_index: idx,
                                    header,
                                });
                            }
                            _ => {
                                return Err(DbError::ExecutionError(format!(
                                    "la columna '{header}' debe aparecer en GROUP BY o dentro de una función agregada"
                                )));
                            }
                        }
                    }
                    SelectItem::Aggregate(agg) => {
                        let header = agg.to_string();
                        let op = bind_aggregate(agg, &qschema)?;
                        agg_items.push(BoundAggItem::Aggregate { op, header });
                    }
                }
            }

            let bound_having = having
                .map(|expr| {
                    bind_having_expr(expr, &qschema, bound_group_by.as_ref().map(|(i, _)| *i))
                })
                .transpose()?;

            let bound_order_by = match order_by {
                Some(ord) => {
                    let target = qschema.resolve(&ord.column)?;
                    let out_idx = agg_items
                        .iter()
                        .position(|item| match item {
                            BoundAggItem::GroupKey { column_index, .. } => *column_index == target.0,
                            BoundAggItem::Aggregate { header, .. } => {
                                header.eq_ignore_ascii_case(&ord.column.to_string())
                            }
                        })
                        .ok_or_else(|| {
                            DbError::ExecutionError(format!(
                                "ORDER BY '{}' debe referirse a la columna de GROUP BY en consultas agregadas",
                                ord.column
                            ))
                        })?;
                    Some(BoundOrderBy {
                        column_index: out_idx,
                        column_name: target.1,
                        ascending: ord.ascending,
                    })
                }
                None => None,
            };

            return Ok(Plan::Aggregate {
                input: scan_plan,
                distinct,
                group_by: bound_group_by,
                items: agg_items,
                having: bound_having,
                order_by: bound_order_by,
                limit,
            });
        }

        // Proyección estándar (sin agregaciones)
        let mut projection = Vec::new();
        for item in items {
            match item {
                SelectItem::All => {
                    for (idx, &(t_name, col)) in qschema.columns.iter().enumerate() {
                        let header = if qschema.is_join {
                            format!("{t_name}.{}", col.name)
                        } else {
                            col.name.clone()
                        };
                        projection.push((idx, header));
                    }
                }
                SelectItem::Column(col_ref) => {
                    let (idx, header, _) = qschema.resolve(&col_ref)?;
                    projection.push((idx, header));
                }
                SelectItem::Aggregate(_) => unreachable!(),
            }
        }

        let bound_order_by = match order_by {
            Some(ord) => {
                let (idx, header, _) = qschema.resolve(&ord.column)?;
                Some(BoundOrderBy {
                    column_index: idx,
                    column_name: header,
                    ascending: ord.ascending,
                })
            }
            None => None,
        };

        // Optimización de corte temprano en B+ Tree: si `IndexScan` no tiene `residual_filter`
        // ni `DISTINCT` y el `ORDER BY` coincide con el orden ascendente natural del índice (o no hay `ORDER BY`),
        // empujamos el `LIMIT` directo al recorrido del B+ Tree!
        if !distinct
            && let Some(lim) = limit
            && let ScanPlan::IndexScan {
                indexed_col,
                residual_filter: None,
                ref mut index_limit,
                ..
            } = scan_plan
        {
            let order_compatible = match &bound_order_by {
                None => true,
                Some(ord) => ord.column_index == indexed_col && ord.ascending,
            };
            if order_compatible {
                *index_limit = Some(lim);
            }
        }

        Ok(Plan::Select {
            input: scan_plan,
            distinct,
            projection,
            order_by: bound_order_by,
            limit,
        })
    }

    fn plan_delete(table: String, filter: Option<Expr>, catalog: &TableStore) -> Result<Plan> {
        let schema = require_table(catalog, &table)?;
        let qschema = QuerySchema::from_single(schema);
        let bound_filter = filter.map(|expr| bind_expr(expr, &qschema)).transpose()?;
        Ok(Plan::Delete {
            table_name: schema.name.clone(),
            filter: bound_filter,
        })
    }
}

fn bind_having_expr(
    expr: Expr,
    qschema: &QuerySchema<'_>,
    group_by_col: Option<usize>,
) -> Result<BoundHavingExpr> {
    match expr {
        Expr::Aggregate(agg) => Ok(BoundHavingExpr::Aggregate(bind_aggregate(agg, qschema)?)),
        Expr::Literal(lit) => Ok(BoundHavingExpr::Literal(literal_to_value(lit))),
        Expr::Column(col_ref) => {
            let (idx, header, _) = qschema.resolve(&col_ref)?;
            if group_by_col == Some(idx) {
                Ok(BoundHavingExpr::GroupKey)
            } else {
                Err(DbError::ExecutionError(format!(
                    "en HAVING la columna '{header}' debe ser la columna de GROUP BY o estar dentro de una función agregada"
                )))
            }
        }
        Expr::IsNull { expr, negated } => Ok(BoundHavingExpr::IsNull {
            expr: Box::new(bind_having_expr(*expr, qschema, group_by_col)?),
            negated,
        }),
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Ok(BoundHavingExpr::Between {
            expr: Box::new(bind_having_expr(*expr, qschema, group_by_col)?),
            low: Box::new(bind_having_expr(*low, qschema, group_by_col)?),
            high: Box::new(bind_having_expr(*high, qschema, group_by_col)?),
            negated,
        }),
        Expr::UnaryNot(inner) => Ok(BoundHavingExpr::UnaryNot(Box::new(bind_having_expr(
            *inner,
            qschema,
            group_by_col,
        )?))),
        Expr::Binary { left, op, right } => Ok(BoundHavingExpr::Binary {
            left: Box::new(bind_having_expr(*left, qschema, group_by_col)?),
            op,
            right: Box::new(bind_having_expr(*right, qschema, group_by_col)?),
        }),
    }
}

fn bind_aggregate(agg: AggFunc, qschema: &QuerySchema<'_>) -> Result<BoundAggOp> {
    match agg {
        AggFunc::CountStar => Ok(BoundAggOp::CountStar),
        AggFunc::Count(col_ref) => {
            let (idx, _, _) = qschema.resolve(&col_ref)?;
            Ok(BoundAggOp::Count(idx))
        }
        AggFunc::Sum(col_ref) => {
            let (idx, header, col) = qschema.resolve(&col_ref)?;
            if col.data_type != DataType::Int {
                return Err(DbError::ExecutionError(format!(
                    "SUM solo soporta columnas INT (la columna '{header}' es {:?})",
                    col.data_type
                )));
            }
            Ok(BoundAggOp::Sum(idx))
        }
        AggFunc::Avg(col_ref) => {
            let (idx, header, col) = qschema.resolve(&col_ref)?;
            if col.data_type != DataType::Int {
                return Err(DbError::ExecutionError(format!(
                    "AVG solo soporta columnas INT (la columna '{header}' es {:?})",
                    col.data_type
                )));
            }
            Ok(BoundAggOp::Avg(idx))
        }
        AggFunc::Min(col_ref) => {
            let (idx, _, _) = qschema.resolve(&col_ref)?;
            Ok(BoundAggOp::Min(idx))
        }
        AggFunc::Max(col_ref) => {
            let (idx, _, _) = qschema.resolve(&col_ref)?;
            Ok(BoundAggOp::Max(idx))
        }
    }
}

/// Devuelve `(índice, rango, filtro_totalmente_cubierto_por_el_índice)`.
fn choose_best_index<'a>(
    schema: &'a TableSchema,
    filter: &BoundExpr,
) -> Option<(&'a crate::storage::IndexSchema, KeyRange, bool)> {
    if schema.indexes.is_empty() {
        return None;
    }

    let mut conjuncts = Vec::new();
    collect_and_conjuncts(filter, &mut conjuncts);

    let mut bounds_by_col: BTreeMap<usize, (KeyRange, usize)> = BTreeMap::new();
    for expr in &conjuncts {
        if let BoundExpr::Between {
            expr: inner,
            low,
            high,
            negated: false,
        } = expr
            && let (
                BoundExpr::Column(col_idx),
                BoundExpr::Literal(Value::Int(lo)),
                BoundExpr::Literal(Value::Int(hi)),
            ) = (inner.as_ref(), low.as_ref(), high.as_ref())
        {
            if schema.find_index_for_column(*col_idx).is_none() {
                continue;
            }
            let entry = bounds_by_col.entry(*col_idx).or_insert((
                KeyRange {
                    min: None,
                    max: None,
                },
                0,
            ));
            tighten_min(&mut entry.0, *lo, true);
            tighten_max(&mut entry.0, *hi, true);
            entry.1 += 1;
            continue;
        }

        let Some((col_idx, op, val)) = extract_int_comparison(expr) else {
            continue;
        };
        if schema.find_index_for_column(col_idx).is_none() {
            continue;
        }
        let entry = bounds_by_col.entry(col_idx).or_insert((
            KeyRange {
                min: None,
                max: None,
            },
            0,
        ));
        tighten_range(&mut entry.0, op, val);
        entry.1 += 1;
    }

    let mut best: Option<(&crate::storage::IndexSchema, KeyRange, usize, u8)> = None;
    for (col_idx, (range, covered_conjuncts)) in bounds_by_col {
        if range.min.is_none() && range.max.is_none() {
            continue;
        }
        let idx_schema = schema.find_index_for_column(col_idx)?;
        let is_pk = schema.columns[col_idx].primary_key;
        let priority = match (range.min, range.max) {
            (Some((lo, true)), Some((hi, true))) if lo == hi => {
                if is_pk {
                    4
                } else {
                    3
                }
            }
            (Some(_), Some(_)) => 2,
            _ => 1,
        };
        if best.is_none_or(|(_, _, _, best_prio)| priority > best_prio) {
            best = Some((idx_schema, range, covered_conjuncts, priority));
        }
    }

    best.map(|(idx, range, covered, _)| (idx, range, covered == conjuncts.len()))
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

fn bind_expr(expr: Expr, qschema: &QuerySchema<'_>) -> Result<BoundExpr> {
    match expr {
        Expr::Column(col_ref) => {
            let (idx, _, _) = qschema.resolve(&col_ref)?;
            Ok(BoundExpr::Column(idx))
        }
        Expr::Literal(lit) => Ok(BoundExpr::Literal(literal_to_value(lit))),
        Expr::Aggregate(agg) => Err(DbError::ExecutionError(format!(
            "la función agregada '{agg}' no se puede usar en WHERE (usa HAVING)"
        ))),
        Expr::IsNull { expr, negated } => Ok(BoundExpr::IsNull {
            expr: Box::new(bind_expr(*expr, qschema)?),
            negated,
        }),
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Ok(BoundExpr::Between {
            expr: Box::new(bind_expr(*expr, qschema)?),
            low: Box::new(bind_expr(*low, qschema)?),
            high: Box::new(bind_expr(*high, qschema)?),
            negated,
        }),
        Expr::UnaryNot(inner) => Ok(BoundExpr::UnaryNot(Box::new(bind_expr(*inner, qschema)?))),
        Expr::Binary { left, op, right } => Ok(BoundExpr::Binary {
            left: Box::new(bind_expr(*left, qschema)?),
            op,
            right: Box::new(bind_expr(*right, qschema)?),
        }),
    }
}
