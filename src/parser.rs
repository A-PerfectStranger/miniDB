use std::fmt;

use crate::error::{DbError, Result};
use crate::lexer::{Keyword, Lexer, Token, TokenKind};

/// Tipos de datos soportados en las columnas de una tabla SQL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataType {
    Int,
    Text,
    Bool,
}

/// Definición de una columna en `CREATE TABLE` o `ALTER TABLE ADD COLUMN`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnDef {
    pub name: String,
    pub data_type: DataType,
    pub primary_key: bool,
}

/// Referencia a una columna, opcionalmente calificada con el nombre de su tabla (`users.age` o `age`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnRef {
    pub table: Option<String>,
    pub column: String,
}

impl ColumnRef {
    pub fn unqualified(name: impl Into<String>) -> Self {
        Self {
            table: None,
            column: name.into(),
        }
    }

    pub fn qualified(table: impl Into<String>, column: impl Into<String>) -> Self {
        Self {
            table: Some(table.into()),
            column: column.into(),
        }
    }
}

impl fmt::Display for ColumnRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.table {
            Some(t) => write!(f, "{t}.{}", self.column),
            None => write!(f, "{}", self.column),
        }
    }
}

/// Valor literal dentro de una sentencia SQL (`1`, `'Carlos'`, `TRUE`, `NULL`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Literal {
    Int(i64),
    Text(String),
    Bool(bool),
    Null,
}

/// Operadores binarios de comparación, coincidencia (`LIKE`) y lógica en `WHERE`/`HAVING`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    Like,
    And,
    Or,
}

/// Funciones de agregación SQL soportadas en `SELECT` y `HAVING`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AggFunc {
    CountStar,
    Count(ColumnRef),
    Sum(ColumnRef),
    Avg(ColumnRef),
    Min(ColumnRef),
    Max(ColumnRef),
}

impl fmt::Display for AggFunc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AggFunc::CountStar => write!(f, "COUNT(*)"),
            AggFunc::Count(c) => write!(f, "COUNT({c})"),
            AggFunc::Sum(c) => write!(f, "SUM({c})"),
            AggFunc::Avg(c) => write!(f, "AVG({c})"),
            AggFunc::Min(c) => write!(f, "MIN({c})"),
            AggFunc::Max(c) => write!(f, "MAX({c})"),
        }
    }
}

/// Árbol de expresiones booleanas y de comparación para `WHERE` y `HAVING`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expr {
    Column(ColumnRef),
    Literal(Literal),
    Aggregate(AggFunc),
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
    UnaryNot(Box<Expr>),
    Binary {
        left: Box<Expr>,
        op: BinaryOp,
        right: Box<Expr>,
    },
}

/// Elemento individual en la lista de proyección de un `SELECT`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectItem {
    /// `*`
    All,
    /// Columna (`name` o `users.name`)
    Column(ColumnRef),
    /// Agregación (`COUNT(*)`, `SUM(amount)`, `AVG(age)`, ...)
    Aggregate(AggFunc),
}

/// Tipo de JOIN soportado.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
}

/// Cláusula `[INNER | LEFT [OUTER]] JOIN <table> ON <left> = <right>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinClause {
    pub kind: JoinKind,
    pub table: String,
    pub left: ColumnRef,
    pub right: ColumnRef,
}

/// Cláusula `ORDER BY <columna> [ASC | DESC]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderByClause {
    pub column: ColumnRef,
    pub ascending: bool,
}

/// Cuerpo completo de una sentencia `SELECT` (alojado en `Box` para mantener pequeño el `Statement`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectStmt {
    pub distinct: bool,
    pub items: Vec<SelectItem>,
    pub table: String,
    pub join: Option<JoinClause>,
    pub filter: Option<Expr>,
    pub group_by: Option<ColumnRef>,
    pub having: Option<Expr>,
    pub order_by: Option<OrderByClause>,
    pub limit: Option<usize>,
}

/// Árbol de sintaxis abstracta (AST) de una sentencia SQL completa.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Statement {
    CreateTable {
        name: String,
        if_not_exists: bool,
        columns: Vec<ColumnDef>,
    },
    CreateIndex {
        name: String,
        if_not_exists: bool,
        table: String,
        column: String,
    },
    AlterTableAddColumn {
        table: String,
        column: ColumnDef,
    },
    Insert {
        table: String,
        columns: Option<Vec<String>>,
        values: Vec<Literal>,
    },
    Update {
        table: String,
        assignments: Vec<(String, Literal)>,
        filter: Option<Expr>,
    },
    Select(Box<SelectStmt>),
    Delete {
        table: String,
        filter: Option<Expr>,
    },
    DropTable {
        name: String,
        if_exists: bool,
    },
    DropIndex {
        name: String,
        if_exists: bool,
    },
    ShowTables,
    Begin,
    Commit,
    Rollback,
    Explain(Box<Statement>),
}

