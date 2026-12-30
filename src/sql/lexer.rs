//! SQL tokenizer.
//!
//! Produces a flat token stream with byte offsets. The rules follow
//! SQLite's tokenizer: quoted identifiers (`".."`, `[..]`, `` `..` ``),
//! doubled-quote escapes, blob literals (`X'..'`) and both comment styles.

use std::borrow::Cow;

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
    /// The word of a keyword that SQLite's grammar also accepts as an
    /// identifier (its non-reserved "fallback" keywords). The reserved words
    /// (such as `SELECT`, `FROM`, `WHERE` or `PRIMARY`) return `None`.
    pub(crate) fn identifier_text(self) -> Option<&'static str> {
        Some(match self {
            Self::Asc => "asc",
            Self::Begin => "begin",
            Self::Blob => "blob",
            Self::By => "by",
            Self::Cross => "cross",
            Self::Desc => "desc",
            Self::End => "end",
            Self::Full => "full",
            Self::Generated => "generated",
            Self::Glob => "glob",
            Self::If => "if",
            Self::Inner => "inner",
            Self::Integer => "integer",
            Self::Key => "key",
            Self::Left => "left",
            Self::Like => "like",
            Self::Natural => "natural",
            Self::Numeric => "numeric",
            Self::Offset => "offset",
            Self::Outer => "outer",
            Self::Pragma => "pragma",
            Self::Real => "real",
            Self::Recursive => "recursive",
            Self::Release => "release",
            Self::Right => "right",
            Self::Rollback => "rollback",
            Self::Savepoint => "savepoint",
            Self::Strict => "strict",
            Self::Temp => "temp",
            Self::Temporary => "temporary",
            Self::Text => "text",
            Self::Vacuum => "vacuum",
            Self::View => "view",
            Self::With => "with",
            Self::Without => "without",
            _ => return None,
        })
    }

    fn from_ident(ident: &str) -> Option<Self> {
        let bytes = ident.as_bytes();
        // Keyword spellings are ASCII and 2..=13 bytes; other words are identifiers.
        if !(2..=13).contains(&bytes.len()) {
            return None;
        }
        let mut upper = [0u8; 13];
        for (slot, &byte) in upper.iter_mut().zip(bytes) {
            *slot = byte.to_ascii_uppercase();
        }
        let upper = std::str::from_utf8(&upper[..bytes.len()]).unwrap_or_default();
        // Dispatch by length so each arm group stays small.
        match bytes.len() {
            0..=4 => Self::keyword_len_short(upper),
            5..=8 => Self::keyword_len_medium(upper),
            _ => Self::keyword_len_long(upper),
        }
    }

    fn keyword_len_short(upper: &str) -> Option<Self> {
        Some(match upper {
            "ALL" => Self::All,
            "AND" => Self::And,
            "AS" => Self::As,
            "ASC" => Self::Asc,
            "BLOB" => Self::Blob,
            "BY" => Self::By,
            "CASE" => Self::Case,
            "CAST" => Self::Cast,
            "DESC" => Self::Desc,
            "DROP" => Self::Drop,
            "ELSE" => Self::Else,
            "END" => Self::End,
            "FROM" => Self::From,
            "FULL" => Self::Full,
            "GLOB" => Self::Glob,
            "IF" => Self::If,
            "IN" => Self::In,
            "INTO" => Self::Into,
            "IS" => Self::Is,
            "JOIN" => Self::Join,
            "KEY" => Self::Key,
            "LEFT" => Self::Left,
            "LIKE" => Self::Like,
            "NOT" => Self::Not,
            "NULL" => Self::Null,
            "ON" => Self::On,
            "OR" => Self::Or,
            "REAL" => Self::Real,
            "SET" => Self::Set,
            "TEMP" => Self::Temp,
            "TEXT" => Self::Text,
            "THEN" => Self::Then,
            "TO" => Self::To,
            "TRUE" => Self::True,
            "VIEW" => Self::View,
            "WHEN" => Self::When,
            "WITH" => Self::With,
            _ => return None,
        })
    }

    fn keyword_len_medium(upper: &str) -> Option<Self> {
        Some(match upper {
            "BEGIN" => Self::Begin,
            "BETWEEN" => Self::Between,
            "CHECK" => Self::Check,
            "COLLATE" => Self::Collate,
            "COMMIT" => Self::Commit,
            "CREATE" => Self::Create,
            "CROSS" => Self::Cross,
            "DEFAULT" => Self::Default,
            "DELETE" => Self::Delete,
            "DISTINCT" => Self::Distinct,
            "ESCAPE" => Self::Escape,
            "EXCEPT" => Self::Except,
            "EXISTS" => Self::Exists,
            "FALSE" => Self::False,
            "FOREIGN" => Self::Foreign,
            "GROUP" => Self::Group,
            "HAVING" => Self::Having,
            "INDEX" => Self::Index,
            "INNER" => Self::Inner,
            "INSERT" => Self::Insert,
            "INTEGER" => Self::Integer,
            "LIMIT" => Self::Limit,
            "NATURAL" => Self::Natural,
            "NUMERIC" => Self::Numeric,
            "OFFSET" => Self::Offset,
            "ORDER" => Self::Order,
            "OUTER" => Self::Outer,
            "PRAGMA" => Self::Pragma,
            "PRIMARY" => Self::Primary,
            "RELEASE" => Self::Release,
            "RIGHT" => Self::Right,
            "ROLLBACK" => Self::Rollback,
            "SELECT" => Self::Select,
            "STRICT" => Self::Strict,
            "TABLE" => Self::Table,
            "UNION" => Self::Union,
            "UNIQUE" => Self::Unique,
            "UPDATE" => Self::Update,
            "USING" => Self::Using,
            "VACUUM" => Self::Vacuum,
            "VALUES" => Self::Values,
            "WHERE" => Self::Where,
            "WITHOUT" => Self::Without,
            _ => return None,
        })
    }

    fn keyword_len_long(upper: &str) -> Option<Self> {
        Some(match upper {
            "AUTOINCREMENT" => Self::Autoincrement,
            "CONSTRAINT" => Self::Constraint,
            "GENERATED" => Self::Generated,
            "INTERSECT" => Self::Intersect,
            "RECURSIVE" => Self::Recursive,
            "REFERENCES" => Self::References,
            "SAVEPOINT" => Self::Savepoint,
            "TEMPORARY" => Self::Temporary,
            "TRANSACTION" => Self::Transaction,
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
    Amp,
    Pipe,
    Shl,
    Shr,
    Tilde,
    Arrow,
    ArrowText,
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
        /// The binding name, without the sigil. For `$` parameters this
        /// includes the Tcl-style suffix, since SQLite treats `$a`,
        /// `$a::b` and `$a(b)` as distinct names.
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
    /// Integer literal text that needs SQLite's wide-integer rules: a
    /// hexadecimal literal above `i64::MAX` (it wraps) or a decimal literal
    /// that does not fit in `i64` (it becomes a REAL unless negated).
    IntegerText {
        /// The literal exactly as written.
        text: String,
        /// Whether this was a hexadecimal (`0x...`) literal.
        hex: bool,
    },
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
    // SQLite accepts a leading UTF-8 BOM on SQL input.
    let pos = if input.starts_with('\u{FEFF}') {
        '\u{FEFF}'.len_utf8()
    } else {
        0
    };
    Lexer { input, pos }.run()
}

struct Lexer<'a> {
    input: &'a str,
    pos: usize,
}

impl Lexer<'_> {
    fn run(mut self) -> Result<Vec<Token>> {
        // Most tokens span a few bytes; reserve a small bounded amount up
        // front so short statements avoid repeated growth without
        // over-allocating for huge string literals.
        let mut tokens = Vec::with_capacity((self.input.len() / 2 + 2).min(1024));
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

    /// The character starting at `pos`, which is always a character boundary.
    fn char_at(&self, pos: usize) -> Option<char> {
        let &byte = self.input.as_bytes().get(pos)?;
        if byte < 0x80 {
            Some(byte as char)
        } else {
            self.input[pos..].chars().next()
        }
    }

    fn peek(&self) -> Option<char> {
        self.char_at(self.pos)
    }

    fn peek_second(&self) -> Option<char> {
        let next = match self.peek()? {
            c if c.is_ascii() => self.pos + 1,
            c => self.pos + c.len_utf8(),
        };
        self.char_at(next)
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        Some(c)
    }

    fn skip_trivia(&mut self) -> Result<()> {
        loop {
            let input = self.input;
            let bytes = input.as_bytes();
            while let Some(&byte) = bytes.get(self.pos) {
                // SQLite's whitespace is exactly these ASCII bytes; vertical
                // tab (0x0b) is an illegal token, and non-ASCII characters
                // are identifier characters.
                if matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0c) {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            match self.peek() {
                Some('-') if self.peek_second() == Some('-') => {
                    while let Some(c) = self.bump() {
                        if c == '\n' {
                            break;
                        }
                    }
                }
                Some('/') if self.peek_second() == Some('*') => {
                    self.bump();
                    self.bump();
                    // SQLite treats an unterminated block comment as a comment
                    // that runs to the end of the input, not as an error.
                    loop {
                        match self.bump() {
                            Some('*') if self.peek() == Some('/') => {
                                self.bump();
                                break;
                            }
                            Some(_) => {}
                            None => break,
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

    /// Advances over identifier characters, including any non-ASCII bytes
    /// (every non-ASCII character is an identifier character).
    fn skip_ident_continue(&mut self) {
        let bytes = self.input.as_bytes();
        while let Some(&byte) = bytes.get(self.pos) {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$') || !byte.is_ascii() {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn ident(&mut self) -> TokenKind {
        let start = self.pos;
        self.skip_ident_continue();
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
            ':' | '@' | '$' => {
                // Mirrors SQLite's CC_VARALPHA/CC_DOLLAR scanning: Tcl-style
                // `::` and `(...)` suffixes are part of the variable name, and
                // a suffix failure makes the whole token illegal rather than
                // an unterminated parameter.
                let bytes = self.input.as_bytes();
                let at = |index: usize| bytes.get(index).copied().unwrap_or(0);
                let mut i = self.pos;
                if !is_ident_byte(at(i)) {
                    return Err(self.unrecognized(start));
                }
                while is_ident_byte(at(i)) {
                    i += 1;
                }
                loop {
                    if at(i) == b'(' {
                        // SQLite scans to the first whitespace or `)`, not to
                        // a balanced closing parenthesis.
                        loop {
                            i += 1;
                            let byte = at(i);
                            if byte == 0 || is_sqlite_space_byte(byte) || byte == b')' {
                                break;
                            }
                        }
                        if at(i) == b')' {
                            i += 1;
                        } else {
                            self.pos = i;
                            return Err(self.unrecognized(start));
                        }
                    } else if at(i) == b':' && at(i + 1) == b':' {
                        i += 2;
                        while is_ident_byte(at(i)) {
                            i += 1;
                        }
                    } else {
                        break;
                    }
                }
                self.pos = i;
                let name = self.input[start + 1..self.pos].to_owned();
                Ok(TokenKind::Parameter(ParameterToken::Named { sigil, name }))
            }
            _ => unreachable!("parameter sigils are ? : @ $"),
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
                None => return Err(self.unrecognized(start)),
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
                None => return Err(self.unrecognized(start)),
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
                None => return Err(self.unrecognized(start)),
            }
        }
    }

    fn blob(&mut self) -> Result<TokenKind> {
        let start = self.pos;
        self.bump(); // X
        self.bump(); // '
        let mut digits = String::new();
        let mut closed = false;
        let mut invalid = false;
        loop {
            match self.bump() {
                Some('\'') => {
                    closed = true;
                    break;
                }
                Some(c) if c.is_ascii_hexdigit() => digits.push(c),
                Some(_) => invalid = true,
                None => break,
            }
        }
        if !closed || invalid || !digits.len().is_multiple_of(2) {
            return Err(self.unrecognized(start));
        }
        let bytes = (0..digits.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&digits[i..i + 2], 16).unwrap_or(0))
            .collect();
        Ok(TokenKind::Blob(bytes))
    }

    fn number(&mut self) -> Result<TokenKind> {
        let start = self.pos;
        let bytes = self.input.as_bytes();
        let at = |index: usize| bytes.get(index).copied().unwrap_or(0);
        let is_digit = |byte: u8| byte.is_ascii_digit();
        let is_hex = |byte: u8| byte.is_ascii_hexdigit();
        let is_id = |byte: u8| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$') || byte >= 0x80
        };

        // SQLite only treats `0x...` as hexadecimal when a hex digit follows.
        let hex_literal = at(start) == b'0'
            && matches!(at(start + 1), b'x' | b'X')
            && is_hex(at(start + 2));
        let mut i = start;
        let mut float = false;
        let mut qnumber = false;
        if hex_literal {
            i = start + 2;
            loop {
                let byte = at(i);
                if is_hex(byte) {
                    i += 1;
                } else if byte == b'_' {
                    qnumber = true;
                    i += 1;
                } else {
                    break;
                }
            }
        } else {
            loop {
                let byte = at(i);
                if is_digit(byte) {
                    i += 1;
                } else if byte == b'_' {
                    qnumber = true;
                    i += 1;
                } else {
                    break;
                }
            }
        }
        if at(i) == b'.' {
            float = true;
            i += 1;
            loop {
                let byte = at(i);
                if is_digit(byte) {
                    i += 1;
                } else if byte == b'_' {
                    qnumber = true;
                    i += 1;
                } else {
                    break;
                }
            }
        }
        if matches!(at(i), b'e' | b'E') {
            let next = at(i + 1);
            let exponent = is_digit(next)
                || (matches!(next, b'+' | b'-') && is_digit(at(i + 2)));
            if exponent {
                float = true;
                i += 1;
                if matches!(at(i), b'+' | b'-') {
                    i += 1;
                }
                loop {
                    let byte = at(i);
                    if is_digit(byte) {
                        i += 1;
                    } else if byte == b'_' {
                        qnumber = true;
                        i += 1;
                    } else {
                        break;
                    }
                }
            }
        }
        // Any identifier character immediately after the number makes the
        // whole token illegal (`123abc`, `0x1g`, `1e`).
        let mut illegal = false;
        while is_id(at(i)) {
            illegal = true;
            i += 1;
        }
        self.pos = i;
        if illegal {
            return Err(self.unrecognized(start));
        }
        let raw = &self.input[start..self.pos];
        if qnumber {
            validate_number_underscores(raw, hex_literal, self.input.len())?;
        }
        finish_number_literal(raw, float, hex_literal, self.input.len())
    }

    /// Builds the `unrecognized token` error for the span from `start` to the
    /// current position.
    fn unrecognized(&self, start: usize) -> Error {
        Error::Syntax {
            message: format!("unrecognized token: \"{}\"", &self.input[start..self.pos]),
            offset: start,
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
            '-' => {
                if self.bump_if('>') {
                    if self.bump_if('>') {
                        Punct::ArrowText
                    } else {
                        Punct::Arrow
                    }
                } else {
                    Punct::Minus
                }
            }
            '/' => Punct::Slash,
            '%' => Punct::Percent,
            '&' => Punct::Amp,
            '~' => Punct::Tilde,
            '=' => {
                self.bump_if('=');
                Punct::Eq
            }
            '<' => {
                if self.bump_if('=') {
                    Punct::LtEq
                } else if self.bump_if('>') {
                    Punct::NotEq
                } else if self.bump_if('<') {
                    Punct::Shl
                } else {
                    Punct::Lt
                }
            }
            '>' => {
                if self.bump_if('=') {
                    Punct::GtEq
                } else if self.bump_if('>') {
                    Punct::Shr
                } else {
                    Punct::Gt
                }
            }
            '!' => {
                if self.bump_if('=') {
                    Punct::NotEq
                } else {
                    return Err(Error::Syntax {
                        message: "unrecognized token: \"!\"".to_owned(),
                        offset: start,
                    });
                }
            }
            '|' => {
                if self.bump_if('|') {
                    Punct::Concat
                } else {
                    Punct::Pipe
                }
            }
            _ => return Err(self.unrecognized(start)),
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

/// Byte form of SQLite's `IdChar`: ASCII letters/digits, `_`, `$`, or any
/// non-ASCII byte (UTF-8 continuation bytes included).
fn is_ident_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$') || byte >= 0x80
}

/// ASCII whitespace as SQLite's tokenizer defines it (space, tab, newline,
/// carriage return and form feed; vertical tab is not whitespace).
fn is_sqlite_space_byte(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0c)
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
                    name: "a(1,2)::b".into()
                }),
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn dollar_suffixes_are_part_of_the_parameter_name() {
        assert_eq!(
            kinds("$a $a::b $a(b) $a::b(c)"),
            vec![
                TokenKind::Parameter(ParameterToken::Named {
                    sigil: '$',
                    name: "a".into()
                }),
                TokenKind::Parameter(ParameterToken::Named {
                    sigil: '$',
                    name: "a::b".into()
                }),
                TokenKind::Parameter(ParameterToken::Named {
                    sigil: '$',
                    name: "a(b)".into()
                }),
                TokenKind::Parameter(ParameterToken::Named {
                    sigil: '$',
                    name: "a::b(c)".into()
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
    fn unterminated_comment_runs_to_end_of_input() {
        // SQLite treats an unterminated block comment as running to EOF.
        assert_eq!(
            kinds("1 /* abc"),
            vec![TokenKind::Integer(1), TokenKind::Eof]
        );
        assert_eq!(kinds("/* abc"), vec![TokenKind::Eof]);
    }

    #[test]
    fn numeric_underscores() {
        assert_eq!(
            kinds("1_000 0x1_f 1_0.5 1e1_0"),
            vec![
                TokenKind::Integer(1000),
                TokenKind::Integer(31),
                TokenKind::Real(10.5),
                TokenKind::Real(10_000_000_000.0),
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn misplaced_numeric_underscores_are_unrecognized_tokens() {
        for sql in [
            "1_", "1__0", "1_.5", "0x_1", "1._5", "1e_5", "1_e5", "0x1f_",
        ] {
            match tokenize(sql) {
                Err(Error::Syntax { message, .. }) => assert!(
                    message.starts_with("unrecognized token: \""),
                    "{sql}: unexpected message {message}"
                ),
                other => panic!("{sql}: expected a syntax error, got {other:?}"),
            }
        }
    }

    #[test]
    fn malformed_literals_use_the_unrecognized_token_vocabulary() {
        for (sql, token) in [
            ("'abc", "'abc"),
            ("\"abc", "\"abc"),
            ("[abc", "[abc"),
            ("x'00", "x'00"),
            ("x'0'", "x'0'"),
            ("x'zz'", "x'zz'"),
            ("0x", "0x"),
            ("1e", "1e"),
            ("!", "!"),
        ] {
            match tokenize(sql) {
                Err(Error::Syntax { message, .. }) => assert_eq!(
                    message,
                    format!("unrecognized token: \"{token}\""),
                    "for {sql}"
                ),
                other => panic!("{sql}: expected a syntax error, got {other:?}"),
            }
        }
    }
}

/// Validates that every underscore in a numeric literal sits between digits
/// of the appropriate base.
fn validate_number_underscores(raw: &str, hex_literal: bool, input_len: usize) -> Result<()> {
    let check: fn(&u8) -> bool = if hex_literal {
        u8::is_ascii_hexdigit
    } else {
        u8::is_ascii_digit
    };
    let raw_bytes = raw.as_bytes();
    for (index, &byte) in raw_bytes.iter().enumerate() {
        if byte == b'_'
            && (index == 0
                || index + 1 >= raw_bytes.len()
                || !check(&raw_bytes[index - 1])
                || !check(&raw_bytes[index + 1]))
        {
            // SQLite reports QNUMBER underscore errors from the parser
            // without a source position (no caret context), while tokenizer
            // errors carry one. An offset past the end of the input encodes
            // that no-position error.
            return Err(Error::Syntax {
                message: format!("unrecognized token: \"{raw}\""),
                offset: input_len,
            });
        }
    }
    Ok(())
}

/// Converts a scanned numeric literal into its token kind.
fn finish_number_literal(
    raw: &str,
    float: bool,
    hex_literal: bool,
    input_len: usize,
) -> Result<TokenKind> {
    if hex_literal {
        let raw_digits = &raw[2..];
        let digits = if raw_digits.as_bytes().contains(&b'_') {
            Cow::Owned(raw_digits.chars().filter(|c| *c != '_').collect::<String>())
        } else {
            Cow::Borrowed(raw_digits)
        };
        let significant = digits.trim_start_matches('0');
        let value = u64::from_str_radix(significant, 16).ok();
        return match value {
            Some(value) if significant.len() <= 16 && i64::try_from(value).is_ok() => {
                Ok(TokenKind::Integer(value as i64))
            }
            _ if significant.is_empty() => Ok(TokenKind::Integer(0)),
            _ => Ok(TokenKind::IntegerText {
                text: raw.to_owned(),
                hex: true,
            }),
        };
    }
    let text = if raw.as_bytes().contains(&b'_') {
        Cow::Owned(raw.chars().filter(|c| *c != '_').collect::<String>())
    } else {
        Cow::Borrowed(raw)
    };
    if float || text.contains(['.', 'e', 'E']) {
        text.parse::<f64>()
            .map(TokenKind::Real)
            .map_err(|_| Error::Syntax {
                message: format!("unrecognized token: \"{raw}\""),
                offset: input_len,
            })
    } else if let Ok(value) = text.parse::<i64>() {
        Ok(TokenKind::Integer(value))
    } else {
        // Integer literals that do not fit in i64 keep their text: the
        // parser turns them into reals, except `-9223372036854775808`.
        Ok(TokenKind::IntegerText {
            text: raw.to_owned(),
            hex: false,
        })
    }
}
