//! Parser for FTS3/FTS4 MATCH expressions.
//!
//! Supports bare terms, `*` prefix terms, quoted phrases, `OR`, `AND`, `NOT`
//! (and the FTS `-term` negation), `NEAR` / `NEAR/N`, parentheses, and
//! column filters (`col:term`, `{col1 col2}:term`).

use super::tokenizer::Tokenizer;

/// One token inside a term or phrase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TermSpec {
    /// Normalized token text.
    pub text: String,
    /// Whether the final token is a prefix match (`term*`).
    pub prefix: bool,
}

/// A compiled term or phrase atom.
#[derive(Debug, Clone)]
pub(crate) struct Atom {
    /// Terms the atom looks for. A phrase requires them adjacent in order.
    pub terms: Vec<TermSpec>,
    /// Restricted columns, or `None` when the atom applies to every column.
    pub columns: Option<Vec<usize>>,
    /// Query-term indexes for `offsets()` and `snippet()`.
    pub term_indices: Vec<usize>,
}

/// The boolean structure of a MATCH expression.
#[derive(Debug, Clone)]
pub(crate) enum Node {
    /// Leaf referencing [`CompiledQuery::atoms`].
    Atom(usize),
    /// `left NEAR/N right`.
    Near {
        /// Left operand.
        left: Box<Node>,
        /// Right operand.
        right: Box<Node>,
        /// Maximum number of intervening tokens.
        distance: usize,
    },
    /// Conjunction.
    And(Vec<Node>),
    /// Disjunction.
    Or(Vec<Node>),
    /// Negation.
    Not(Box<Node>),
}

