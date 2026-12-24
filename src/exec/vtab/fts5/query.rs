//! The FTS5 `MATCH` query language: parsing, matching and phrase instances.

use super::tokenizer::Tokenizer;

/// A parsed FTS5 full-text query.
#[derive(Debug, Clone)]
pub enum Query {
    /// One term; `prefix` allows any term starting with it.
    Term {
        /// Normalized term.
        term: String,
        /// Whether a trailing `*` allows a prefix match.
        prefix: bool,
    },
    /// A sequence of adjacent tokens.
    Phrase {
        /// Terms in order; only the last may be a prefix.
        terms: Vec<(String, bool)>,
    },
    /// Every child must match.
    And(Vec<Query>),
    /// At least one child must match.
    Or(Vec<Query>),
    /// The child must not match.
    Not(Box<Query>),
    /// Children must match within `distance` tokens in the same column.
    Near {
        /// Child queries.
        children: Vec<Query>,
        /// Maximum token distance.
        distance: usize,
    },
    /// Restrict the child to some columns.
    Column {
        /// Column names.
        columns: Vec<String>,
        /// Whether the named columns are excluded instead of included.
        exclude: bool,
        /// Restricted query.
        inner: Box<Query>,
    },
    /// `^`: the child must match at the start of a column.
    Anchor(Box<Query>),
}

/// One matched phrase occurrence in a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Instance {
    /// Index of the phrase within the query.
    pub phrase: usize,
    /// Column index.
    pub column: usize,
    /// First token position.
    pub start: usize,
    /// Number of tokens covered by the phrase.
    pub size: usize,
}

impl Instance {
    /// One past the last token position.
    #[must_use]
    pub fn end(self) -> usize {
        self.start + self.size
    }
}

/// Parses a MATCH expression.
pub fn parse(text: &str, tokenizer: &Tokenizer) -> std::result::Result<Query, String> {
    let tokens = lex(text)?;
    let mut parser = Parser {
        tokens,
        position: 0,
        tokenizer,
    };
    let query = parser.parse_expr()?;
    if parser.position != parser.tokens.len() {
        return Err(parser.error_here());
    }
    Ok(query)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Word(String),
    Quoted(String),
    LeftParen,
    RightParen,
    LeftBrace,
    RightBrace,
    Colon,
    Star,
    Caret,
    Plus,
    Minus,
    Comma,
}

impl Token {
    fn text(&self) -> String {
        match self {
            Self::Word(word) => word.clone(),
            Self::Quoted(text) => format!("\"{text}\""),
            Self::LeftParen => "(".to_owned(),
            Self::RightParen => ")".to_owned(),
            Self::LeftBrace => "{".to_owned(),
            Self::RightBrace => "}".to_owned(),
            Self::Colon => ":".to_owned(),
            Self::Star => "*".to_owned(),
            Self::Caret => "^".to_owned(),
            Self::Plus => "+".to_owned(),
            Self::Minus => "-".to_owned(),
            Self::Comma => ",".to_owned(),
        }
    }
}

fn is_bareword(byte: u8) -> bool {
    byte >= 0x80 || byte.is_ascii_alphanumeric() || byte == b'_' || byte == 0x1A
}

