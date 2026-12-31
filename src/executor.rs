use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::command::Command;
use crate::error::{DbError, Result};
use crate::parser::{BinaryOp, JoinKind, Parser};
use crate::planner::{
    BoundAggItem, BoundAggOp, BoundExpr, BoundHavingExpr, BoundOrderBy, Plan, Planner, ScanPlan,
};
use crate::storage::{Database, Row, Value};

/// Resultado estructurado que produce el motor al ejecutar un comando o consulta SQL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutionResult {
    /// Operación completada con éxito (`SET`, `CREATE TABLE`, `CREATE INDEX`, `INSERT`, `DROP TABLE`, `ALTER TABLE`, `BEGIN`/`COMMIT`/`ROLLBACK`).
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
    /// Número de filas eliminadas por una sentencia SQL `DELETE FROM`.
    RowsAffected(usize),
    /// Número de filas modificadas por una sentencia SQL `UPDATE`.
    RowsUpdated(usize),
    /// Listado de tablas existentes (`SHOW TABLES`).
    TableList(Vec<String>),
    /// Descripción textual del plan elegido por el planificador (`EXPLAIN`).
    Explain(String),
    /// Señal de cierre de sesión (`EXIT`).
    Exit,
    /// Línea vacía; no genera salida.
    NoOp,
}

/// Motor de ejecución unificado de `miniDB` (KV + SQL + B+ Tree + HashJoin + WAL).
#[derive(Debug, Default)]
pub struct Executor {
    db: Database,
}

impl Executor {
    pub fn new() -> Self {
        Self {
            db: Database::in_memory(),
        }
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Ok(Self {
            db: Database::open(path)?,
        })
    }

    pub fn open_with_cache_capacity(path: impl AsRef<Path>, cache_capacity: usize) -> Result<Self> {
        Ok(Self {
            db: Database::open_with_cache_capacity(path, cache_capacity)?,
        })
    }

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

    /// Ejecuta un script SQL con múltiples sentencias separadas por `;`.
    pub fn execute_sql_script(&mut self, script: &str) -> Result<Vec<ExecutionResult>> {
        let statements = split_sql_statements(script)?;
        let mut results = Vec::with_capacity(statements.len());
        for stmt in statements {
            results.push(self.execute_sql(&stmt)?);
        }
        Ok(results)
    }

    /// Lee y ejecuta un archivo `.sql` desde disco.
    pub fn execute_sql_file(&mut self, path: impl AsRef<Path>) -> Result<Vec<ExecutionResult>> {
        let content = std::fs::read_to_string(path)?;
        self.execute_sql_script(&content)
    }

    /// Ejecuta un [`Plan`] ya validado por el planificador.
    pub fn execute_plan(&mut self, plan: Plan) -> Result<ExecutionResult> {
        // Una sentencia de escritura puede modificar varias páginas y varios índices.
        // Mantenerlas juntas en el WAL incluso sin BEGIN explícito.
        let auto_commit = !self.db.in_transaction()
            && matches!(
                plan,
                Plan::CreateTable { .. }
                    | Plan::CreateIndex { .. }
                    | Plan::AlterTableAddColumn { .. }
                    | Plan::Insert { .. }
                    | Plan::Update { .. }
                    | Plan::Delete { .. }
                    | Plan::DropTable { .. }
                    | Plan::DropIndex { .. }
            );
        if !auto_commit {
            return self.execute_inner(plan);
        }
        self.db.begin_transaction()?;
        match self.execute_inner(plan) {
            Ok(result) => {
                if let Err(err) = self.db.commit_transaction() {
                    let _ = self.db.rollback_transaction();
                    return Err(err);
                }
                Ok(result)
            }
            Err(err) => {
                let _ = self.db.rollback_transaction();
                Err(err)
            }
        }
    }