/// A complete compiled MATCH expression.
#[derive(Debug, Clone)]
pub(crate) struct CompiledQuery {
    /// Root of the boolean tree.
    pub root: Node,
    /// Leaf atoms in query order.
    pub atoms: Vec<Atom>,
    /// Number of distinct token positions across all atoms.
    #[allow(dead_code)]
    pub term_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Lexeme {
    Word(String),
    Phrase(String),
    LParen,
    RParen,
    LBrace,
    RBrace,
    Colon,
    Star,
    Minus,
}

fn lex(input: &str) -> Vec<Lexeme> {
    let chars: Vec<char> = input.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        match ch {
            '(' => {
                out.push(Lexeme::LParen);
                i += 1;
            }
            ')' => {
                out.push(Lexeme::RParen);
                i += 1;
            }
            '{' => {
                out.push(Lexeme::LBrace);
                i += 1;
            }
            '}' => {
                out.push(Lexeme::RBrace);
                i += 1;
            }
            ':' => {
                out.push(Lexeme::Colon);
                i += 1;
            }
            '*' => {
                out.push(Lexeme::Star);
                i += 1;
            }
            '-' => {
                out.push(Lexeme::Minus);
                i += 1;
            }
            '"' => {
                i += 1;
                let mut text = String::new();
                while i < chars.len() {
                    if chars[i] == '"' {
                        if i + 1 < chars.len() && chars[i + 1] == '"' {
                            text.push('"');
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    text.push(chars[i]);
                    i += 1;
                }
                out.push(Lexeme::Phrase(text));
            }
            _ => {
                let start = i;
                while i < chars.len() {
                    let c = chars[i];
                    if c.is_whitespace() || matches!(c, '(' | ')' | '{' | '}' | ':' | '*' | '"') {
                        break;
                    }
                    // A leading minus is handled by the caller; a minus inside
                    // a word is just part of the text handed to the tokenizer.
                    if c == '-' && i == start {
                        break;
                    }
                    i += 1;
                }
                if i == start {
                    i += 1;
                } else {
                    out.push(Lexeme::Word(chars[start..i].iter().collect()));
                }
            }
        }
    }
    out
}

struct Parser {
    lexemes: Vec<Lexeme>,
    pos: usize,
    columns: Vec<String>,
    tokenizer: Tokenizer,
    atoms: Vec<Atom>,
    term_count: usize,
    negations: Vec<Vec<Node>>,
}

impl Parser {
    fn peek(&self) -> Option<&Lexeme> {
        self.lexemes.get(self.pos)
    }

    fn next(&mut self) -> Option<Lexeme> {
        let lexeme = self.lexemes.get(self.pos).cloned();
        if lexeme.is_some() {
            self.pos += 1;
        }
        lexeme
    }

    fn is_keyword(&self, word: &str) -> bool {
        matches!(self.peek(), Some(Lexeme::Word(w)) if w == word)
    }

    fn parse_and(&mut self) -> Result<Option<Node>, String> {
        self.negations.push(Vec::new());
        let mut items = Vec::new();
        loop {
            match self.peek() {
                None | Some(Lexeme::RParen | Lexeme::RBrace) => break,
                Some(Lexeme::Word(w)) if w == "AND" => {
                    self.pos += 1;
                    continue;
                }
                Some(Lexeme::Colon) => {
                    // Stray colon: skip to avoid an infinite loop.
                    self.pos += 1;
                    continue;
                }
                _ => {}
            }
            // In the standard FTS3/FTS4 query syntax, OR binds more tightly
            // than implicit AND: `a OR b c` means `(a OR b) AND c`.
            let Some(item) = self.parse_or()? else {
                break;
            };
            items.push(item);
        }
        let negations = self.negations.pop().unwrap_or_default();
        for inner in negations {
            items.push(Node::Not(Box::new(inner)));
        }
        Ok(match items.len() {
            0 => None,
            1 => items.pop(),
            _ => Some(Node::And(items)),
        })
    }

    fn parse_or(&mut self) -> Result<Option<Node>, String> {
        let mut items = Vec::new();
        let Some(first) = self.parse_operand()? else {
            return Ok(None);
        };
        items.push(first);
        loop {
            let negations = self.skip_negations()?;
            if let Some(scope) = self.negations.last_mut() {
                scope.extend(negations);
            }
            if self.is_keyword("OR") {
                self.pos += 1;
                if let Some(next) = self.parse_operand()? {
                    items.push(next);
                }
            } else {
                break;
            }
        }
        Ok(match items.len() {
            0 => None,
            1 => items.pop(),
            _ => Some(Node::Or(items)),
        })
    }

    /// Consumes any `-term` / `NOT term` groups in front of the current
    /// token, returning the positive atoms they negate.
    fn skip_negations(&mut self) -> Result<Vec<Node>, String> {
        let mut out = Vec::new();
        loop {
            let negative = matches!(self.peek(), Some(Lexeme::Minus)) || self.is_keyword("NOT");
            if !negative {
                break;
            }
            self.pos += 1;
            if let Some(inner) = self.parse_primary()? {
                out.push(inner);
            }
        }
        Ok(out)
    }

    fn parse_operand(&mut self) -> Result<Option<Node>, String> {
        let negations = self.skip_negations()?;
        if let Some(scope) = self.negations.last_mut() {
            scope.extend(negations);
        }
        if matches!(
            self.peek(),
            None | Some(Lexeme::RParen | Lexeme::RBrace | Lexeme::Colon)
        ) || self.is_keyword("OR")
        {
            return Ok(None);
        }
        self.parse_near()
    }

    fn parse_near(&mut self) -> Result<Option<Node>, String> {
        let Some(mut left) = self.parse_primary()? else {
            return Ok(None);
        };
        loop {
            let distance = match self.peek() {
                Some(Lexeme::Word(w)) if w == "NEAR" => {
                    self.pos += 1;
                    Some(10usize)
                }
                Some(Lexeme::Word(w)) if w.starts_with("NEAR/") => {
                    let digits = &w[5..];
                    let value = digits
                        .parse::<usize>()
                        .map_err(|_| format!("malformed MATCH expression: [{w}]"))?;
                    self.pos += 1;
                    Some(value)
                }
                _ => None,
            };
            let Some(distance) = distance else {
                break;
            };
            let Some(right) = self.parse_primary()? else {
                return Err("malformed MATCH expression".to_owned());
            };
            left = Node::Near {
                left: Box::new(left),
                right: Box::new(right),
                distance,
            };
        }
        Ok(Some(left))
    }

    fn parse_primary(&mut self) -> Result<Option<Node>, String> {
        match self.next() {
            None | Some(Lexeme::Star | Lexeme::RParen | Lexeme::RBrace | Lexeme::Colon) => Ok(None),
            Some(Lexeme::LParen) => {
                let inner = self.parse_and()?;
                match self.next() {
                    Some(Lexeme::RParen) => {}
                    _ => return Err("malformed MATCH expression".to_owned()),
                }
                Ok(inner)
            }
            Some(Lexeme::LBrace) => {
                let mut names = Vec::new();
                loop {
                    match self.next() {
                        Some(Lexeme::Word(word)) => names.push(word),
                        Some(Lexeme::RBrace) => break,
                        _ => return Err("malformed MATCH expression".to_owned()),
                    }
                }
                if self.next() != Some(Lexeme::Colon) {
                    return Err("malformed MATCH expression".to_owned());
                }
                let columns = self.resolve_columns(&names)?;
                let inner = self.parse_primary()?;
                Ok(inner.map(|node| self.apply_columns(node, &columns)))
            }
            Some(Lexeme::Word(word)) => {
                if self.peek() == Some(&Lexeme::Colon) {
                    self.pos += 1;
                    let columns = self.resolve_columns(std::slice::from_ref(&word))?;
                    let inner = self.parse_primary()?;
                    return Ok(inner.map(|node| self.apply_columns(node, &columns)));
                }
                let prefix = self.peek() == Some(&Lexeme::Star);
                if prefix {
                    self.pos += 1;
                }
                Ok(self.make_term(&word, prefix))
            }
            Some(Lexeme::Phrase(text)) => {
                let prefix = self.peek() == Some(&Lexeme::Star);
                if prefix {
                    self.pos += 1;
                }
                Ok(self.make_phrase(&text, prefix))
            }
            Some(Lexeme::Minus) => {
                let inner = self.parse_primary()?;
                Ok(inner.map(|node| Node::Not(Box::new(node))))
            }
        }
    }

    fn resolve_columns(&self, names: &[String]) -> Result<Vec<usize>, String> {
        let mut columns = Vec::new();
        for name in names {
            let index = self
                .columns
                .iter()
                .position(|column| column.eq_ignore_ascii_case(name))
                .ok_or_else(|| format!("no such column: {name}"))?;
            columns.push(index);
        }
        Ok(columns)
    }

    fn apply_columns(&mut self, node: Node, columns: &[usize]) -> Node {
        let mut node = node;
        match &mut node {
            Node::Atom(index) => {
                let existing = self.atoms[*index].columns.take();
                let combined = match existing {
                    Some(existing) => existing
                        .into_iter()
                        .filter(|column| columns.contains(column))
                        .collect(),
                    None => columns.to_vec(),
                };
                self.atoms[*index].columns = Some(combined);
            }
            Node::Near { left, right, .. } => {
                **left = self.apply_columns((**left).clone(), columns);
                **right = self.apply_columns((**right).clone(), columns);
            }
            Node::And(items) | Node::Or(items) => {
                *items = items
                    .iter()
                    .cloned()
                    .map(|item| self.apply_columns(item, columns))
                    .collect();
            }
            Node::Not(inner) => {
                **inner = self.apply_columns((**inner).clone(), columns);
            }
        }
        node
    }

    fn make_term(&mut self, text: &str, prefix: bool) -> Option<Node> {
        let tokens = self.tokenizer.terms(text);
        if tokens.is_empty() {
            return None;
        }
        if tokens.len() == 1 {
            let term_index = self.term_count;
            self.term_count += 1;
            let index = self.atoms.len();
            self.atoms.push(Atom {
                terms: vec![TermSpec {
                    text: tokens[0].clone(),
                    prefix,
                }],
                columns: None,
                term_indices: vec![term_index],
            });
            return Some(Node::Atom(index));
        }
        let terms: Vec<TermSpec> = tokens
            .iter()
            .enumerate()
            .map(|(position, token)| TermSpec {
                text: token.clone(),
                prefix: prefix && position + 1 == tokens.len(),
            })
            .collect();
        let term_indices = (0..terms.len())
            .map(|_| {
                let index = self.term_count;
                self.term_count += 1;
                index
            })
            .collect();
        let index = self.atoms.len();
        self.atoms.push(Atom {
            terms,
            columns: None,
            term_indices,
        });
        Some(Node::Atom(index))
    }

    fn make_phrase(&mut self, text: &str, prefix: bool) -> Option<Node> {
        let tokens = self.tokenizer.terms(text);
        if tokens.is_empty() {
            return None;
        }
        let terms: Vec<TermSpec> = tokens
            .iter()
            .enumerate()
            .map(|(position, token)| TermSpec {
                text: token.clone(),
                prefix: prefix && position + 1 == tokens.len(),
            })
            .collect();
        let term_indices = (0..terms.len())
            .map(|_| {
                let index = self.term_count;
                self.term_count += 1;
                index
            })
            .collect();
        let index = self.atoms.len();
        self.atoms.push(Atom {
            terms,
            columns: None,
            term_indices,
        });
        Some(Node::Atom(index))
    }
}

/// Parses a MATCH expression against `columns` with `tokenizer`.
pub(crate) fn compile(
    input: &str,
    columns: &[String],
    tokenizer: &Tokenizer,
) -> Result<CompiledQuery, String> {
    // Term indices reported by offsets()/snippet() count only positive
    // (non-negated) atoms, in query order.
    fn positive_atoms(node: &Node, out: &mut Vec<usize>) {
        match node {
            Node::Atom(index) => out.push(*index),
            Node::Near { left, right, .. } => {
                positive_atoms(left, out);
                positive_atoms(right, out);
            }
            Node::And(items) | Node::Or(items) => {
                for item in items {
                    positive_atoms(item, out);
                }
            }
            Node::Not(_) => {}
        }
    }
    let lexemes = lex(input);
    let mut parser = Parser {
        lexemes,
        pos: 0,
        columns: columns.to_vec(),
        tokenizer: tokenizer.clone(),
        atoms: Vec::new(),
        term_count: 0,
        negations: Vec::new(),
    };
    let root = parser.parse_and()?;
    let root = match root {
        Some(root) => root,
        // An empty query matches nothing.
        None => Node::And(Vec::new()),
    };
    let mut positive = Vec::new();
    positive_atoms(&root, &mut positive);
    positive.sort_unstable();
    let mut next_term = 0usize;
    let mut atoms = parser.atoms;
    for (index, atom) in atoms.iter_mut().enumerate() {
        if positive.contains(&index) {
            atom.term_indices = (0..atom.terms.len())
                .map(|_| {
                    let current = next_term;
                    next_term += 1;
                    current
                })
                .collect();
        } else {
            atom.term_indices = vec![0; atom.terms.len()];
        }
    }
    Ok(CompiledQuery {
        root,
        atoms,
        term_count: next_term,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compile_simple(input: &str) -> CompiledQuery {
        compile(input, &["a".to_owned(), "b".to_owned()], &Tokenizer::Simple).unwrap()
    }

    #[test]
    fn parses_terms_and_phrases() {
        let query = compile_simple("\"hello world\" foo*");
        assert_eq!(query.atoms.len(), 2);
        assert_eq!(query.atoms[0].terms.len(), 2);
        assert!(query.atoms[1].terms[0].prefix);
        assert_eq!(query.term_count, 3);
    }

    #[test]
    fn parses_boolean_and_near() {
        let query = compile_simple("a:hello OR b:\"foo bar\" NEAR/3 baz");
        assert_eq!(query.atoms.len(), 3);
        assert_eq!(query.atoms[0].columns, Some(vec![0]));
        assert_eq!(query.atoms[1].columns, Some(vec![1]));
        assert!(matches!(query.root, Node::Or(_)));
    }

    #[test]
    fn parses_not_and_minus() {
        let query = compile_simple("hello -world NOT foo");
        assert!(matches!(query.root, Node::And(_)));
        assert_eq!(query.atoms.len(), 3);
    }
}
