use crate::error::{DbError, Result};
use crate::lexer::{Keyword, Lexer, Token, TokenKind};

/// Tipos de datos soportados en las columnas de una tabla SQL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataType {
    Int,
    Text,
    Bool,
}

/// Definición de una columna en `CREATE TABLE`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnDef {
    pub name: String,
    pub data_type: DataType,
    pub primary_key: bool,
}

/// Valor literal dentro de una sentencia SQL (`1`, `'Carlos'`, `TRUE`, `NULL`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Literal {
    Int(i64),
    Text(String),
    Bool(bool),
    Null,
}

/// Operadores binarios de comparación y lógica en cláusulas `WHERE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    And,
    Or,
}

/// Árbol de expresiones booleanas y de comparación para `WHERE`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expr {
    Column(String),
    Literal(Literal),
    UnaryNot(Box<Expr>),
    Binary {
        left: Box<Expr>,
        op: BinaryOp,
        right: Box<Expr>,
    },
}

/// Proyección solicitada en `SELECT`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectColumns {
    /// `SELECT *`
    All,
    /// `SELECT col1, col2, ...`
    Named(Vec<String>),
}

/// Cláusula `ORDER BY <columna> [ASC | DESC]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderByClause {
    pub column: String,
    pub ascending: bool,
}

/// Árbol de sintaxis abstracta (AST) de una sentencia SQL completa.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Statement {
    CreateTable {
        name: String,
        columns: Vec<ColumnDef>,
    },
    CreateIndex {
        name: String,
        table: String,
        column: String,
    },
    Insert {
        table: String,
        columns: Option<Vec<String>>,
        values: Vec<Literal>,
    },
    Select {
        columns: SelectColumns,
        table: String,
        filter: Option<Expr>,
        order_by: Option<OrderByClause>,
        limit: Option<usize>,
    },
    Delete {
        table: String,
        filter: Option<Expr>,
    },
    DropTable {
        name: String,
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
            TokenKind::Keyword(Keyword::Insert) => self.parse_insert(),
            TokenKind::Keyword(Keyword::Select) => self.parse_select(),
            TokenKind::Keyword(Keyword::Delete) => self.parse_delete(),
            TokenKind::Keyword(Keyword::Drop) => self.parse_drop_table(),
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

    fn parse_create_table_body(&mut self) -> Result<Statement> {
        self.expect_keyword(Keyword::Table)?;
        let name = self.expect_identifier("nombre de tabla")?;
        self.expect_token(&TokenKind::LParen, "'('")?;

        let mut columns = Vec::new();
        loop {
            let col_name = self.expect_identifier("nombre de columna")?;
            let data_type = self.parse_data_type()?;
            let primary_key = if self.peek_kind() == &TokenKind::Keyword(Keyword::Primary) {
                self.advance();
                self.expect_keyword(Keyword::Key)?;
                true
            } else {
                false
            };
            columns.push(ColumnDef {
                name: col_name,
                data_type,
                primary_key,
            });

            if self.peek_kind() == &TokenKind::Comma {
                self.advance();
            } else {
                break;
            }
        }

        self.expect_token(&TokenKind::RParen, "')'")?;
        Ok(Statement::CreateTable { name, columns })
    }

    fn parse_create_index_body(&mut self) -> Result<Statement> {
        self.expect_keyword(Keyword::Index)?;
        let name = self.expect_identifier("nombre de índice")?;
        self.expect_keyword(Keyword::On)?;
        let table = self.expect_identifier("nombre de tabla")?;
        self.expect_token(&TokenKind::LParen, "'('")?;
        let column = self.expect_identifier("nombre de columna")?;
        self.expect_token(&TokenKind::RParen, "')'")?;
        Ok(Statement::CreateIndex {
            name,
            table,
            column,
        })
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

    fn parse_select(&mut self) -> Result<Statement> {
        self.expect_keyword(Keyword::Select)?;

        let columns = if self.peek_kind() == &TokenKind::Star {
            self.advance();
            SelectColumns::All
        } else {
            let mut cols = Vec::new();
            loop {
                cols.push(self.expect_identifier("nombre de columna")?);
                if self.peek_kind() == &TokenKind::Comma {
                    self.advance();
                } else {
                    break;
                }
            }
            SelectColumns::Named(cols)
        };

        self.expect_keyword(Keyword::From)?;
        let table = self.expect_identifier("nombre de tabla")?;

        let filter = if self.peek_kind() == &TokenKind::Keyword(Keyword::Where) {
            self.advance();
            Some(self.parse_expr()?)
        } else {
            None
        };

        let order_by = if self.peek_kind() == &TokenKind::Keyword(Keyword::Order) {
            self.advance();
            self.expect_keyword(Keyword::By)?;
            let column = self.expect_identifier("columna para ORDER BY")?;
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

        Ok(Statement::Select {
            columns,
            table,
            filter,
            order_by,
            limit,
        })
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

    fn parse_drop_table(&mut self) -> Result<Statement> {
        self.expect_keyword(Keyword::Drop)?;
        self.expect_keyword(Keyword::Table)?;
        let name = self.expect_identifier("nombre de tabla")?;
        Ok(Statement::DropTable { name })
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
            TokenKind::Identifier(name) => {
                self.advance();
                Ok(Expr::Column(name))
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
    fn parses_create_index_order_by_limit_and_explain() {
        assert_eq!(
            Parser::parse_sql("CREATE INDEX idx_age ON users (age);").unwrap(),
            Statement::CreateIndex {
                name: "idx_age".into(),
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
            Statement::Explain(Box::new(Statement::Select {
                columns: SelectColumns::Named(vec!["name".into()]),
                table: "users".into(),
                filter: Some(Expr::Binary {
                    left: Box::new(Expr::Column("age".into())),
                    op: BinaryOp::Gt,
                    right: Box::new(Expr::Literal(Literal::Int(18))),
                }),
                order_by: Some(OrderByClause {
                    column: "age".into(),
                    ascending: false,
                }),
                limit: Some(5),
            }))
        );
    }

    #[test]
    fn parses_insert_with_negative_int_and_null() {
        let stmt =
            Parser::parse_sql("INSERT INTO items (id, label, delta) VALUES (1, NULL, -42);")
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
            Statement::Select {
                columns: SelectColumns::Named(vec!["name".into()]),
                table: "users".into(),
                filter: Some(Expr::Binary {
                    left: Box::new(Expr::Binary {
                        left: Box::new(Expr::Column("a".into())),
                        op: BinaryOp::Eq,
                        right: Box::new(Expr::Literal(Literal::Int(1))),
                    }),
                    op: BinaryOp::Or,
                    right: Box::new(Expr::Binary {
                        left: Box::new(Expr::Binary {
                            left: Box::new(Expr::Column("b".into())),
                            op: BinaryOp::Eq,
                            right: Box::new(Expr::Literal(Literal::Int(2))),
                        }),
                        op: BinaryOp::And,
                        right: Box::new(Expr::Binary {
                            left: Box::new(Expr::Column("c".into())),
                            op: BinaryOp::Gt,
                            right: Box::new(Expr::Literal(Literal::Int(3))),
                        }),
                    }),
                }),
                order_by: None,
                limit: None,
            }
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