fn lex(text: &str) -> std::result::Result<Vec<Token>, String> {
    let bytes = text.as_bytes();
    let mut tokens = Vec::new();
    let mut position = 0;
    while position < bytes.len() {
        let byte = bytes[position];
        if byte == b' ' || byte == b'\t' || byte == b'\n' || byte == b'\r' {
            position += 1;
            continue;
        }
        match byte {
            b'(' => {
                tokens.push(Token::LeftParen);
                position += 1;
            }
            b')' => {
                tokens.push(Token::RightParen);
                position += 1;
            }
            b'{' => {
                tokens.push(Token::LeftBrace);
                position += 1;
            }
            b'}' => {
                tokens.push(Token::RightBrace);
                position += 1;
            }
            b':' => {
                tokens.push(Token::Colon);
                position += 1;
            }
            b'*' => {
                tokens.push(Token::Star);
                position += 1;
            }
            b'^' => {
                tokens.push(Token::Caret);
                position += 1;
            }
            b'+' => {
                tokens.push(Token::Plus);
                position += 1;
            }
            b'-' => {
                tokens.push(Token::Minus);
                position += 1;
            }
            b',' => {
                tokens.push(Token::Comma);
                position += 1;
            }
            b'"' => {
                position += 1;
                let mut value = String::new();
                let mut closed = false;
                while position < bytes.len() {
                    if bytes[position] == b'"' {
                        if bytes.get(position + 1) == Some(&b'"') {
                            value.push('"');
                            position += 2;
                        } else {
                            position += 1;
                            closed = true;
                            break;
                        }
                    } else {
                        let rest = &text[position..];
                        let character = rest.chars().next().unwrap_or_default();
                        value.push(character);
                        position += character.len_utf8();
                    }
                }
                if !closed {
                    return Err("unterminated string".to_owned());
                }
                tokens.push(Token::Quoted(value));
            }
            byte if is_bareword(byte) => {
                let start = position;
                position += 1;
                while position < bytes.len() && is_bareword(bytes[position]) {
                    position += 1;
                }
                tokens.push(Token::Word(text[start..position].to_owned()));
            }
            _ => {
                let character = text[position..].chars().next().unwrap_or_default();
                return Err(format!("fts5: syntax error near \"{character}\""));
            }
        }
    }
    Ok(tokens)
}

struct Parser<'a> {
    tokens: Vec<Token>,
    position: usize,
    tokenizer: &'a Tokenizer,
}