/// Analizador sintáctico de descenso recursivo (*Recursive Descent Parser*).
pub struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    pub fn new(tokens: Vec<Token>) -> Self {
        Self { tokens, pos: 0 }
    }

    /// Atajo conveniente: ejecuta `Lexer::tokenize` y luego construye el AST [`Statement`].
    pub fn parse_sql(sql: &str) -> Result<Statement> {
        let tokens = Lexer::tokenize(sql)?;
        let mut parser = Self::new(tokens);
        parser.parse_statement()
    }

    /// Analiza una sentencia SQL (con punto y coma opcional al final).
    pub fn parse_statement(&mut self) -> Result<Statement> {
        // Limitar tanto la recursión del parser como la profundidad del AST
        // que después recorren el planificador y el ejecutor (incluido DROP de Box).
        let mut nesting = 0usize;
        let mut operators = 0;
        for token in &self.tokens {
            match token.kind {
                TokenKind::LParen | TokenKind::Keyword(Keyword::Explain) => nesting += 1,
                TokenKind::RParen => nesting = nesting.saturating_sub(1),
                TokenKind::Keyword(Keyword::Not | Keyword::And | Keyword::Or) => operators += 1,
                _ => continue,
            }
            if nesting > 32 || operators > 128 {
                return Err(DbError::SyntaxError(
                    "sentencia SQL demasiado compleja".into(),
                ));
            }
        }
        let stmt = self.parse_statement_inner()?;

        if self.peek_kind() == &TokenKind::Semicolon {
            self.advance();
        }

        if self.peek_kind() != &TokenKind::Eof {
            return Err(DbError::SyntaxError(format!(
                "tokens inesperados después del final de la sentencia en la posición {}",
                self.current().position
            )));
        }

        Ok(stmt)
    }

    fn parse_statement_inner(&mut self) -> Result<Statement> {
        match self.peek_kind() {
            TokenKind::Keyword(Keyword::Create) => self.parse_create(),
            TokenKind::Keyword(Keyword::Alter) => self.parse_alter_table(),
            TokenKind::Keyword(Keyword::Insert) => self.parse_insert(),
            TokenKind::Keyword(Keyword::Update) => self.parse_update(),
            TokenKind::Keyword(Keyword::Select) => self.parse_select(),
            TokenKind::Keyword(Keyword::Delete) => self.parse_delete(),
            TokenKind::Keyword(Keyword::Drop) => self.parse_drop(),
            TokenKind::Keyword(Keyword::Show) => self.parse_show_tables(),
            TokenKind::Keyword(Keyword::Begin) => {
                self.advance();
                if self.peek_kind() == &TokenKind::Keyword(Keyword::Transaction) {
                    self.advance();
                }
                Ok(Statement::Begin)
            }
            TokenKind::Keyword(Keyword::Commit) => {
                self.advance();
                Ok(Statement::Commit)
            }
            TokenKind::Keyword(Keyword::Rollback) => {
                self.advance();
                Ok(Statement::Rollback)
            }
            TokenKind::Keyword(Keyword::Explain) => {
                self.advance();
                let inner = self.parse_statement_inner()?;
                Ok(Statement::Explain(Box::new(inner)))
            }
            TokenKind::Eof => Err(DbError::SyntaxError("consulta SQL vacía".into())),
            other => Err(DbError::SyntaxError(format!(
                "sentencia SQL inesperada cerca de {other:?} en la posición {}",
                self.current().position
            ))),
        }
    }

    fn parse_create(&mut self) -> Result<Statement> {
        self.expect_keyword(Keyword::Create)?;
        match self.peek_kind() {
            TokenKind::Keyword(Keyword::Table) => self.parse_create_table_body(),
            TokenKind::Keyword(Keyword::Index) => self.parse_create_index_body(),
            other => Err(DbError::SyntaxError(format!(
                "se esperaba TABLE o INDEX después de CREATE, se encontró {other:?} en la posición {}",
                self.current().position
            ))),
        }
    }

    fn parse_if_not_exists(&mut self) -> Result<bool> {
        if self.peek_kind() == &TokenKind::Keyword(Keyword::If) {
            self.advance();
            self.expect_keyword(Keyword::Not)?;
            self.expect_keyword(Keyword::Exists)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn parse_if_exists(&mut self) -> Result<bool> {
        if self.peek_kind() == &TokenKind::Keyword(Keyword::If) {
            self.advance();
            self.expect_keyword(Keyword::Exists)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn parse_create_table_body(&mut self) -> Result<Statement> {
        self.expect_keyword(Keyword::Table)?;
        let if_not_exists = self.parse_if_not_exists()?;
        let name = self.expect_identifier("nombre de tabla")?;
        self.expect_token(&TokenKind::LParen, "'('")?;

        let mut columns = Vec::new();
        loop {
            columns.push(self.parse_column_def()?);
            if self.peek_kind() == &TokenKind::Comma {
                self.advance();
            } else {
                break;
            }
        }

        self.expect_token(&TokenKind::RParen, "')'")?;
        Ok(Statement::CreateTable {
            name,
            if_not_exists,
            columns,
        })
    }

    fn parse_column_def(&mut self) -> Result<ColumnDef> {
        let col_name = self.expect_identifier("nombre de columna")?;
        let data_type = self.parse_data_type()?;
        let primary_key = if self.peek_kind() == &TokenKind::Keyword(Keyword::Primary) {
            self.advance();
            self.expect_keyword(Keyword::Key)?;
            true
        } else {
            false
        };
        Ok(ColumnDef {
            name: col_name,
            data_type,
            primary_key,
        })
    }

    fn parse_create_index_body(&mut self) -> Result<Statement> {
        self.expect_keyword(Keyword::Index)?;
        let if_not_exists = self.parse_if_not_exists()?;
        let name = self.expect_identifier("nombre de índice")?;
        self.expect_keyword(Keyword::On)?;
        let table = self.expect_identifier("nombre de tabla")?;
        self.expect_token(&TokenKind::LParen, "'('")?;
        let column = self.expect_identifier("nombre de columna")?;
        self.expect_token(&TokenKind::RParen, "')'")?;
        Ok(Statement::CreateIndex {
            name,
            if_not_exists,
            table,
            column,
        })
    }

    fn parse_alter_table(&mut self) -> Result<Statement> {
        self.expect_keyword(Keyword::Alter)?;
        self.expect_keyword(Keyword::Table)?;
        let table = self.expect_identifier("nombre de tabla")?;
        self.expect_keyword(Keyword::Add)?;
        if self.peek_kind() == &TokenKind::Keyword(Keyword::Column) {
            self.advance();
        }
        let column = self.parse_column_def()?;
        Ok(Statement::AlterTableAddColumn { table, column })
    }

    fn parse_data_type(&mut self) -> Result<DataType> {
        match self.peek_kind() {
            TokenKind::Keyword(Keyword::Int) => {
                self.advance();
                Ok(DataType::Int)
            }
            TokenKind::Keyword(Keyword::Text) => {
                self.advance();
                Ok(DataType::Text)
            }
            TokenKind::Keyword(Keyword::Bool) => {
                self.advance();
                Ok(DataType::Bool)
            }
            other => Err(DbError::SyntaxError(format!(
                "se esperaba un tipo de dato (INT, TEXT o BOOL), se encontró {other:?} en la posición {}",
                self.current().position
            ))),
        }
    }

    fn parse_insert(&mut self) -> Result<Statement> {
        self.expect_keyword(Keyword::Insert)?;
        self.expect_keyword(Keyword::Into)?;
        let table = self.expect_identifier("nombre de tabla")?;

        let columns = if self.peek_kind() == &TokenKind::LParen {
            self.advance();
            let mut cols = Vec::new();
            loop {
                cols.push(self.expect_identifier("nombre de columna")?);
                if self.peek_kind() == &TokenKind::Comma {
                    self.advance();
                } else {
                    break;
                }
            }
            self.expect_token(&TokenKind::RParen, "')'")?;
            Some(cols)
        } else {
            None
        };

        self.expect_keyword(Keyword::Values)?;
        self.expect_token(&TokenKind::LParen, "'('")?;

        let mut values = Vec::new();
        loop {
            values.push(self.parse_literal()?);
            if self.peek_kind() == &TokenKind::Comma {
                self.advance();
            } else {
                break;
            }
        }

        self.expect_token(&TokenKind::RParen, "')'")?;
        Ok(Statement::Insert {
            table,
            columns,
            values,
        })
    }

    fn parse_update(&mut self) -> Result<Statement> {
        self.expect_keyword(Keyword::Update)?;
        let table = self.expect_identifier("nombre de tabla")?;
        self.expect_keyword(Keyword::Set)?;

        let mut assignments = Vec::new();
        loop {
            let col = self.expect_identifier("nombre de columna")?;
            self.expect_token(&TokenKind::Eq, "'='")?;
            let val = self.parse_literal()?;
            assignments.push((col, val));

            if self.peek_kind() == &TokenKind::Comma {
                self.advance();
            } else {
                break;
            }
        }

        let filter = if self.peek_kind() == &TokenKind::Keyword(Keyword::Where) {
            self.advance();
            Some(self.parse_expr()?)
        } else {
            None
        };

        Ok(Statement::Update {
            table,
            assignments,
            filter,
        })
    }

    fn parse_select(&mut self) -> Result<Statement> {
        self.expect_keyword(Keyword::Select)?;

        let distinct = if self.peek_kind() == &TokenKind::Keyword(Keyword::Distinct) {
            self.advance();
            true
        } else {
            false
        };

        let mut items = Vec::new();
        loop {
            items.push(self.parse_select_item()?);
            if self.peek_kind() == &TokenKind::Comma {
                self.advance();
            } else {
                break;
            }
        }

        self.expect_keyword(Keyword::From)?;
        let table = self.expect_identifier("nombre de tabla")?;

        // `[INNER | LEFT [OUTER]] JOIN <tabla> ON <col1> = <col2>` opcional
        let join = match self.peek_kind() {
            TokenKind::Keyword(Keyword::Inner) | TokenKind::Keyword(Keyword::Join) => {
                if self.peek_kind() == &TokenKind::Keyword(Keyword::Inner) {
                    self.advance();
                }
                self.expect_keyword(Keyword::Join)?;
                Some(self.parse_join_tail(JoinKind::Inner)?)
            }
            TokenKind::Keyword(Keyword::Left) => {
                self.advance();
                if self.peek_kind() == &TokenKind::Keyword(Keyword::Outer) {
                    self.advance();
                }
                self.expect_keyword(Keyword::Join)?;
                Some(self.parse_join_tail(JoinKind::Left)?)
            }
            _ => None,
        };

        let filter = if self.peek_kind() == &TokenKind::Keyword(Keyword::Where) {
            self.advance();
            Some(self.parse_expr()?)
        } else {
            None
        };

        let group_by = if self.peek_kind() == &TokenKind::Keyword(Keyword::Group) {
            self.advance();
            self.expect_keyword(Keyword::By)?;
            Some(self.parse_column_ref("columna en GROUP BY")?)
        } else {
            None
        };

        let having = if self.peek_kind() == &TokenKind::Keyword(Keyword::Having) {
            self.advance();
            Some(self.parse_expr()?)
        } else {
            None
        };

        let order_by = if self.peek_kind() == &TokenKind::Keyword(Keyword::Order) {
            self.advance();
            self.expect_keyword(Keyword::By)?;
            let column = self.parse_column_ref("columna para ORDER BY")?;
            let ascending = match self.peek_kind() {
                TokenKind::Keyword(Keyword::Asc) => {
                    self.advance();
                    true
                }
                TokenKind::Keyword(Keyword::Desc) => {
                    self.advance();
                    false
                }
                _ => true,
            };
            Some(OrderByClause { column, ascending })
        } else {
            None
        };

        let limit = if self.peek_kind() == &TokenKind::Keyword(Keyword::Limit) {
            let pos = self.current().position;
            self.advance();
            match self.peek_kind().clone() {
                TokenKind::Integer(n) if n >= 0 => {
                    self.advance();
                    Some(n as usize)
                }
                other => {
                    return Err(DbError::SyntaxError(format!(
                        "LIMIT requiere un entero no negativo, se encontró {other:?} en la posición {pos}"
                    )));
                }
            }
        } else {
            None
        };

        Ok(Statement::Select(Box::new(SelectStmt {
            distinct,
            items,
            table,
            join,
            filter,
            group_by,
            having,
            order_by,
            limit,
        })))
    }

    fn parse_join_tail(&mut self, kind: JoinKind) -> Result<JoinClause> {
        let join_table = self.expect_identifier("nombre de tabla en JOIN")?;
        self.expect_keyword(Keyword::On)?;
        let left = self.parse_column_ref("columna izquierda en ON")?;
        self.expect_token(&TokenKind::Eq, "'='")?;
        let right = self.parse_column_ref("columna derecha en ON")?;
        Ok(JoinClause {
            kind,
            table: join_table,
            left,
            right,
        })
    }

    fn parse_select_item(&mut self) -> Result<SelectItem> {
        match self.peek_kind() {
            TokenKind::Star => {
                self.advance();
                Ok(SelectItem::All)
            }
            TokenKind::Keyword(
                Keyword::Count | Keyword::Sum | Keyword::Avg | Keyword::Min | Keyword::Max,
            ) => Ok(SelectItem::Aggregate(self.parse_agg_func()?)),
            _ => Ok(SelectItem::Column(
                self.parse_column_ref("nombre de columna")?,
            )),
        }
    }

    fn parse_agg_func(&mut self) -> Result<AggFunc> {
        match self.peek_kind() {
            TokenKind::Keyword(Keyword::Count) => {
                self.advance();
                self.expect_token(&TokenKind::LParen, "'('")?;
                let agg = if self.peek_kind() == &TokenKind::Star {
                    self.advance();
                    AggFunc::CountStar
                } else {
                    AggFunc::Count(self.parse_column_ref("columna en COUNT")?)
                };
                self.expect_token(&TokenKind::RParen, "')'")?;
                Ok(agg)
            }
            TokenKind::Keyword(Keyword::Sum) => {
                self.advance();
                self.expect_token(&TokenKind::LParen, "'('")?;
                let col = self.parse_column_ref("columna en SUM")?;
                self.expect_token(&TokenKind::RParen, "')'")?;
                Ok(AggFunc::Sum(col))
            }
            TokenKind::Keyword(Keyword::Avg) => {
                self.advance();
                self.expect_token(&TokenKind::LParen, "'('")?;
                let col = self.parse_column_ref("columna en AVG")?;
                self.expect_token(&TokenKind::RParen, "')'")?;
                Ok(AggFunc::Avg(col))
            }
            TokenKind::Keyword(Keyword::Min) => {
                self.advance();
                self.expect_token(&TokenKind::LParen, "'('")?;
                let col = self.parse_column_ref("columna en MIN")?;
                self.expect_token(&TokenKind::RParen, "')'")?;
                Ok(AggFunc::Min(col))
            }
            TokenKind::Keyword(Keyword::Max) => {
                self.advance();
                self.expect_token(&TokenKind::LParen, "'('")?;
                let col = self.parse_column_ref("columna en MAX")?;
                self.expect_token(&TokenKind::RParen, "')'")?;
                Ok(AggFunc::Max(col))
            }
            other => Err(DbError::SyntaxError(format!(
                "se esperaba función agregada, se encontró {other:?}"
            ))),
        }
    }

    fn parse_column_ref(&mut self, role: &str) -> Result<ColumnRef> {
        let first = self.expect_identifier(role)?;
        if self.peek_kind() == &TokenKind::Dot {
            self.advance();
            let col = self.expect_identifier("nombre de columna después de '.'")?;
            Ok(ColumnRef::qualified(first, col))
        } else {
            Ok(ColumnRef::unqualified(first))
        }
    }

    fn parse_delete(&mut self) -> Result<Statement> {
        self.expect_keyword(Keyword::Delete)?;
        self.expect_keyword(Keyword::From)?;
        let table = self.expect_identifier("nombre de tabla")?;

        let filter = if self.peek_kind() == &TokenKind::Keyword(Keyword::Where) {
            self.advance();
            Some(self.parse_expr()?)
        } else {
            None
        };

        Ok(Statement::Delete { table, filter })
    }

    fn parse_drop(&mut self) -> Result<Statement> {
        self.expect_keyword(Keyword::Drop)?;
        match self.peek_kind() {
            TokenKind::Keyword(Keyword::Table) => {
                self.advance();
                let if_exists = self.parse_if_exists()?;
                let name = self.expect_identifier("nombre de tabla")?;
                Ok(Statement::DropTable { name, if_exists })
            }
            TokenKind::Keyword(Keyword::Index) => {
                self.advance();
                let if_exists = self.parse_if_exists()?;
                let name = self.expect_identifier("nombre de índice")?;
                Ok(Statement::DropIndex { name, if_exists })
            }
            other => Err(DbError::SyntaxError(format!(
                "se esperaba TABLE o INDEX después de DROP, se encontró {other:?} en la posición {}",
                self.current().position
            ))),
        }
    }

    fn parse_show_tables(&mut self) -> Result<Statement> {
        self.expect_keyword(Keyword::Show)?;
        self.expect_keyword(Keyword::Tables)?;
        Ok(Statement::ShowTables)
    }

    fn parse_expr(&mut self) -> Result<Expr> {
        self.parse_or()
    }

    fn parse_or(&mut self) -> Result<Expr> {
        let mut left = self.parse_and()?;
        while self.peek_kind() == &TokenKind::Keyword(Keyword::Or) {
            self.advance();
            let right = self.parse_and()?;
            left = Expr::Binary {
                left: Box::new(left),
                op: BinaryOp::Or,
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Expr> {
        let mut left = self.parse_not()?;
        while self.peek_kind() == &TokenKind::Keyword(Keyword::And) {
            self.advance();
            let right = self.parse_not()?;
            left = Expr::Binary {
                left: Box::new(left),
                op: BinaryOp::And,
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_not(&mut self) -> Result<Expr> {
        if self.peek_kind() == &TokenKind::Keyword(Keyword::Not) {
            self.advance();
            let expr = self.parse_not()?;
            return Ok(Expr::UnaryNot(Box::new(expr)));
        }
        self.parse_comparison()
    }

    fn parse_comparison(&mut self) -> Result<Expr> {
        let left = self.parse_primary()?;

        // `IS [NOT] NULL`
        if self.peek_kind() == &TokenKind::Keyword(Keyword::Is) {
            self.advance();
            let negated = if self.peek_kind() == &TokenKind::Keyword(Keyword::Not) {
                self.advance();
                true
            } else {
                false
            };
            self.expect_keyword(Keyword::Null)?;
            return Ok(Expr::IsNull {
                expr: Box::new(left),
                negated,
            });
        }

        // `[NOT] BETWEEN a AND b` -> desazucarado a `(left >= a) AND (left <= b)` para aprovechar el B+ Tree!
        let negated_pred = if self.peek_kind() == &TokenKind::Keyword(Keyword::Not)
            && matches!(
                self.peek_next_kind(),
                Some(TokenKind::Keyword(Keyword::Like | Keyword::Between))
            ) {
            self.advance();
            true
        } else {
            false
        };

        if self.peek_kind() == &TokenKind::Keyword(Keyword::Between) {
            self.advance();
            let low = self.parse_primary()?;
            self.expect_keyword(Keyword::And)?;
            let high = self.parse_primary()?;
            let between_expr = Expr::Binary {
                left: Box::new(Expr::Binary {
                    left: Box::new(left.clone()),
                    op: BinaryOp::GtEq,
                    right: Box::new(low),
                }),
                op: BinaryOp::And,
                right: Box::new(Expr::Binary {
                    left: Box::new(left),
                    op: BinaryOp::LtEq,
                    right: Box::new(high),
                }),
            };
            return Ok(if negated_pred {
                Expr::UnaryNot(Box::new(between_expr))
            } else {
                between_expr
            });
        }

        if self.peek_kind() == &TokenKind::Keyword(Keyword::Like) {
            self.advance();
            let pattern = self.parse_primary()?;
            let like_expr = Expr::Binary {
                left: Box::new(left),
                op: BinaryOp::Like,
                right: Box::new(pattern),
            };
            return Ok(if negated_pred {
                Expr::UnaryNot(Box::new(like_expr))
            } else {
                like_expr
            });
        }

        let op = match self.peek_kind() {
            TokenKind::Eq => Some(BinaryOp::Eq),
            TokenKind::NotEq => Some(BinaryOp::NotEq),
            TokenKind::Lt => Some(BinaryOp::Lt),
            TokenKind::LtEq => Some(BinaryOp::LtEq),
            TokenKind::Gt => Some(BinaryOp::Gt),
            TokenKind::GtEq => Some(BinaryOp::GtEq),
            _ => None,
        };

        if let Some(op) = op {
            self.advance();
            let right = self.parse_primary()?;
            Ok(Expr::Binary {
                left: Box::new(left),
                op,
                right: Box::new(right),
            })
        } else {
            Ok(left)
        }
    }

    fn parse_primary(&mut self) -> Result<Expr> {
        match self.peek_kind().clone() {
            TokenKind::LParen => {
                self.advance();
                let expr = self.parse_expr()?;
                self.expect_token(&TokenKind::RParen, "')'")?;
                Ok(expr)
            }
            TokenKind::Keyword(
                Keyword::Count | Keyword::Sum | Keyword::Avg | Keyword::Min | Keyword::Max,
            ) => Ok(Expr::Aggregate(self.parse_agg_func()?)),
            TokenKind::Identifier(_) => {
                let col_ref = self.parse_column_ref("nombre de columna")?;
                Ok(Expr::Column(col_ref))
            }
            TokenKind::Integer(_)
            | TokenKind::Minus
            | TokenKind::StringLiteral(_)
            | TokenKind::Keyword(Keyword::True | Keyword::False | Keyword::Null) => {
                Ok(Expr::Literal(self.parse_literal()?))
            }
            other => Err(DbError::SyntaxError(format!(
                "se esperaba una columna, literal o '(', se encontró {other:?} en la posición {}",
                self.current().position
            ))),
        }
    }

    fn parse_literal(&mut self) -> Result<Literal> {
        match self.peek_kind().clone() {
            TokenKind::Integer(n) => {
                self.advance();
                Ok(Literal::Int(n))
            }
            TokenKind::Minus => {
                let pos = self.current().position;
                self.advance();
                match self.peek_kind().clone() {
                    TokenKind::Integer(n) => {
                        self.advance();
                        let neg = n.checked_neg().ok_or_else(|| {
                            DbError::SyntaxError(format!(
                                "entero negativo fuera de rango en la posición {pos}"
                            ))
                        })?;
                        Ok(Literal::Int(neg))
                    }
                    other => Err(DbError::SyntaxError(format!(
                        "se esperaba un número después de '-', se encontró {other:?} en la posición {pos}"
                    ))),
                }
            }
            TokenKind::StringLiteral(s) => {
                self.advance();
                Ok(Literal::Text(s))
            }
            TokenKind::Keyword(Keyword::True) => {
                self.advance();
                Ok(Literal::Bool(true))
            }
            TokenKind::Keyword(Keyword::False) => {
                self.advance();
                Ok(Literal::Bool(false))
            }
            TokenKind::Keyword(Keyword::Null) => {
                self.advance();
                Ok(Literal::Null)
            }
            other => Err(DbError::SyntaxError(format!(
                "se esperaba un valor literal, se encontró {other:?} en la posición {}",
                self.current().position
            ))),
        }
    }

    fn current(&self) -> &Token {
        &self.tokens[self.pos]
    }

    fn peek_kind(&self) -> &TokenKind {
        &self.tokens[self.pos].kind
    }

    fn peek_next_kind(&self) -> Option<&TokenKind> {
        self.tokens.get(self.pos + 1).map(|t| &t.kind)
    }

    fn advance(&mut self) -> &Token {
        let tok = &self.tokens[self.pos];
        if self.pos + 1 < self.tokens.len() {
            self.pos += 1;
        }
        tok
    }

    fn expect_keyword(&mut self, expected: Keyword) -> Result<()> {
        if self.peek_kind() == &TokenKind::Keyword(expected) {
            self.advance();
            Ok(())
        } else {
            Err(DbError::SyntaxError(format!(
                "se esperaba la palabra clave {expected:?}, se encontró {:?} en la posición {}",
                self.peek_kind(),
                self.current().position
            )))
        }
    }

    fn expect_token(&mut self, expected: &TokenKind, label: &str) -> Result<()> {
        if self.peek_kind() == expected {
            self.advance();
            Ok(())
        } else {
            Err(DbError::SyntaxError(format!(
                "se esperaba {label}, se encontró {:?} en la posición {}",
                self.peek_kind(),
                self.current().position
            )))
        }
    }

    fn expect_identifier(&mut self, role: &str) -> Result<String> {
        match self.peek_kind().clone() {
            TokenKind::Identifier(name) => {
                self.advance();
                Ok(name)
            }
            other => Err(DbError::SyntaxError(format!(
                "se esperaba {role}, se encontró {other:?} en la posición {}",
                self.current().position
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_create_table_multiline() {
        let sql = "
            CREATE TABLE users (
                id INT PRIMARY KEY,
                name TEXT,
                age INT
            );
        ";
        let stmt = Parser::parse_sql(sql).unwrap();
        assert_eq!(
            stmt,
            Statement::CreateTable {
                name: "users".into(),
                if_not_exists: false,
                columns: vec![
                    ColumnDef {
                        name: "id".into(),
                        data_type: DataType::Int,
                        primary_key: true,
                    },
                    ColumnDef {
                        name: "name".into(),
                        data_type: DataType::Text,
                        primary_key: false,
                    },
                    ColumnDef {
                        name: "age".into(),
                        data_type: DataType::Int,
                        primary_key: false,
                    },
                ],
            }
        );
    }

    #[test]
    fn parses_update_join_and_aggregates() {
        assert_eq!(
            Parser::parse_sql("UPDATE users SET age = 26, name = 'Laura M' WHERE id = 2;").unwrap(),
            Statement::Update {
                table: "users".into(),
                assignments: vec![
                    ("age".into(), Literal::Int(26)),
                    ("name".into(), Literal::Text("Laura M".into())),
                ],
                filter: Some(Expr::Binary {
                    left: Box::new(Expr::Column(ColumnRef::unqualified("id"))),
                    op: BinaryOp::Eq,
                    right: Box::new(Expr::Literal(Literal::Int(2))),
                }),
            }
        );

        let join_sql = "SELECT DISTINCT users.name, COUNT(orders.id), SUM(orders.total) FROM users LEFT JOIN orders ON users.id = orders.user_id WHERE users.name LIKE 'L%' GROUP BY users.name HAVING COUNT(orders.id) > 0 ORDER BY users.name ASC;";
        let stmt = Parser::parse_sql(join_sql).unwrap();
        assert!(matches!(
            stmt,
            Statement::Select(ref sel)
                if sel.distinct
                    && matches!(sel.join, Some(JoinClause { kind: JoinKind::Left, .. }))
                    && sel.group_by.is_some()
                    && sel.having.is_some()
                    && sel.order_by.is_some()
        ));
    }

    #[test]
    fn parses_create_index_order_by_limit_and_explain() {
        assert_eq!(
            Parser::parse_sql("CREATE INDEX idx_age ON users (age);").unwrap(),
            Statement::CreateIndex {
                name: "idx_age".into(),
                if_not_exists: false,
                table: "users".into(),
                column: "age".into(),
            }
        );

        let stmt = Parser::parse_sql(
            "EXPLAIN SELECT name FROM users WHERE age > 18 ORDER BY age DESC LIMIT 5;",
        )
        .unwrap();
        assert_eq!(
            stmt,
            Statement::Explain(Box::new(Statement::Select(Box::new(SelectStmt {
                distinct: false,
                items: vec![SelectItem::Column(ColumnRef::unqualified("name"))],
                table: "users".into(),
                join: None,
                filter: Some(Expr::Binary {
                    left: Box::new(Expr::Column(ColumnRef::unqualified("age"))),
                    op: BinaryOp::Gt,
                    right: Box::new(Expr::Literal(Literal::Int(18))),
                }),
                group_by: None,
                having: None,
                order_by: Some(OrderByClause {
                    column: ColumnRef::unqualified("age"),
                    ascending: false,
                }),
                limit: Some(5),
            }))))
        );
    }

    #[test]
    fn parses_insert_with_negative_int_and_null() {
        let stmt = Parser::parse_sql("INSERT INTO items (id, label, delta) VALUES (1, NULL, -42);")
            .unwrap();
        assert_eq!(
            stmt,
            Statement::Insert {
                table: "items".into(),
                columns: Some(vec!["id".into(), "label".into(), "delta".into()]),
                values: vec![Literal::Int(1), Literal::Null, Literal::Int(-42)],
            }
        );
    }

    #[test]
    fn parses_select_with_operator_precedence() {
        let stmt =
            Parser::parse_sql("SELECT name FROM users WHERE a = 1 OR b = 2 AND c > 3;").unwrap();
        assert_eq!(
            stmt,
            Statement::Select(Box::new(SelectStmt {
                distinct: false,
                items: vec![SelectItem::Column(ColumnRef::unqualified("name"))],
                table: "users".into(),
                join: None,
                filter: Some(Expr::Binary {
                    left: Box::new(Expr::Binary {
                        left: Box::new(Expr::Column(ColumnRef::unqualified("a"))),
                        op: BinaryOp::Eq,
                        right: Box::new(Expr::Literal(Literal::Int(1))),
                    }),
                    op: BinaryOp::Or,
                    right: Box::new(Expr::Binary {
                        left: Box::new(Expr::Binary {
                            left: Box::new(Expr::Column(ColumnRef::unqualified("b"))),
                            op: BinaryOp::Eq,
                            right: Box::new(Expr::Literal(Literal::Int(2))),
                        }),
                        op: BinaryOp::And,
                        right: Box::new(Expr::Binary {
                            left: Box::new(Expr::Column(ColumnRef::unqualified("c"))),
                            op: BinaryOp::Gt,
                            right: Box::new(Expr::Literal(Literal::Int(3))),
                        }),
                    }),
                }),
                group_by: None,
                having: None,
                order_by: None,
                limit: None,
            }))
        );
    }

    #[test]
    fn rejects_malformed_sql() {
        assert!(matches!(
            Parser::parse_sql("SELECT FROM users;"),
            Err(DbError::SyntaxError(_))
        ));
        assert!(matches!(
            Parser::parse_sql("CREATE TABLE users ();"),
            Err(DbError::SyntaxError(_))
        ));
        assert!(matches!(
            Parser::parse_sql("SELECT * FROM users WHERE age > ;"),
            Err(DbError::SyntaxError(_))
        ));
    }
}