    fn execute_inner(&mut self, plan: Plan) -> Result<ExecutionResult> {
        match plan {
            Plan::NoOp => Ok(ExecutionResult::Ok),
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
            Plan::AlterTableAddColumn { table_name, column } => {
                self.db.add_column(&table_name, column)?;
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
                        (Value::Int(k), Some(root_page)) => {
                            self.db.index_contains_key(root_page, *k)?
                        }
                        _ => {
                            let mut found = false;
                            self.db.visit_table(&table_name, |_, row| {
                                found = &row.values[pk_idx] == pk_val;
                                Ok(!found)
                            })?;
                            found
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
            Plan::Update {
                table_name,
                assignments,
                filter,
                primary_key_col,
            } => {
                let pk_check_col = primary_key_col
                    .filter(|pk_idx| assignments.iter().any(|(col_idx, _)| col_idx == pk_idx));
                let mut updates = Vec::new();
                let mut surviving_pks: HashSet<Value> = HashSet::new();

                self.db.visit_table(&table_name, |rid, row| {
                    let matches = match &filter {
                        Some(expr) => eval_predicate(expr, &row)?,
                        None => true,
                    };
                    if matches {
                        let mut new_row = row.clone();
                        for (col_idx, new_val) in &assignments {
                            new_row.values[*col_idx] = new_val.clone();
                        }
                        updates.push((rid, row, new_row));
                    } else if let Some(pk_idx) = pk_check_col {
                        surviving_pks.insert(row.values[pk_idx].clone());
                    }
                    Ok(true)
                })?;

                if let Some(pk_idx) = pk_check_col {
                    for (_, _, new_row) in &updates {
                        let pk_val = &new_row.values[pk_idx];
                        if !surviving_pks.insert(pk_val.clone()) {
                            return Err(DbError::ExecutionError(format!(
                                "violación de PRIMARY KEY en UPDATE sobre '{table_name}': el valor {pk_val} estaría duplicado"
                            )));
                        }
                    }
                }

                let count = updates.len();
                for (rid, old_row, new_row) in updates {
                    self.db.update_row(&table_name, rid, &old_row, &new_row)?;
                }
                Ok(ExecutionResult::RowsUpdated(count))
            }
            Plan::FastCount { table_name, header } => {
                let count = self.db.count_rows(&table_name)? as i64;
                Ok(ExecutionResult::QueryResult {
                    columns: vec![header],
                    rows: vec![vec![Value::Int(count)]],
                })
            }
            Plan::Select {
                input,
                distinct,
                projection,
                order_by,
                limit,
            } => {
                let scan_limit = if order_by.is_none() && !distinct {
                    limit
                } else {
                    None
                };
                let mut rows = if limit == Some(0) {
                    Vec::new()
                } else {
                    self.execute_scan(input, scan_limit)?
                };
                if let Some(ord) = order_by {
                    rows.sort_by(|a, b| {
                        compare_for_sort(
                            &a.values[ord.column_index],
                            &b.values[ord.column_index],
                            ord.ascending,
                        )
                    });
                }

                let columns: Vec<String> =
                    projection.iter().map(|(_, name)| name.clone()).collect();
                let prefix = projection.iter().enumerate().all(|(i, (idx, _))| *idx == i);
                let mut out_rows: Vec<Vec<Value>> =
                    Vec::with_capacity(rows.len().min(limit.unwrap_or(usize::MAX)));
                let mut seen: Option<HashSet<Vec<Value>>> =
                    if distinct { Some(HashSet::new()) } else { None };

                for mut row in rows {
                    let projected = if prefix {
                        row.values.truncate(projection.len());
                        row.values
                    } else if projection.len() == 1 {
                        vec![row.values.swap_remove(projection[0].0)]
                    } else {
                        projection
                            .iter()
                            .map(|(idx, _)| row.values[*idx].clone())
                            .collect()
                    };
                    if let Some(ref mut set) = seen
                        && !set.insert(projected.clone())
                    {
                        continue;
                    }
                    out_rows.push(projected);
                    if limit.is_some_and(|max_rows| out_rows.len() >= max_rows) {
                        break;
                    }
                }

                Ok(ExecutionResult::QueryResult {
                    columns,
                    rows: out_rows,
                })
            }
            Plan::Aggregate {
                input,
                distinct,
                group_by,
                items,
                having,
                order_by,
                limit,
            } => {
                let rows = self.execute_scan(input, None)?;
                execute_aggregate(rows, distinct, group_by, items, having, order_by, limit)
            }
            Plan::Delete { table_name, filter } => {
                let mut to_delete = Vec::new();
                self.db.visit_table(&table_name, |rid, row| {
                    let matches = match &filter {
                        Some(expr) => eval_predicate(expr, &row)?,
                        None => true,
                    };
                    if matches {
                        to_delete.push(rid);
                    }
                    Ok(true)
                })?;
                let deleted = self.db.delete_rows(&table_name, &to_delete)?;
                Ok(ExecutionResult::RowsAffected(deleted))
            }
            Plan::DropTable { table_name } => {
                self.db.drop_table(&table_name)?;
                Ok(ExecutionResult::Ok)
            }
            Plan::DropIndex { index_name } => {
                self.db.drop_index(&index_name)?;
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

    fn execute_scan(&mut self, scan: ScanPlan, limit: Option<usize>) -> Result<Vec<Row>> {
        match scan {
            ScanPlan::SeqScan { table_name, filter } => {
                let mut rows = Vec::new();
                self.db.visit_table(&table_name, |_, row| {
                    if let Some(expr) = &filter
                        && !eval_predicate(expr, &row)?
                    {
                        return Ok(true);
                    }
                    rows.push(row);
                    Ok(Some(rows.len()) != limit)
                })?;
                Ok(rows)
            }
            ScanPlan::IndexScan {
                table_name,
                root_page,
                range,
                residual_filter,
                index_limit,
                ..
            } => {
                let candidates =
                    self.db
                        .index_scan_limited(&table_name, root_page, range, index_limit)?;
                filter_rows(
                    candidates.into_iter().map(|(_, r)| r),
                    residual_filter.as_ref(),
                )
            }
            ScanPlan::HashJoin {
                kind,
                left_table,
                right_table,
                left_key_col,
                right_key_col,
                right_col_count,
                filter,
                ..
            } => {
                let left_rows = self.db.scan_table(&left_table)?;
                let right_rows = self.db.scan_table(&right_table)?;

                let mut hash_table: HashMap<Value, Vec<Row>> = HashMap::new();
                for (_, r_row) in right_rows {
                    let key = r_row.values[right_key_col].clone();
                    if matches!(key, Value::Null) {
                        continue;
                    }
                    hash_table.entry(key).or_default().push(r_row);
                }

                let mut joined = Vec::new();
                for (_, l_row) in left_rows {
                    let key = &l_row.values[left_key_col];
                    let matched_right = if matches!(key, Value::Null) {
                        None
                    } else {
                        hash_table.get(key)
                    };

                    if let Some(matches) = matched_right {
                        for r_row in matches {
                            let mut combined =
                                Vec::with_capacity(l_row.values.len() + r_row.values.len());
                            combined.extend(l_row.values.iter().cloned());
                            combined.extend(r_row.values.iter().cloned());
                            joined.push(Row::new(combined));
                        }
                    } else if kind == JoinKind::Left {
                        let mut combined = Vec::with_capacity(l_row.values.len() + right_col_count);
                        combined.extend(l_row.values.iter().cloned());
                        combined.resize(l_row.values.len() + right_col_count, Value::Null);
                        joined.push(Row::new(combined));
                    }
                }

                filter_rows(joined.into_iter(), filter.as_ref())
            }
        }
    }

    pub fn database(&self) -> &Database {
        &self.db
    }

    pub fn database_mut(&mut self) -> &mut Database {
        &mut self.db
    }
}

fn filter_rows(rows: impl Iterator<Item = Row>, filter: Option<&BoundExpr>) -> Result<Vec<Row>> {
    match filter {
        None => Ok(rows.collect()),
        Some(expr) => {
            let mut out = Vec::new();
            for row in rows {
                if eval_predicate(expr, &row)? {
                    out.push(row);
                }
            }
            Ok(out)
        }
    }
}

fn execute_aggregate(
    rows: Vec<Row>,
    distinct: bool,
    group_by: Option<(usize, String)>,
    items: Vec<BoundAggItem>,
    having: Option<BoundHavingExpr>,
    order_by: Option<BoundOrderBy>,
    limit: Option<usize>,
) -> Result<ExecutionResult> {
    let columns: Vec<String> = items
        .iter()
        .map(|item| match item {
            BoundAggItem::GroupKey { header, .. } | BoundAggItem::Aggregate { header, .. } => {
                header.clone()
            }
        })
        .collect();

    let mut groups: Vec<(Value, Vec<Row>)> = Vec::new();
    match group_by {
        None => {
            groups.push((Value::Null, rows));
        }
        Some((gb_idx, _)) => {
            let mut key_to_group: HashMap<Value, usize> = HashMap::new();
            for row in rows {
                let key = row.values[gb_idx].clone();
                if let Some(&g_idx) = key_to_group.get(&key) {
                    groups[g_idx].1.push(row);
                } else {
                    let g_idx = groups.len();
                    key_to_group.insert(key.clone(), g_idx);
                    groups.push((key, vec![row]));
                }
            }
        }
    }

    let mut out_rows: Vec<Vec<Value>> = Vec::with_capacity(groups.len());
    for (group_key, group_rows) in groups {
        if let Some(ref having_expr) = having
            && !eval_having_predicate(having_expr, &group_key, &group_rows)?
        {
            continue;
        }
        let mut projected = Vec::with_capacity(items.len());
        for item in &items {
            let val = match item {
                BoundAggItem::GroupKey { .. } => group_key.clone(),
                BoundAggItem::Aggregate { op, .. } => compute_agg(op, &group_rows)?,
            };
            projected.push(val);
        }
        out_rows.push(projected);
    }

    if distinct {
        let mut seen = HashSet::with_capacity(out_rows.len());
        out_rows.retain(|row| seen.insert(row.clone()));
    }
    if let Some(ord) = order_by {
        out_rows.sort_by(|a, b| {
            compare_for_sort(&a[ord.column_index], &b[ord.column_index], ord.ascending)
        });
    }
    if let Some(max_rows) = limit {
        out_rows.truncate(max_rows);
    }

    Ok(ExecutionResult::QueryResult {
        columns,
        rows: out_rows,
    })
}

fn eval_having_predicate(expr: &BoundHavingExpr, group_key: &Value, rows: &[Row]) -> Result<bool> {
    value_to_predicate(
        &eval_having_expr(expr, group_key, rows)?,
        "la cláusula HAVING",
    )
}

fn eval_having_expr(expr: &BoundHavingExpr, group_key: &Value, rows: &[Row]) -> Result<Value> {
    match expr {
        BoundHavingExpr::GroupKey => Ok(group_key.clone()),
        BoundHavingExpr::Aggregate(op) => compute_agg(op, rows),
        BoundHavingExpr::Literal(val) => Ok(val.clone()),
        BoundHavingExpr::IsNull { expr, negated } => {
            let is_null = matches!(eval_having_expr(expr, group_key, rows)?, Value::Null);
            Ok(Value::Bool(if *negated { !is_null } else { is_null }))
        }
        BoundHavingExpr::Between {
            expr,
            low,
            high,
            negated,
        } => eval_between(expr, low, high, *negated, |e| {
            eval_having_expr(e, group_key, rows)
        }),
        BoundHavingExpr::UnaryNot(inner) => eval_not(&eval_having_expr(inner, group_key, rows)?),
        BoundHavingExpr::Binary { left, op, right } => {
            eval_binary(left, *op, right, |e| eval_having_expr(e, group_key, rows))
        }
    }
}

fn compute_agg(op: &BoundAggOp, rows: &[Row]) -> Result<Value> {
    match *op {
        BoundAggOp::CountStar => Ok(Value::Int(rows.len() as i64)),
        BoundAggOp::Count(col) => {
            let n = rows
                .iter()
                .filter(|r| !matches!(r.values[col], Value::Null))
                .count();
            Ok(Value::Int(n as i64))
        }
        BoundAggOp::Sum(col) => {
            let mut sum: i128 = 0;
            let mut any = false;
            for r in rows {
                if let Value::Int(v) = r.values[col] {
                    sum += i128::from(v);
                    any = true;
                }
            }
            if !any {
                return Ok(Value::Null);
            }
            let total = i64::try_from(sum).map_err(|_| {
                DbError::ExecutionError(
                    "desbordamiento de entero en SUM (fuera de rango i64)".into(),
                )
            })?;
            Ok(Value::Int(total))
        }
        BoundAggOp::Avg(col) => {
            let mut sum: i128 = 0;
            let mut count: u64 = 0;
            for r in rows {
                if let Value::Int(v) = r.values[col] {
                    sum += i128::from(v);
                    count += 1;
                }
            }
            if count > 0 {
                Ok(Value::Float(sum as f64 / count as f64))
            } else {
                Ok(Value::Null)
            }
        }
        BoundAggOp::Min(col) => {
            let mut best: Option<&Value> = None;
            for r in rows {
                let v = &r.values[col];
                if matches!(v, Value::Null) {
                    continue;
                }
                if best.is_none_or(|cur| compare_for_sort(v, cur, true) == Ordering::Less) {
                    best = Some(v);
                }
            }
            Ok(best.cloned().unwrap_or(Value::Null))
        }
        BoundAggOp::Max(col) => {
            let mut best: Option<&Value> = None;
            for r in rows {
                let v = &r.values[col];
                if matches!(v, Value::Null) {
                    continue;
                }
                if best.is_none_or(|cur| compare_for_sort(v, cur, true) == Ordering::Greater) {
                    best = Some(v);
                }
            }
            Ok(best.cloned().unwrap_or(Value::Null))
        }
    }
}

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
        (Value::Float(x), Value::Float(y)) => {
            if ascending {
                x.total_cmp(y)
            } else {
                y.total_cmp(x)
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

#[inline]
fn value_to_predicate(val: &Value, clause: &str) -> Result<bool> {
    match val {
        Value::Bool(b) => Ok(*b),
        Value::Null => Ok(false),
        other => Err(DbError::ExecutionError(format!(
            "{clause} debe evaluar a un booleano, no a {}",
            other.type_name()
        ))),
    }
}

#[inline]
fn as_tri_bool(val: &Value, op: &str) -> Result<Option<bool>> {
    match val {
        Value::Bool(b) => Ok(Some(*b)),
        Value::Null => Ok(None),
        other => Err(DbError::ExecutionError(format!(
            "el operador {op} requiere un booleano, se recibió {}",
            other.type_name()
        ))),
    }
}

#[inline]
fn eval_not(val: &Value) -> Result<Value> {
    match as_tri_bool(val, "NOT")? {
        Some(b) => Ok(Value::Bool(!b)),
        None => Ok(Value::Null),
    }
}

/// Lógica SQL de 3 valores (`TRUE` / `FALSE` / `NULL`) compartida por `WHERE` y `HAVING`.
fn eval_binary<'a, E, V>(
    left: &'a E,
    op: BinaryOp,
    right: &'a E,
    mut eval: impl FnMut(&'a E) -> Result<V>,
) -> Result<Value>
where
    V: std::borrow::Borrow<Value>,
{
    match op {
        BinaryOp::And => {
            let lval = eval(left)?;
            match as_tri_bool(lval.borrow(), "AND")? {
                Some(false) => Ok(Value::Bool(false)),
                Some(true) => {
                    let rval = eval(right)?;
                    match as_tri_bool(rval.borrow(), "AND")? {
                        Some(b) => Ok(Value::Bool(b)),
                        None => Ok(Value::Null),
                    }
                }
                None => {
                    let rval = eval(right)?;
                    match as_tri_bool(rval.borrow(), "AND")? {
                        Some(false) => Ok(Value::Bool(false)),
                        Some(true) | None => Ok(Value::Null),
                    }
                }
            }
        }
        BinaryOp::Or => {
            let lval = eval(left)?;
            match as_tri_bool(lval.borrow(), "OR")? {
                Some(true) => Ok(Value::Bool(true)),
                Some(false) => {
                    let rval = eval(right)?;
                    match as_tri_bool(rval.borrow(), "OR")? {
                        Some(b) => Ok(Value::Bool(b)),
                        None => Ok(Value::Null),
                    }
                }
                None => {
                    let rval = eval(right)?;
                    match as_tri_bool(rval.borrow(), "OR")? {
                        Some(true) => Ok(Value::Bool(true)),
                        Some(false) | None => Ok(Value::Null),
                    }
                }
            }
        }
        _ => {
            let lval = eval(left)?;
            let rval = eval(right)?;
            compare_values(lval.borrow(), op, rval.borrow())
        }
    }
}

fn eval_between<'a, E, V>(
    expr: &'a E,
    low: &'a E,
    high: &'a E,
    negated: bool,
    mut eval: impl FnMut(&'a E) -> Result<V>,
) -> Result<Value>
where
    V: std::borrow::Borrow<Value>,
{
    let val = eval(expr)?;
    let lo = eval(low)?;
    let hi = eval(high)?;
    let ge = compare_values(val.borrow(), BinaryOp::GtEq, lo.borrow())?;
    let le = compare_values(val.borrow(), BinaryOp::LtEq, hi.borrow())?;
    let in_range = match (ge, le) {
        (Value::Bool(false), _) | (_, Value::Bool(false)) => Value::Bool(false),
        (Value::Bool(true), Value::Bool(true)) => Value::Bool(true),
        _ => Value::Null,
    };
    if negated {
        eval_not(&in_range)
    } else {
        Ok(in_range)
    }
}

#[inline]
fn eval_predicate(expr: &BoundExpr, row: &Row) -> Result<bool> {
    value_to_predicate(eval_expr(expr, row)?.as_ref(), "la cláusula WHERE")
}

/// Evaluador de expresiones **zero-clone** usando `Cow<'a, Value>` para no clonar
/// cadenas `TEXT` durante el escaneo de miles de filas.
fn eval_expr<'a>(expr: &'a BoundExpr, row: &'a Row) -> Result<Cow<'a, Value>> {
    match expr {
        BoundExpr::Column(idx) => Ok(Cow::Borrowed(&row.values[*idx])),
        BoundExpr::Literal(val) => Ok(Cow::Borrowed(val)),
        BoundExpr::IsNull { expr, negated } => {
            let is_null = matches!(eval_expr(expr, row)?.as_ref(), Value::Null);
            Ok(Cow::Owned(Value::Bool(if *negated {
                !is_null
            } else {
                is_null
            })))
        }
        BoundExpr::Between {
            expr,
            low,
            high,
            negated,
        } => Ok(Cow::Owned(eval_between(expr, low, high, *negated, |e| {
            eval_expr(e, row)
        })?)),
        BoundExpr::UnaryNot(inner) => Ok(Cow::Owned(eval_not(eval_expr(inner, row)?.as_ref())?)),
        BoundExpr::Binary { left, op, right } => {
            Ok(Cow::Owned(eval_binary(left, *op, right, |e| {
                eval_expr(e, row)
            })?))
        }
    }
}

fn compare_values(left: &Value, op: BinaryOp, right: &Value) -> Result<Value> {
    if matches!(left, Value::Null) || matches!(right, Value::Null) {
        return Ok(Value::Null);
    }

    if op == BinaryOp::Like {
        return match (left, right) {
            (Value::Text(text), Value::Text(pattern)) => {
                Ok(Value::Bool(sql_like_match(text, pattern)))
            }
            _ => Err(DbError::ExecutionError(format!(
                "LIKE requiere dos cadenas TEXT, se recibió {} y {}",
                left.type_name(),
                right.type_name()
            ))),
        };
    }

    let ordering = match (left, right) {
        (Value::Int(a), Value::Int(b)) => a.cmp(b),
        (Value::Float(a), Value::Float(b)) => a.total_cmp(b),
        (Value::Int(a), Value::Float(b)) => (*a as f64).total_cmp(b),
        (Value::Float(a), Value::Int(b)) => a.total_cmp(&(*b as f64)),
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
        BinaryOp::Like | BinaryOp::And | BinaryOp::Or => unreachable!(),
    };
    Ok(Value::Bool(matched))
}

/// Coincidencia SQL `LIKE` (`%` = 0 o más caracteres, `_` = exactamente 1 carácter)
/// en tiempo `O(N * M)` sin backtracking exponencial.
fn sql_like_match(text: &str, pattern: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    let (mut ti, mut pi) = (0usize, 0usize);
    let (mut star_pi, mut star_ti) = (None, 0usize);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '_' || p[pi] == t[ti]) {
            ti += 1;
            pi += 1;
        } else if pi < p.len() && p[pi] == '%' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '%' {
        pi += 1;
    }
    pi == p.len()
}

/// Divide un script `.sql` en sentencias individuales separadas por `;`,
/// ignorando puntos y coma dentro de cadenas `'...'` y comentarios `-- ...`.
pub fn split_sql_statements(script: &str) -> Result<Vec<String>> {
    let bytes = script.as_bytes();
    let mut statements = Vec::new();
    let mut current = String::new();
    let mut i = 0;
    let mut in_string = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if b == b'\'' {
                current.push('\'');
                i += 1;
                if i < bytes.len() && bytes[i] == b'\'' {
                    current.push('\'');
                    i += 1;
                } else {
                    in_string = false;
                }
            } else {
                let ch = script[i..].chars().next().unwrap();
                current.push(ch);
                i += ch.len_utf8();
            }
            continue;
        }

        if b == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'\n' {
                current.push('\n');
                i += 1;
            }
            continue;
        }

        if b == b'\'' {
            in_string = true;
            current.push('\'');
            i += 1;
            continue;
        }

        if b == b';' {
            let trimmed = current.trim();
            if !trimmed.is_empty() {
                statements.push(format!("{trimmed};"));
            }
            current.clear();
            i += 1;
            continue;
        }

        let ch = script[i..].chars().next().unwrap();
        current.push(ch);
        i += ch.len_utf8();
    }

    if in_string {
        return Err(DbError::SyntaxError(
            "cadena de texto sin cerrar en el script SQL".into(),
        ));
    }

    let trailing = current.trim();
    if !trailing.is_empty() {
        statements.push(trailing.to_string());
    }

    Ok(statements)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executes_full_crud_lifecycle() {
        let mut executor = Executor::new();

        assert_eq!(
            executor.execute(Command::Empty).unwrap(),
            ExecutionResult::NoOp
        );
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
        assert_eq!(
            executor.execute(Command::Exit).unwrap(),
            ExecutionResult::Exit
        );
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