impl Parser<'_> {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.position)
    }

    fn bump(&mut self) -> Option<Token> {
        let token = self.tokens.get(self.position).cloned();
        if token.is_some() {
            self.position += 1;
        }
        token
    }

    fn eat(&mut self, token: &Token) -> bool {
        if self.peek() == Some(token) {
            self.position += 1;
            true
        } else {
            false
        }
    }

    fn error_here(&self) -> String {
        let text = match self.peek() {
            Some(token) => token.text(),
            None => String::new(),
        };
        format!("fts5: syntax error near \"{text}\"")
    }

    fn keyword(&self, keyword: &str) -> bool {
        matches!(self.peek(), Some(Token::Word(word)) if word == keyword)
    }

    fn parse_expr(&mut self) -> std::result::Result<Query, String> {
        let mut parts = vec![self.parse_and()?];
        while self.keyword("OR") {
            self.bump();
            parts.push(self.parse_and()?);
        }
        Ok(if parts.len() == 1 {
            parts
                .pop()
                .unwrap_or_else(|| Query::Phrase { terms: Vec::new() })
        } else {
            Query::Or(parts)
        })
    }

    fn parse_and(&mut self) -> std::result::Result<Query, String> {
        let mut left = self.parse_atom_expr()?;
        loop {
            if self.keyword("AND") {
                self.bump();
                let right = self.parse_atom_expr()?;
                left = match left {
                    Query::And(mut parts) => {
                        parts.push(right);
                        Query::And(parts)
                    }
                    other => Query::And(vec![other, right]),
                };
            } else if self.keyword("NOT") {
                self.bump();
                let right = self.parse_atom_expr()?;
                left = Query::And(vec![left, Query::Not(Box::new(right))]);
            } else {
                break;
            }
        }
        Ok(left)
    }

    fn parse_atom_expr(&mut self) -> std::result::Result<Query, String> {
        if self.eat(&Token::LeftParen) {
            let inner = self.parse_expr()?;
            if !self.eat(&Token::RightParen) {
                return Err(self.error_here());
            }
            return Ok(inner);
        }
        self.parse_implicit_and()
    }

    fn parse_implicit_and(&mut self) -> std::result::Result<Query, String> {
        let mut parts = vec![self.parse_cnearset()?];
        while self.starts_cnearset() {
            parts.push(self.parse_cnearset()?);
        }
        Ok(if parts.len() == 1 {
            parts
                .pop()
                .unwrap_or_else(|| Query::Phrase { terms: Vec::new() })
        } else {
            Query::And(parts)
        })
    }

    fn starts_cnearset(&self) -> bool {
        match self.peek() {
            Some(
                Token::Quoted(_) | Token::LeftBrace | Token::Caret | Token::Minus | Token::Word(_),
            ) => !self.keyword("AND") && !self.keyword("OR") && !self.keyword("NOT"),
            _ => false,
        }
    }

    fn parse_cnearset(&mut self) -> std::result::Result<Query, String> {
        if let Some(colset) = self.try_parse_colset()? {
            if !self.eat(&Token::Colon) {
                return Err(self.error_here());
            }
            let inner = if self.eat(&Token::LeftParen) {
                let inner = self.parse_expr()?;
                if !self.eat(&Token::RightParen) {
                    return Err(self.error_here());
                }
                inner
            } else {
                self.parse_nearset()?
            };
            return Ok(Query::Column {
                columns: colset.0,
                exclude: colset.1,
                inner: Box::new(inner),
            });
        }
        self.parse_nearset()
    }

    fn try_parse_colset(&mut self) -> std::result::Result<Option<(Vec<String>, bool)>, String> {
        match self.peek() {
            Some(Token::Word(_))
                if !self.keyword("AND") && !self.keyword("OR") && !self.keyword("NOT") =>
            {
                if self.tokens.get(self.position + 1) == Some(&Token::Colon)
                    && let Some(Token::Word(name)) = self.bump()
                {
                    return Ok(Some((vec![name], false)));
                }
                Ok(None)
            }
            Some(Token::Quoted(_)) => {
                if self.tokens.get(self.position + 1) == Some(&Token::Colon)
                    && let Some(Token::Quoted(name)) = self.bump()
                {
                    return Ok(Some((vec![name], false)));
                }
                Ok(None)
            }
            Some(Token::LeftBrace) => Ok(Some((self.parse_brace_colset()?, false))),
            Some(Token::Minus) => {
                if !matches!(
                    self.tokens.get(self.position + 1),
                    Some(Token::LeftBrace | Token::Word(_) | Token::Quoted(_))
                ) {
                    return Ok(None);
                }
                self.bump();
                match self.peek() {
                    Some(Token::LeftBrace) => Ok(Some((self.parse_brace_colset()?, true))),
                    Some(Token::Word(_)) => {
                        if let Some(Token::Word(name)) = self.bump() {
                            Ok(Some((vec![name], true)))
                        } else {
                            Ok(None)
                        }
                    }
                    Some(Token::Quoted(_)) => {
                        if let Some(Token::Quoted(name)) = self.bump() {
                            Ok(Some((vec![name], true)))
                        } else {
                            Ok(None)
                        }
                    }
                    _ => Ok(None),
                }
            }
            _ => Ok(None),
        }
    }

    fn parse_brace_colset(&mut self) -> std::result::Result<Vec<String>, String> {
        if !self.eat(&Token::LeftBrace) {
            return Err(self.error_here());
        }
        let mut columns = Vec::new();
        loop {
            match self.bump() {
                Some(Token::RightBrace) => break,
                Some(Token::Word(name) | Token::Quoted(name)) => columns.push(name),
                _ => return Err(self.error_here()),
            }
        }
        Ok(columns)
    }

    fn parse_nearset(&mut self) -> std::result::Result<Query, String> {
        if self.eat(&Token::Caret) {
            return Ok(Query::Anchor(Box::new(self.parse_phrase()?)));
        }
        if let Some(Token::Word(word)) = self.peek()
            && self.tokens.get(self.position + 1) == Some(&Token::LeftParen)
        {
            if word == "NEAR" {
                return self.parse_near();
            }
            return Err(self.error_here());
        }
        self.parse_phrase()
    }

    fn parse_near(&mut self) -> std::result::Result<Query, String> {
        self.bump(); // NEAR
        if !self.eat(&Token::LeftParen) {
            return Err(self.error_here());
        }
        let mut children = Vec::new();
        loop {
            match self.peek() {
                Some(Token::RightParen | Token::Comma) | None => break,
                _ => children.push(self.parse_phrase()?),
            }
        }
        if children.is_empty() {
            return Err(self.error_here());
        }
        let mut distance = 10usize;
        if self.eat(&Token::Comma) {
            match self.bump() {
                Some(Token::Word(number)) => {
                    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
                        return Err(format!("expected integer, got \"{number}\""));
                    }
                    distance = number.parse::<usize>().unwrap_or(usize::MAX);
                }
                _ => return Err(self.error_here()),
            }
        }
        if !self.eat(&Token::RightParen) {
            return Err(self.error_here());
        }
        Ok(Query::Near { children, distance })
    }

    fn parse_phrase(&mut self) -> std::result::Result<Query, String> {
        let first = self.parse_string()?;
        let mut terms = self.tokenize(&first);
        if self.eat(&Token::Star)
            && let Some(last) = terms.last_mut()
        {
            last.1 = true;
        }
        while self.eat(&Token::Plus) {
            let next = self.parse_string()?;
            let mut appended = self.tokenize(&next);
            if self.eat(&Token::Star)
                && let Some(last) = appended.last_mut()
            {
                last.1 = true;
            }
            terms.extend(appended);
        }
        if terms.len() == 1 {
            let (term, prefix) = terms.pop().unwrap_or_default();
            Ok(Query::Term { term, prefix })
        } else {
            Ok(Query::Phrase { terms })
        }
    }

    fn parse_string(&mut self) -> std::result::Result<String, String> {
        if self.keyword("AND") || self.keyword("OR") || self.keyword("NOT") {
            return Err(self.error_here());
        }
        match self.bump() {
            Some(Token::Quoted(text) | Token::Word(text)) => Ok(text),
            _ => Err(self.error_here()),
        }
    }

    fn tokenize(&self, text: &str) -> Vec<(String, bool)> {
        self.tokenizer
            .tokenize(text)
            .into_iter()
            .map(|token| (token.term, false))
            .collect()
    }
}

