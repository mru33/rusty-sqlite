//! SQL tokenizer.
//!
//! Produces a flat token stream with byte offsets. The rules follow
//! SQLite's tokenizer: quoted identifiers (`".."`, `[..]`, `` `..` ``),
//! doubled-quote escapes, blob literals (`X'..'`) and both comment styles.

use crate::error::{Error, Result};

/// A SQL keyword recognised by the lexer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keyword {
    All,
    And,
    As,
    Asc,
    Autoincrement,
    Begin,
    Between,
    Blob,
    By,
    Case,
    Cast,
    Check,
    Collate,
    Commit,
    Constraint,
    Create,
    Cross,
    Default,
    Delete,
    Desc,
    Distinct,
    Drop,
    Else,
    End,
    Escape,
    Except,
    Exists,
    False,
    Foreign,
    From,
    Full,
    Generated,
    Glob,
    Group,
    Having,
    If,
    In,
    Index,
    Inner,
    Insert,
    Integer,
    Intersect,
    Into,
    Is,
    Join,
    Key,
    Left,
    Like,
    Limit,
    Natural,
    Not,
    Null,
    Numeric,
    Offset,
    On,
    Or,
    Order,
    Outer,
    Pragma,
    Primary,
    Real,
    Recursive,
    References,
    Release,
    Right,
    Rollback,
    Savepoint,
    Select,
    Set,
    Strict,
    Table,
    Temp,
    Temporary,
    Text,
    Then,
    To,
    Transaction,
    True,
    Union,
    Unique,
    Update,
    Using,
    Vacuum,
    Values,
    View,
    When,
    Where,
    With,
    Without,
}

impl Keyword {
    /// Text for keywords that may also be used as identifiers.
    pub(crate) fn identifier_text(self) -> Option<&'static str> {
        Some(match self {
            Self::Integer => "integer",
            Self::Text => "text",
            Self::Real => "real",
            Self::Blob => "blob",
            Self::Numeric => "numeric",
            _ => return None,
        })
    }

    fn from_ident(ident: &str) -> Option<Self> {
        Some(match ident.to_ascii_uppercase().as_str() {
            "ALL" => Self::All,
            "AND" => Self::And,
            "AS" => Self::As,
            "ASC" => Self::Asc,
            "AUTOINCREMENT" => Self::Autoincrement,
            "BEGIN" => Self::Begin,
            "BETWEEN" => Self::Between,
            "BLOB" => Self::Blob,
            "BY" => Self::By,
            "CASE" => Self::Case,
            "CAST" => Self::Cast,
            "CHECK" => Self::Check,
            "COLLATE" => Self::Collate,
            "COMMIT" => Self::Commit,
            "CONSTRAINT" => Self::Constraint,
            "CREATE" => Self::Create,
            "CROSS" => Self::Cross,
            "DEFAULT" => Self::Default,
            "DELETE" => Self::Delete,
            "DESC" => Self::Desc,
            "DISTINCT" => Self::Distinct,
            "DROP" => Self::Drop,
            "ELSE" => Self::Else,
            "END" => Self::End,
            "ESCAPE" => Self::Escape,
            "EXCEPT" => Self::Except,
            "EXISTS" => Self::Exists,
            "FALSE" => Self::False,
            "FOREIGN" => Self::Foreign,
            "FROM" => Self::From,
            "FULL" => Self::Full,
            "GENERATED" => Self::Generated,
            "GLOB" => Self::Glob,
            "GROUP" => Self::Group,
            "HAVING" => Self::Having,
            "IF" => Self::If,
            "IN" => Self::In,
            "INDEX" => Self::Index,
            "INNER" => Self::Inner,
            "INSERT" => Self::Insert,
            "INTEGER" => Self::Integer,
            "INTERSECT" => Self::Intersect,
            "INTO" => Self::Into,
            "IS" => Self::Is,
            "JOIN" => Self::Join,
            "KEY" => Self::Key,
            "LEFT" => Self::Left,
            "LIKE" => Self::Like,
            "LIMIT" => Self::Limit,
            "NATURAL" => Self::Natural,
            "NOT" => Self::Not,
            "NULL" => Self::Null,
            "NUMERIC" => Self::Numeric,
            "OFFSET" => Self::Offset,
            "ON" => Self::On,
            "OR" => Self::Or,
            "ORDER" => Self::Order,
            "OUTER" => Self::Outer,
            "PRAGMA" => Self::Pragma,
            "PRIMARY" => Self::Primary,
            "REAL" => Self::Real,
            "RECURSIVE" => Self::Recursive,
            "REFERENCES" => Self::References,
            "RELEASE" => Self::Release,
            "RIGHT" => Self::Right,
            "ROLLBACK" => Self::Rollback,
            "SAVEPOINT" => Self::Savepoint,
            "SELECT" => Self::Select,
            "SET" => Self::Set,
            "STRICT" => Self::Strict,
            "TABLE" => Self::Table,
            "TEMP" => Self::Temp,
            "TEMPORARY" => Self::Temporary,
            "TEXT" => Self::Text,
            "THEN" => Self::Then,
            "TO" => Self::To,
            "TRANSACTION" => Self::Transaction,
            "TRUE" => Self::True,
            "UNION" => Self::Union,
            "UNIQUE" => Self::Unique,
            "UPDATE" => Self::Update,
            "USING" => Self::Using,
            "VACUUM" => Self::Vacuum,
            "VALUES" => Self::Values,
            "VIEW" => Self::View,
            "WHEN" => Self::When,
            "WHERE" => Self::Where,
            "WITH" => Self::With,
            "WITHOUT" => Self::Without,
            _ => return None,
        })
    }
}

