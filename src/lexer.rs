use crate::error::{DbError, Result};

/// Palabras clave reservadas del subconjunto SQL de miniDB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keyword {
    Create,
    Table,
    Insert,
    Into,
    Values,
    Select,
    From,
    Where,
    And,
    Or,
    Not,
    Int,
    Text,
    Bool,
    True,
    False,
    Null,
    Delete,
    Drop,
    Show,
    Tables,
    Primary,
    Key,
    Order,
    By,
    Asc,
    Desc,
    Limit,
    Index,
    On,
    Explain,
    Begin,
    Commit,
    Rollback,
    Transaction,
    Update,
    Set,
    Inner,
    Join,
    Group,
    Count,
    Sum,
    Avg,
    Min,
    Max,
    Left,
    Outer,
    Having,
    Alter,
    Add,
    Column,
    Distinct,
    Is,
    Like,
    Between,
    If,
    Exists,
}

/// Tipos de tokens que produce el analizador léxico.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenKind {
    Keyword(Keyword),
    Identifier(String),
    Integer(i64),
    StringLiteral(String),
    LParen,
    RParen,
    Comma,
    Dot,
    Semicolon,
    Star,
    Minus,
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    Eof,
}

/// Token con su posición en bytes dentro de la consulta original para reportar errores precisos.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub position: usize,
}