/// A document's tokens, one vector per column.
pub type Document = [Vec<String>];

/// Evaluates a query against one document, returning the matching phrase
/// instances (empty for a query that matches without any phrase, which only
/// happens for negated-only terms).
#[must_use]
pub fn instances(query: &Query, columns: &[String], document: &Document) -> Option<Vec<Instance>> {
    let all: Vec<usize> = (0..document.len()).collect();
    let mut phrase = 0usize;
    evaluate(query, columns, document, &all, &mut phrase)
}

fn column_indexes(columns: &[String], names: &[String]) -> Vec<usize> {
    names
        .iter()
        .filter_map(|name| {
            columns
                .iter()
                .position(|column| column.eq_ignore_ascii_case(name))
        })
        .collect()
}

#[allow(clippy::too_many_lines)]
fn evaluate(
    query: &Query,
    columns: &[String],
    document: &Document,
    allowed: &[usize],
    phrase_counter: &mut usize,
) -> Option<Vec<Instance>> {
    match query {
        Query::Term { term, prefix } => {
            let phrase = *phrase_counter;
            *phrase_counter += 1;
            let mut instances = Vec::new();
            for &column in allowed {
                let Some(tokens) = document.get(column) else {
                    continue;
                };
                for (position, token) in tokens.iter().enumerate() {
                    let hit = if *prefix {
                        token.starts_with(term.as_str())
                    } else {
                        token == term
                    };
                    if hit {
                        instances.push(Instance {
                            phrase,
                            column,
                            start: position,
                            size: 1,
                        });
                    }
                }
            }
            (!instances.is_empty()).then_some(instances)
        }
        Query::Phrase { terms } => {
            let phrase = *phrase_counter;
            *phrase_counter += 1;
            if terms.is_empty() {
                return None;
            }
            let mut instances = Vec::new();
            for &column in allowed {
                let Some(tokens) = document.get(column) else {
                    continue;
                };
                if tokens.len() < terms.len() {
                    continue;
                }
                for start in 0..=tokens.len() - terms.len() {
                    let hit = terms.iter().enumerate().all(|(offset, (term, prefix))| {
                        let token = &tokens[start + offset];
                        if *prefix && offset + 1 == terms.len() {
                            token.starts_with(term.as_str())
                        } else {
                            token == term
                        }
                    });
                    if hit {
                        instances.push(Instance {
                            phrase,
                            column,
                            start,
                            size: terms.len(),
                        });
                    }
                }
            }
            (!instances.is_empty()).then_some(instances)
        }
        Query::And(parts) => {
            let mut instances = Vec::new();
            for part in parts {
                instances.extend(evaluate(part, columns, document, allowed, phrase_counter)?);
            }
            Some(instances)
        }
        Query::Or(parts) => {
            let mut instances = Vec::new();
            let mut any = false;
            for part in parts {
                if let Some(part_instances) =
                    evaluate(part, columns, document, allowed, phrase_counter)
                {
                    any = true;
                    instances.extend(part_instances);
                }
            }
            any.then_some(instances)
        }
        Query::Not(inner) => {
            if evaluate(inner, columns, document, allowed, phrase_counter).is_some() {
                None
            } else {
                Some(Vec::new())
            }
        }
        Query::Near { children, distance } => {
            let matched: Vec<Vec<Instance>> = children
                .iter()
                .map(|child| evaluate(child, columns, document, allowed, phrase_counter))
                .collect::<Option<_>>()?;
            let mut marks: Vec<Vec<bool>> = matched
                .iter()
                .map(|child| vec![false; child.len()])
                .collect();
            let mut indexes = vec![0usize; matched.len()];
            let mut any = false;
            recurse_near(&matched, 0, &mut indexes, *distance, &mut marks, &mut any);
            if !any {
                return None;
            }
            let mut out = Vec::new();
            for (child_index, child) in matched.iter().enumerate() {
                for (instance_index, instance) in child.iter().enumerate() {
                    if marks[child_index][instance_index] {
                        out.push(*instance);
                    }
                }
            }
            Some(out)
        }
        Query::Column {
            columns: names,
            exclude,
            inner,
        } => {
            let wanted = column_indexes(columns, names);
            let restricted: Vec<usize> = allowed
                .iter()
                .copied()
                .filter(|column| {
                    if *exclude {
                        !wanted.contains(column)
                    } else {
                        wanted.contains(column)
                    }
                })
                .collect();
            if restricted.is_empty() {
                return None;
            }
            evaluate(inner, columns, document, &restricted, phrase_counter)
        }
        Query::Anchor(inner) => {
            let instances = evaluate(inner, columns, document, allowed, phrase_counter)?;
            let anchored: Vec<Instance> = instances
                .into_iter()
                .filter(|instance| instance.start == 0)
                .collect();
            (!anchored.is_empty()).then_some(anchored)
        }
    }
}

fn recurse_near(
    matched: &[Vec<Instance>],
    index: usize,
    indexes: &mut [usize],
    distance: usize,
    marks: &mut [Vec<bool>],
    any: &mut bool,
) {
    if index == matched.len() {
        let mut column = None;
        let mut max_start = 0usize;
        let mut min_end = usize::MAX;
        for (child_index, &instance_index) in indexes.iter().enumerate() {
            let instance = matched[child_index][instance_index];
            if let Some(column) = column {
                if instance.column != column {
                    return;
                }
            } else {
                column = Some(instance.column);
            }
            max_start = max_start.max(instance.start);
            min_end = min_end.min(instance.end());
        }
        if max_start <= min_end.saturating_add(distance) {
            *any = true;
            for (child_index, &instance_index) in indexes.iter().enumerate() {
                marks[child_index][instance_index] = true;
            }
        }
        return;
    }
    for instance_index in 0..matched[index].len() {
        indexes[index] = instance_index;
        recurse_near(matched, index + 1, indexes, distance, marks, any);
    }
}