/// Punctuation and operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Punct {
    LParen,
    RParen,
    Comma,
    Semicolon,
    Dot,
    Star,
    Plus,
    Minus,
    Slash,
    Percent,
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    Concat,
}

/// A bound-parameter token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParameterToken {
    /// `?`, numbered automatically by the parser.
    Question,
    /// `?NNN`, with an explicit index.
    Numbered(u32),
    /// `:name`, `@name` or `$name`, keyed by the sigil and name.
    Named {
        /// The leading `:`, `@` or `$`.
        sigil: char,
        /// The binding name, without the sigil or a Tcl suffix.
        name: String,
    },
}

/// The kind of a token.
#[derive(Debug, Clone, PartialEq)]
pub enum TokenKind {
    /// Bare or quoted identifier.
    Ident(String),
    /// A bound parameter (`?`, `?NNN`, `:name`, `@name`, `$name`).
    Parameter(ParameterToken),
    /// String literal (already unescaped).
    String(String),
    /// Blob literal `X'..'`.
    Blob(Vec<u8>),
    /// Integer literal.
    Integer(i64),
    /// Floating point literal.
    Real(f64),
    /// Reserved word.
    Keyword(Keyword),
    /// Punctuation or operator.
    Punct(Punct),
    /// End of input.
    Eof,
}

/// A token with its byte offset in the input.
#[derive(Debug, Clone, PartialEq)]
pub struct Token {
    /// Token kind.
    pub kind: TokenKind,
    /// Byte offset of the token's first character.
    pub start: usize,
    /// Byte offset just past the token's last character.
    pub end: usize,
}

/// Tokenizes SQL input.
pub fn tokenize(input: &str) -> Result<Vec<Token>> {
    Lexer { input, pos: 0 }.run()
}

struct Lexer<'a> {
    input: &'a str,
    pos: usize,
}