/// Analizador léxico (tokenizer) de SQL escrito a mano.
///
/// Convierte texto plano como:
/// `SELECT name FROM users WHERE age > 18;`
/// en una secuencia de tokens tipados que el `Parser` puede consumir sin preocuparse
/// por espacios, saltos de línea, comentarios `--` ni comillas.
pub struct Lexer<'a> {
    input: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Lexer<'a> {
    pub fn new(input: &'a str) -> Self {
        Self {
            input,
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    /// Tokeniza la consulta completa terminando siempre con [`TokenKind::Eof`].
    pub fn tokenize(input: &'a str) -> Result<Vec<Token>> {
        let mut lexer = Self::new(input);
        let mut tokens = Vec::with_capacity(16);
        loop {
            if tokens.len() >= 16_384 {
                return Err(DbError::SyntaxError(
                    "demasiados tokens en una sentencia SQL".into(),
                ));
            }
            let token = lexer.next_token()?;
            let is_eof = token.kind == TokenKind::Eof;
            tokens.push(token);
            if is_eof {
                break;
            }
        }
        Ok(tokens)
    }

    fn next_token(&mut self) -> Result<Token> {
        self.skip_whitespace_and_comments();
        let start = self.pos;

        let Some(b) = self.peek_byte() else {
            return Ok(Token {
                kind: TokenKind::Eof,
                position: start,
            });
        };

        let kind = match b {
            b'(' => {
                self.pos += 1;
                TokenKind::LParen
            }
            b')' => {
                self.pos += 1;
                TokenKind::RParen
            }
            b',' => {
                self.pos += 1;
                TokenKind::Comma
            }
            b'.' => {
                self.pos += 1;
                TokenKind::Dot
            }
            b';' => {
                self.pos += 1;
                TokenKind::Semicolon
            }
            b'*' => {
                self.pos += 1;
                TokenKind::Star
            }
            b'-' => {
                self.pos += 1;
                TokenKind::Minus
            }
            b'=' => {
                self.pos += 1;
                TokenKind::Eq
            }
            b'!' => {
                self.pos += 1;
                if self.peek_byte() == Some(b'=') {
                    self.pos += 1;
                    TokenKind::NotEq
                } else {
                    return Err(DbError::SyntaxError(format!(
                        "se esperaba '=' después de '!' en la posición {start}"
                    )));
                }
            }
            b'<' => {
                self.pos += 1;
                match self.peek_byte() {
                    Some(b'=') => {
                        self.pos += 1;
                        TokenKind::LtEq
                    }
                    Some(b'>') => {
                        self.pos += 1;
                        TokenKind::NotEq
                    }
                    _ => TokenKind::Lt,
                }
            }
            b'>' => {
                self.pos += 1;
                if self.peek_byte() == Some(b'=') {
                    self.pos += 1;
                    TokenKind::GtEq
                } else {
                    TokenKind::Gt
                }
            }
            b'\'' => self.read_string_literal()?,
            b'0'..=b'9' => self.read_integer()?,
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => self.read_identifier_or_keyword(),
            _ => {
                let ch = self.input[self.pos..].chars().next().unwrap_or('?');
                return Err(DbError::SyntaxError(format!(
                    "carácter inesperado '{ch}' en la posición {start}"
                )));
            }
        };

        Ok(Token {
            kind,
            position: start,
        })
    }

    fn peek_byte(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn peek_next_byte(&self) -> Option<u8> {
        self.bytes.get(self.pos + 1).copied()
    }

    fn skip_whitespace_and_comments(&mut self) {
        loop {
            while let Some(b) = self.peek_byte() {
                if b.is_ascii_whitespace() {
                    self.pos += 1;
                } else {
                    break;
                }
            }

            // Comentario SQL de una línea: `-- ...`
            if self.peek_byte() == Some(b'-') && self.peek_next_byte() == Some(b'-') {
                self.pos += 2;
                while let Some(b) = self.peek_byte() {
                    self.pos += 1;
                    if b == b'\n' {
                        break;
                    }
                }
                continue;
            }
            break;
        }
    }

    fn read_string_literal(&mut self) -> Result<TokenKind> {
        let start = self.pos;
        self.pos += 1; // Consumir comilla de apertura `'`
        let mut value = String::new();

        while self.pos < self.bytes.len() {
            if self.bytes[self.pos] == b'\'' {
                self.pos += 1;
                // En SQL estándar, `''` dentro de una cadena representa una comilla simple literal.
                if self.peek_byte() == Some(b'\'') {
                    self.pos += 1;
                    value.push('\'');
                    continue;
                }
                return Ok(TokenKind::StringLiteral(value));
            }
            let ch = self.input[self.pos..].chars().next().unwrap();
            value.push(ch);
            self.pos += ch.len_utf8();
        }

        Err(DbError::SyntaxError(format!(
            "cadena de texto sin cerrar iniciada en la posición {start}"
        )))
    }

    fn read_integer(&mut self) -> Result<TokenKind> {
        let start = self.pos;
        while let Some(b) = self.peek_byte() {
            if b.is_ascii_digit() {
                self.pos += 1;
            } else {
                break;
            }
        }
        let lexeme = &self.input[start..self.pos];
        let value = lexeme.parse::<i64>().map_err(|_| {
            DbError::SyntaxError(format!(
                "entero fuera de rango '{lexeme}' en la posición {start}"
            ))
        })?;
        Ok(TokenKind::Integer(value))
    }

    fn read_identifier_or_keyword(&mut self) -> TokenKind {
        let start = self.pos;
        while let Some(b) = self.peek_byte() {
            if b.is_ascii_alphanumeric() || b == b'_' {
                self.pos += 1;
            } else {
                break;
            }
        }
        let lexeme = &self.input[start..self.pos];
        match keyword_from_str(lexeme) {
            Some(kw) => TokenKind::Keyword(kw),
            None => TokenKind::Identifier(lexeme.to_string()),
        }
    }
}

fn keyword_from_str(s: &str) -> Option<Keyword> {
    // TRANSACTION es la palabra reservada más larga. Evitar una reserva por identificador.
    let mut buffer = [0; "TRANSACTION".len()];
    let word = buffer.get_mut(..s.len())?;
    word.copy_from_slice(s.as_bytes());
    word.make_ascii_uppercase();
    match std::str::from_utf8(word).ok()? {
        "CREATE" => Some(Keyword::Create),
        "TABLE" => Some(Keyword::Table),
        "INSERT" => Some(Keyword::Insert),
        "INTO" => Some(Keyword::Into),
        "VALUES" => Some(Keyword::Values),
        "SELECT" => Some(Keyword::Select),
        "FROM" => Some(Keyword::From),
        "WHERE" => Some(Keyword::Where),
        "AND" => Some(Keyword::And),
        "OR" => Some(Keyword::Or),
        "NOT" => Some(Keyword::Not),
        "INT" | "INTEGER" => Some(Keyword::Int),
        "TEXT" | "VARCHAR" => Some(Keyword::Text),
        "BOOL" | "BOOLEAN" => Some(Keyword::Bool),
        "TRUE" => Some(Keyword::True),
        "FALSE" => Some(Keyword::False),
        "NULL" => Some(Keyword::Null),
        "DELETE" => Some(Keyword::Delete),
        "DROP" => Some(Keyword::Drop),
        "SHOW" => Some(Keyword::Show),
        "TABLES" => Some(Keyword::Tables),
        "PRIMARY" => Some(Keyword::Primary),
        "KEY" => Some(Keyword::Key),
        "ORDER" => Some(Keyword::Order),
        "BY" => Some(Keyword::By),
        "ASC" => Some(Keyword::Asc),
        "DESC" => Some(Keyword::Desc),
        "LIMIT" => Some(Keyword::Limit),
        "INDEX" => Some(Keyword::Index),
        "ON" => Some(Keyword::On),
        "EXPLAIN" => Some(Keyword::Explain),
        "BEGIN" => Some(Keyword::Begin),
        "COMMIT" => Some(Keyword::Commit),
        "ROLLBACK" => Some(Keyword::Rollback),
        "TRANSACTION" => Some(Keyword::Transaction),
        "UPDATE" => Some(Keyword::Update),
        "SET" => Some(Keyword::Set),
        "INNER" => Some(Keyword::Inner),
        "JOIN" => Some(Keyword::Join),
        "GROUP" => Some(Keyword::Group),
        "COUNT" => Some(Keyword::Count),
        "SUM" => Some(Keyword::Sum),
        "AVG" => Some(Keyword::Avg),
        "MIN" => Some(Keyword::Min),
        "MAX" => Some(Keyword::Max),
        "LEFT" => Some(Keyword::Left),
        "OUTER" => Some(Keyword::Outer),
        "HAVING" => Some(Keyword::Having),
        "ALTER" => Some(Keyword::Alter),
        "ADD" => Some(Keyword::Add),
        "COLUMN" => Some(Keyword::Column),
        "DISTINCT" => Some(Keyword::Distinct),
        "IS" => Some(Keyword::Is),
        "LIKE" => Some(Keyword::Like),
        "BETWEEN" => Some(Keyword::Between),
        "IF" => Some(Keyword::If),
        "EXISTS" => Some(Keyword::Exists),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenizes_select_with_where_and_operators() {
        let tokens =
            Lexer::tokenize("SELECT name, age FROM users WHERE age >= 18 AND name != 'Ana';")
                .unwrap();
        let kinds: Vec<TokenKind> = tokens.into_iter().map(|t| t.kind).collect();
        assert_eq!(
            kinds,
            vec![
                TokenKind::Keyword(Keyword::Select),
                TokenKind::Identifier("name".into()),
                TokenKind::Comma,
                TokenKind::Identifier("age".into()),
                TokenKind::Keyword(Keyword::From),
                TokenKind::Identifier("users".into()),
                TokenKind::Keyword(Keyword::Where),
                TokenKind::Identifier("age".into()),
                TokenKind::GtEq,
                TokenKind::Integer(18),
                TokenKind::Keyword(Keyword::And),
                TokenKind::Identifier("name".into()),
                TokenKind::NotEq,
                TokenKind::StringLiteral("Ana".into()),
                TokenKind::Semicolon,
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn handles_escaped_quotes_unicode_and_comments() {
        let sql = "-- consulta de prueba\nINSERT INTO users VALUES (1, 'O''Connor Café');";
        let tokens = Lexer::tokenize(sql).unwrap();
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::StringLiteral("O'Connor Café".into()))
        );
    }

    #[test]
    fn reports_unterminated_string_and_unknown_char() {
        assert!(matches!(
            Lexer::tokenize("SELECT 'sin cerrar"),
            Err(DbError::SyntaxError(_))
        ));
        assert!(matches!(
            Lexer::tokenize("SELECT @ FROM users"),
            Err(DbError::SyntaxError(_))
        ));
    }
}