impl Lexer<'_> {
    fn run(mut self) -> Result<Vec<Token>> {
        let mut tokens = Vec::new();
        loop {
            self.skip_trivia()?;
            let start = self.pos;
            let Some(c) = self.peek() else {
                tokens.push(Token {
                    kind: TokenKind::Eof,
                    start,
                    end: start,
                });
                return Ok(tokens);
            };
            let kind = self.next_token(c)?;
            tokens.push(Token {
                kind,
                start,
                end: self.pos,
            });
        }
    }

    fn peek(&self) -> Option<char> {
        self.input[self.pos..].chars().next()
    }

    fn peek_second(&self) -> Option<char> {
        let mut chars = self.input[self.pos..].chars();
        chars.next();
        chars.next()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        Some(c)
    }

    fn skip_trivia(&mut self) -> Result<()> {
        loop {
            match self.peek() {
                Some(c) if c.is_whitespace() => {
                    self.bump();
                }
                Some('-') if self.peek_second() == Some('-') => {
                    while let Some(c) = self.bump() {
                        if c == '\n' {
                            break;
                        }
                    }
                }
                Some('/') if self.peek_second() == Some('*') => {
                    let start = self.pos;
                    self.bump();
                    self.bump();
                    loop {
                        match self.bump() {
                            Some('*') if self.peek() == Some('/') => {
                                self.bump();
                                break;
                            }
                            Some(_) => {}
                            None => {
                                return Err(Error::Syntax {
                                    message: "unterminated block comment".to_owned(),
                                    offset: start,
                                });
                            }
                        }
                    }
                }
                _ => return Ok(()),
            }
        }
    }

    fn next_token(&mut self, c: char) -> Result<TokenKind> {
        match c {
            '\'' => self.string(),
            '"' => self.quoted_ident('"'),
            '`' => self.quoted_ident('`'),
            '[' => self.bracket_ident(),
            'x' | 'X' if self.peek_second() == Some('\'') => self.blob(),
            c if c.is_ascii_digit() => self.number(),
            '.' if self.peek_second().is_some_and(|c| c.is_ascii_digit()) => self.number(),
            '?' | ':' | '@' | '$' => self.parameter(c),
            c if is_ident_start(c) => Ok(self.ident()),
            _ => self.punct(c),
        }
    }

    fn ident(&mut self) -> TokenKind {
        let start = self.pos;
        while self.peek().is_some_and(is_ident_continue) {
            self.bump();
        }
        let text = &self.input[start..self.pos];
        Keyword::from_ident(text)
            .map_or_else(|| TokenKind::Ident(text.to_owned()), TokenKind::Keyword)
    }

    /// A parameter token: `?`, `?NNN`, `:name`, `@name` or `$name`.
    fn parameter(&mut self, sigil: char) -> Result<TokenKind> {
        let start = self.pos;
        self.bump();
        match sigil {
            '?' => {
                let digits = self.pos;
                while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                    self.bump();
                }
                if self.pos == digits {
                    Ok(TokenKind::Parameter(ParameterToken::Question))
                } else {
                    // An index too large for u32 is out of range anyway.
                    let index = self.input[digits..self.pos]
                        .parse::<u32>()
                        .unwrap_or(u32::MAX);
                    Ok(TokenKind::Parameter(ParameterToken::Numbered(index)))
                }
            }
            ':' | '@' => {
                let name = self.parameter_name(start)?;
                Ok(TokenKind::Parameter(ParameterToken::Named { sigil, name }))
            }
            '$' => {
                let name = self.parameter_name(start)?;
                // Tcl-style suffixes are part of the token but not the name.
                loop {
                    if self.peek() == Some('(') {
                        self.skip_balanced(start)?;
                    } else if self.peek() == Some(':') && self.peek_second() == Some(':') {
                        self.bump();
                        self.bump();
                        if !self.peek().is_some_and(is_ident_continue) {
                            return Err(Error::Syntax {
                                message: "unexpected ':'".to_owned(),
                                offset: start,
                            });
                        }
                        while self.peek().is_some_and(is_ident_continue) {
                            self.bump();
                        }
                    } else {
                        break;
                    }
                }
                Ok(TokenKind::Parameter(ParameterToken::Named { sigil, name }))
            }
            _ => unreachable!("parameter sigils are ? : @ $"),
        }
    }

    /// Consumes identifier characters, requiring at least one.
    fn parameter_name(&mut self, start: usize) -> Result<String> {
        let begin = self.pos;
        while self.peek().is_some_and(is_ident_continue) {
            self.bump();
        }
        if self.pos == begin {
            return Err(Error::Syntax {
                message: "unexpected character after parameter sigil".to_owned(),
                offset: start,
            });
        }
        Ok(self.input[begin..self.pos].to_owned())
    }

    /// Skips a balanced `(...)` suffix.
    fn skip_balanced(&mut self, start: usize) -> Result<()> {
        let mut depth = 0usize;
        loop {
            match self.bump() {
                Some('(') => depth += 1,
                Some(')') => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(());
                    }
                }
                Some(_) => {}
                None => {
                    return Err(Error::Syntax {
                        message: "unterminated parameter suffix".to_owned(),
                        offset: start,
                    });
                }
            }
        }
    }

    fn string(&mut self) -> Result<TokenKind> {
        let start = self.pos;
        self.bump();
        let mut value = String::new();
        loop {
            match self.bump() {
                Some('\'') => {
                    if self.peek() == Some('\'') {
                        self.bump();
                        value.push('\'');
                    } else {
                        return Ok(TokenKind::String(value));
                    }
                }
                Some(c) => value.push(c),
                None => {
                    return Err(Error::Syntax {
                        message: "unterminated string literal".to_owned(),
                        offset: start,
                    });
                }
            }
        }
    }

    fn quoted_ident(&mut self, quote: char) -> Result<TokenKind> {
        let start = self.pos;
        self.bump();
        let mut value = String::new();
        loop {
            match self.bump() {
                Some(c) if c == quote => {
                    if self.peek() == Some(quote) {
                        self.bump();
                        value.push(quote);
                    } else {
                        return Ok(TokenKind::Ident(value));
                    }
                }
                Some(c) => value.push(c),
                None => {
                    return Err(Error::Syntax {
                        message: "unterminated quoted identifier".to_owned(),
                        offset: start,
                    });
                }
            }
        }
    }

    fn bracket_ident(&mut self) -> Result<TokenKind> {
        let start = self.pos;
        self.bump();
        let mut value = String::new();
        loop {
            match self.bump() {
                Some(']') => return Ok(TokenKind::Ident(value)),
                Some(c) => value.push(c),
                None => {
                    return Err(Error::Syntax {
                        message: "unterminated bracket identifier".to_owned(),
                        offset: start,
                    });
                }
            }
        }
    }

    fn blob(&mut self) -> Result<TokenKind> {
        let start = self.pos;
        self.bump(); // X
        self.bump(); // '
        let mut digits = String::new();
        loop {
            match self.bump() {
                Some('\'') => break,
                Some(c) if c.is_ascii_hexdigit() => digits.push(c),
                Some(_) => {
                    return Err(Error::Syntax {
                        message: "non-hex character in blob literal".to_owned(),
                        offset: start,
                    });
                }
                None => {
                    return Err(Error::Syntax {
                        message: "unterminated blob literal".to_owned(),
                        offset: start,
                    });
                }
            }
        }
        if !digits.len().is_multiple_of(2) {
            return Err(Error::Syntax {
                message: "blob literal has an odd number of hex digits".to_owned(),
                offset: start,
            });
        }
        let bytes = (0..digits.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&digits[i..i + 2], 16).unwrap_or(0))
            .collect();
        Ok(TokenKind::Blob(bytes))
    }

    fn number(&mut self) -> Result<TokenKind> {
        let start = self.pos;
        if self.peek() == Some('0') && matches!(self.peek_second(), Some('x' | 'X')) {
            self.bump();
            self.bump();
            let digits_start = self.pos;
            while self.peek().is_some_and(|c| c.is_ascii_hexdigit()) {
                self.bump();
            }
            let digits = &self.input[digits_start..self.pos];
            return u64::from_str_radix(digits, 16)
                .map(|value| TokenKind::Integer(value as i64))
                .map_err(|_| Error::Syntax {
                    message: "invalid hexadecimal literal".to_owned(),
                    offset: start,
                });
        }

        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.bump();
        }
        if self.peek() == Some('.') {
            self.bump();
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.bump();
            }
        }
        if matches!(self.peek(), Some('e' | 'E')) {
            self.bump();
            if matches!(self.peek(), Some('+' | '-')) {
                self.bump();
            }
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.bump();
            }
        }

        let text = &self.input[start..self.pos];
        if text.contains(['.', 'e', 'E']) {
            text.parse::<f64>()
                .map(TokenKind::Real)
                .map_err(|_| Error::Syntax {
                    message: "invalid floating point literal".to_owned(),
                    offset: start,
                })
        } else if let Ok(value) = text.parse::<i64>() {
            Ok(TokenKind::Integer(value))
        } else {
            // Integer literals that do not fit in i64 become reals.
            text.parse::<f64>()
                .map(TokenKind::Real)
                .map_err(|_| Error::Syntax {
                    message: "invalid numeric literal".to_owned(),
                    offset: start,
                })
        }
    }

    fn punct(&mut self, c: char) -> Result<TokenKind> {
        let start = self.pos;
        self.bump();
        let punct = match c {
            '(' => Punct::LParen,
            ')' => Punct::RParen,
            ',' => Punct::Comma,
            ';' => Punct::Semicolon,
            '.' => Punct::Dot,
            '*' => Punct::Star,
            '+' => Punct::Plus,
            '-' => Punct::Minus,
            '/' => Punct::Slash,
            '%' => Punct::Percent,
            '=' => {
                self.bump_if('=');
                Punct::Eq
            }
            '<' => {
                if self.bump_if('=') {
                    Punct::LtEq
                } else if self.bump_if('>') {
                    Punct::NotEq
                } else {
                    Punct::Lt
                }
            }
            '>' => {
                if self.bump_if('=') {
                    Punct::GtEq
                } else {
                    Punct::Gt
                }
            }
            '!' => {
                if self.bump_if('=') {
                    Punct::NotEq
                } else {
                    return Err(Error::Syntax {
                        message: "unexpected '!'".to_owned(),
                        offset: start,
                    });
                }
            }
            '|' => {
                if self.bump_if('|') {
                    Punct::Concat
                } else {
                    return Err(Error::Syntax {
                        message: "unexpected '|'".to_owned(),
                        offset: start,
                    });
                }
            }
            other => {
                return Err(Error::Syntax {
                    message: format!("unexpected character {other:?}"),
                    offset: start,
                });
            }
        };
        Ok(TokenKind::Punct(punct))
    }

    fn bump_if(&mut self, expected: char) -> bool {
        if self.peek() == Some(expected) {
            self.bump();
            true
        } else {
            false
        }
    }
}

fn is_ident_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || !c.is_ascii()
}

fn is_ident_continue(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '$') || !c.is_ascii()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(sql: &str) -> Vec<TokenKind> {
        tokenize(sql).unwrap().into_iter().map(|t| t.kind).collect()
    }

    #[test]
    fn tokenizes_a_select() {
        assert_eq!(
            kinds("SELECT a, 1 FROM t WHERE b = 'x'"),
            vec![
                TokenKind::Keyword(Keyword::Select),
                TokenKind::Ident("a".into()),
                TokenKind::Punct(Punct::Comma),
                TokenKind::Integer(1),
                TokenKind::Keyword(Keyword::From),
                TokenKind::Ident("t".into()),
                TokenKind::Keyword(Keyword::Where),
                TokenKind::Ident("b".into()),
                TokenKind::Punct(Punct::Eq),
                TokenKind::String("x".into()),
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn keywords_are_case_insensitive() {
        assert_eq!(
            kinds("sElEcT"),
            vec![TokenKind::Keyword(Keyword::Select), TokenKind::Eof]
        );
    }

    #[test]
    fn tokenizes_literals() {
        assert_eq!(
            kinds("1 1.5 .5 1e3 0x1f X'00ff' 'it''s'"),
            vec![
                TokenKind::Integer(1),
                TokenKind::Real(1.5),
                TokenKind::Real(0.5),
                TokenKind::Real(1000.0),
                TokenKind::Integer(31),
                TokenKind::Blob(vec![0, 0xff]),
                TokenKind::String("it's".into()),
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn tokenizes_quoted_identifiers() {
        assert_eq!(
            kinds(r#""a""b" [c d] `e`"#),
            vec![
                TokenKind::Ident(r#"a"b"#.into()),
                TokenKind::Ident("c d".into()),
                TokenKind::Ident("e".into()),
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn tokenizes_operators() {
        assert_eq!(
            kinds("<= >= <> != == ||"),
            vec![
                TokenKind::Punct(Punct::LtEq),
                TokenKind::Punct(Punct::GtEq),
                TokenKind::Punct(Punct::NotEq),
                TokenKind::Punct(Punct::NotEq),
                TokenKind::Punct(Punct::Eq),
                TokenKind::Punct(Punct::Concat),
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn tokenizes_parameters() {
        assert_eq!(
            kinds("? ?12 :x @x $x $a(1,2)::b"),
            vec![
                TokenKind::Parameter(ParameterToken::Question),
                TokenKind::Parameter(ParameterToken::Numbered(12)),
                TokenKind::Parameter(ParameterToken::Named {
                    sigil: ':',
                    name: "x".into()
                }),
                TokenKind::Parameter(ParameterToken::Named {
                    sigil: '@',
                    name: "x".into()
                }),
                TokenKind::Parameter(ParameterToken::Named {
                    sigil: '$',
                    name: "x".into()
                }),
                TokenKind::Parameter(ParameterToken::Named {
                    sigil: '$',
                    name: "a".into()
                }),
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn parameter_characters_in_other_tokens() {
        // `?` inside a string is just text, and `$` continues an identifier.
        assert_eq!(
            kinds("'?' '?1' a$b"),
            vec![
                TokenKind::String("?".into()),
                TokenKind::String("?1".into()),
                TokenKind::Ident("a$b".into()),
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn rejects_parameters_without_a_name() {
        assert!(matches!(tokenize(":"), Err(Error::Syntax { .. })));
        assert!(matches!(tokenize("$"), Err(Error::Syntax { .. })));
    }

    #[test]
    fn rejects_unterminated_parameter_suffix() {
        assert!(matches!(tokenize("$a(1,2"), Err(Error::Syntax { .. })));
    }

    #[test]
    fn skips_comments() {
        assert_eq!(
            kinds("1 -- comment\n /* block */ 2"),
            vec![TokenKind::Integer(1), TokenKind::Integer(2), TokenKind::Eof]
        );
    }

    #[test]
    fn reports_offsets() {
        let tokens = tokenize("  SELECT").unwrap();
        assert_eq!(tokens[0].start, 2);
    }

    #[test]
    fn rejects_unterminated_string() {
        assert!(matches!(tokenize("'abc"), Err(Error::Syntax { .. })));
    }

    #[test]
    fn rejects_unterminated_comment() {
        assert!(matches!(tokenize("/* abc"), Err(Error::Syntax { .. })));
    }
}
