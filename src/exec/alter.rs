//! Token-span rewrites of stored schema SQL for `ALTER TABLE`.
//!
//! The stored SQL is kept as the user wrote it; these helpers splice text at
//! byte offsets taken from the lexer's tokens, so everything outside the
//! edited span (spacing, quoting, comments) survives unchanged.

use crate::{
    error::{Error, Result},
    sql::{
        ast::{
            Compound, Expr, InsertSource, Query, Select, Statement, TableRef, TableSource,
            UpsertAction,
        },
        lexer::{self, Keyword, Punct, Token, TokenKind},
        parser,
    },
};

/// Quotes an identifier for use in rewritten SQL.
pub(super) fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Whether `name` can be written without quotes.
fn is_simple_ident(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn replacement(name: &str, force_quote: bool) -> String {
    if force_quote || !is_simple_ident(name) || is_keyword_name(name) {
        quote_ident(name)
    } else {
        name.to_owned()
    }
}

fn is_keyword_name(name: &str) -> bool {
    matches!(
        lexer::tokenize(name),
        Ok(tokens)
            if matches!(
                tokens.as_slice(),
                [
                    Token {
                        kind: TokenKind::Keyword(_),
                        ..
                    },
                    Token {
                        kind: TokenKind::Eof,
                        ..
                    }
                ]
            )
    )
}

fn token_was_quoted(sql: &str, token: &Token) -> bool {
    matches!(
        sql.as_bytes().get(token.start),
        Some(b'"' | b'[' | b'`' | b'\'')
    )
}

fn replacement_for(sql: &str, token: &Token, name: &str, force_quote: bool) -> String {
    replacement(name, force_quote || token_was_quoted(sql, token))
}

fn tokens(sql: &str) -> Result<Vec<Token>> {
    lexer::tokenize(sql)
}

fn token_name(token: &Token) -> Option<&str> {
    match &token.kind {
        TokenKind::Ident(name) | TokenKind::String(name) => Some(name),
        TokenKind::Keyword(keyword) => keyword.identifier_text(),
        _ => None,
    }
}

fn name_matches(token: &Token, name: &str) -> bool {
    token_name(token).is_some_and(|found| found.eq_ignore_ascii_case(name))
}

fn is_keyword(token: &Token, keyword: Keyword) -> bool {
    matches!(token.kind, TokenKind::Keyword(found) if found == keyword)
}

/// Whether the token at `index` is the name in `expr AS name`.
fn is_alias_token(tokens: &[Token], index: usize) -> bool {
    index > 0 && matches!(tokens[index - 1].kind, TokenKind::Keyword(Keyword::As))
}

/// Names introduced by `AS` aliases, with their token index.
fn alias_names(tokens: &[Token]) -> Vec<(usize, String)> {
    tokens
        .iter()
        .enumerate()
        .filter(|(index, _)| is_alias_token(tokens, *index))
        .filter_map(|(index, token)| token_name(token).map(|name| (index, name.to_owned())))
        .collect()
}

/// Whether the token at `index` is an alias used as a column qualifier
/// (`alias.column`).
fn is_alias_qualifier(tokens: &[Token], index: usize, aliases: &[(usize, String)]) -> bool {
    matches!(
        tokens.get(index + 1).map(|token| &token.kind),
        Some(TokenKind::Punct(Punct::Dot))
    ) && aliases
        .iter()
        .any(|(_, alias)| name_matches(&tokens[index], alias))
}

/// The qualifier of a `qualifier.column` reference at `index`.
fn qualifier(tokens: &[Token], index: usize) -> Option<&str> {
    if index >= 2 && matches!(tokens[index - 1].kind, TokenKind::Punct(Punct::Dot)) {
        token_name(&tokens[index - 2])
    } else {
        None
    }
}

/// Whether the token at `index` is a column of the `NEW`/`OLD`/`EXCLUDED`
/// pseudo tables.
fn is_pseudo_column(tokens: &[Token], index: usize) -> bool {
    qualifier(tokens, index).is_some_and(|name| {
        ["new", "old", "excluded"]
            .iter()
            .any(|pseudo| name.eq_ignore_ascii_case(pseudo))
    })
}

/// Token indices of the column list in `UPDATE OF col, ... ON`.
fn update_of_columns(tokens: &[Token]) -> Vec<usize> {
    let mut columns = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        if !is_keyword(token, Keyword::Update) {
            continue;
        }
        if !tokens.get(index + 1).is_some_and(|token| {
            token_name(token).is_some_and(|name| name.eq_ignore_ascii_case("of"))
        }) {
            continue;
        }
        let mut cursor = index + 2;
        while cursor < tokens.len() && !is_keyword(&tokens[cursor], Keyword::On) {
            columns.push(cursor);
            cursor += 1;
        }
    }
    columns
}

/// Token ranges of `INSERT INTO table ( ... )` column lists, with the name of
/// the table each list belongs to.
fn insert_column_lists(tokens: &[Token]) -> Vec<(usize, usize, Option<String>)> {
    let mut ranges = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let insert = is_keyword(&tokens[index], Keyword::Insert)
            || token_name(&tokens[index]).is_some_and(|name| name.eq_ignore_ascii_case("replace"));
        if !insert {
            index += 1;
            continue;
        }
        let mut cursor = index + 1;
        while cursor < tokens.len() && !is_keyword(&tokens[cursor], Keyword::Into) {
            cursor += 1;
        }
        cursor += 1;
        let mut target = None;
        if cursor < tokens.len()
            && let Some(name) = token_name(&tokens[cursor])
        {
            target = Some(name.to_owned());
            cursor += 1;
        }
        if cursor + 1 < tokens.len() && matches!(tokens[cursor].kind, TokenKind::Punct(Punct::Dot))
        {
            if let Some(name) = tokens.get(cursor + 1).and_then(token_name) {
                target = Some(name.to_owned());
            }
            cursor += 2;
        }
        if cursor < tokens.len() && matches!(tokens[cursor].kind, TokenKind::Punct(Punct::LParen)) {
            let open = cursor;
            let mut depth = 0usize;
            let mut close = None;
            for (position, token) in tokens.iter().enumerate().skip(open) {
                match token.kind {
                    TokenKind::Punct(Punct::LParen) => depth += 1,
                    TokenKind::Punct(Punct::RParen) => {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(position);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            if let Some(close) = close {
                ranges.push((open, close, target));
                index = close;
            }
        }
        index += 1;
    }
    ranges
}

/// Index of a `[schema.]name` declared after `keyword`, skipping
/// `IF NOT EXISTS`.
fn declared_name(tokens: &[Token], keyword: usize) -> Option<usize> {
    let mut index = keyword + 1;
    while tokens.get(index).is_some_and(|token| {
        matches!(
            token.kind,
            TokenKind::Keyword(Keyword::If | Keyword::Not | Keyword::Exists)
        )
    }) {
        index += 1;
    }
    if index + 2 < tokens.len() && matches!(tokens[index + 1].kind, TokenKind::Punct(Punct::Dot)) {
        index += 2;
    }
    (index < tokens.len()).then_some(index)
}

/// Index of the object's own name token in `CREATE TRIGGER`/`CREATE VIEW`.
fn object_name_token(tokens: &[Token], object_name: &str) -> Option<usize> {
    let create = tokens
        .iter()
        .position(|token| is_keyword(token, Keyword::Create))?;
    let mut index = create + 1;
    if tokens.get(index).is_some_and(|token| {
        matches!(
            token.kind,
            TokenKind::Keyword(Keyword::Temp | Keyword::Temporary)
        )
    }) {
        index += 1;
    }
    let is_trigger = tokens.get(index).is_some_and(|token| {
        token_name(token).is_some_and(|name| name.eq_ignore_ascii_case("trigger"))
    });
    let is_view = tokens
        .get(index)
        .is_some_and(|token| is_keyword(token, Keyword::View));
    if !is_trigger && !is_view {
        return None;
    }
    let index = declared_name(tokens, index)?;
    name_matches(tokens.get(index)?, object_name).then_some(index)
}

/// Replaces one byte span, from the end of the string backwards through a
/// list of edits so earlier offsets stay valid.
fn apply_edits(sql: &str, mut edits: Vec<(usize, usize, String)>) -> String {
    edits.sort_by_key(|(start, _, _)| std::cmp::Reverse(*start));
    let mut out = sql.to_owned();
    for (start, end, text) in edits {
        out.replace_range(start..end, &text);
    }
    out
}

/// Replaces the token at `index` with `text`.
fn replace_token(sql: &str, tokens: &[Token], index: usize, text: String) -> String {
    apply_edits(sql, vec![(tokens[index].start, tokens[index].end, text)])
}

struct Segment {
    /// First token index of the segment.
    first: usize,
    /// Token index just past the segment.
    last: usize,
    /// Byte offset of a column's name token, for column segments.
    name_start: Option<usize>,
    /// Column name, for column segments.
    name: Option<String>,
    /// Whether this segment is a table constraint.
    constraint: bool,
    /// Whether a column segment declares `UNIQUE`.
    unique: bool,
}

struct TableSql {
    table_name: usize,
    segments: Vec<Segment>,
    /// Comma tokens at the top level of the column list.
    separators: Vec<usize>,
    close_paren: usize,
}

/// Splits a stored `CREATE TABLE` statement into token spans.
#[allow(clippy::too_many_lines)]
fn parse_table_sql(sql: &str) -> Result<TableSql> {
    let tokens = tokens(sql)?;
    let mut index = 0;
    while index < tokens.len() && !matches!(tokens[index].kind, TokenKind::Keyword(Keyword::Create))
    {
        index += 1;
    }
    // CREATE [TEMP] TABLE
    index += 1;
    if matches!(
        tokens.get(index).map(|t| &t.kind),
        Some(TokenKind::Keyword(Keyword::Temp | Keyword::Temporary))
    ) {
        index += 1;
    }
    while index < tokens.len() && !matches!(tokens[index].kind, TokenKind::Keyword(Keyword::Table))
    {
        index += 1;
    }
    index += 1;
    // Skip IF NOT EXISTS.
    while index < tokens.len() && !matches!(tokens[index].kind, TokenKind::Punct(Punct::LParen)) {
        index += 1;
    }
    if index >= tokens.len() {
        return Err(Error::InvalidDatabase("CREATE TABLE without a column list"));
    }
    let open = index;
    let mut depth = 0usize;
    let mut close = None;
    for (position, token) in tokens.iter().enumerate().skip(open) {
        match token.kind {
            TokenKind::Punct(Punct::LParen) => depth += 1,
            TokenKind::Punct(Punct::RParen) => {
                depth -= 1;
                if depth == 0 {
                    close = Some(position);
                    break;
                }
            }
            _ => {}
        }
    }
    let close_paren = close.ok_or(Error::InvalidDatabase("unterminated CREATE TABLE"))?;
    let table_name = (0..open)
        .rev()
        .find(|&position| token_name(&tokens[position]).is_some())
        .ok_or(Error::InvalidDatabase("CREATE TABLE without a name"))?;

    let mut separators = Vec::new();
    depth = 0;
    for (position, token) in tokens.iter().enumerate().take(close_paren).skip(open + 1) {
        match token.kind {
            TokenKind::Punct(Punct::LParen) => depth += 1,
            TokenKind::Punct(Punct::RParen) => depth -= 1,
            TokenKind::Punct(Punct::Comma) if depth == 0 => separators.push(position),
            _ => {}
        }
    }

    let mut bounds = Vec::with_capacity(separators.len() + 2);
    bounds.push(open + 1);
    bounds.extend(separators.iter().map(|position| position + 1));
    bounds.push(close_paren);
    let mut segments = Vec::new();
    for pair in bounds.windows(2) {
        let (first, last) = (pair[0], pair[1]);
        if first >= last {
            continue;
        }
        let mut start = first;
        let mut constraint = false;
        if matches!(tokens[start].kind, TokenKind::Keyword(Keyword::Constraint)) {
            start += 1;
            if start < last {
                start += 1;
            }
            constraint = true;
        }
        if start < last
            && matches!(
                tokens[start].kind,
                TokenKind::Keyword(
                    Keyword::Primary | Keyword::Unique | Keyword::Check | Keyword::Foreign
                )
            )
        {
            constraint = true;
        }
        let name_token = if constraint { None } else { Some(first) };
        let unique = !constraint
            && tokens[first..last]
                .iter()
                .any(|token| matches!(token.kind, TokenKind::Keyword(Keyword::Unique)));
        segments.push(Segment {
            first,
            last,
            name_start: name_token.map(|position| tokens[position].start),
            name: name_token.and_then(|position| token_name(&tokens[position]).map(str::to_owned)),
            constraint,
            unique,
        });
    }

    Ok(TableSql {
        table_name,
        segments,
        separators,
        close_paren,
    })
}

/// Position where SQLite's `addColOffset` points: the comma before the first
/// table constraint, or the closing parenthesis when there is none.
fn add_offset(parts: &TableSql) -> usize {
    if let Some(index) = parts.segments.iter().position(|segment| segment.constraint)
        && index > 0
    {
        return parts.separators[index - 1];
    }
    parts.close_paren
}

/// Inserts a column definition before any table constraints.
pub(super) fn add_column(sql: &str, definition: &str) -> Result<String> {
    let tokens = tokens(sql)?;
    let parts = parse_table_sql(sql)?;
    let offset = add_offset(&parts);
    let offset = tokens[offset].start;
    let definition = definition.trim_end();
    let mut out = String::with_capacity(sql.len() + definition.len() + 2);
    out.push_str(&sql[..offset]);
    out.push_str(", ");
    out.push_str(definition);
    out.push_str(&sql[offset..]);
    Ok(out)
}

/// Whether a column's own definition carries a `UNIQUE` constraint.
pub(super) fn column_has_unique(sql: &str, column: &str) -> Result<bool> {
    let parts = parse_table_sql(sql)?;
    Ok(parts.segments.iter().any(|segment| {
        segment.unique
            && segment
                .name
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case(column))
    }))
}

/// Removes one column's definition from a stored `CREATE TABLE`.
pub(super) fn drop_column(sql: &str, column: &str) -> Result<String> {
    let tokens = tokens(sql)?;
    let parts = parse_table_sql(sql)?;
    let columns: Vec<usize> = parts
        .segments
        .iter()
        .enumerate()
        .filter(|(_, segment)| !segment.constraint)
        .map(|(index, _)| index)
        .collect();
    let position = columns
        .iter()
        .position(|&segment| {
            parts.segments[segment]
                .name
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case(column))
        })
        .ok_or_else(|| Error::NoSuchColumn(column.to_owned()))?;
    let segment = columns[position];
    let (start, end) = if position + 1 < columns.len() {
        (
            parts.segments[segment].name_start.unwrap_or(0),
            parts.segments[columns[position + 1]]
                .name_start
                .unwrap_or(0),
        )
    } else {
        let comma = parts.separators[position - 1];
        (tokens[comma].start, tokens[add_offset(&parts)].start)
    };
    let mut out = String::with_capacity(sql.len());
    out.push_str(&sql[..start]);
    out.push_str(&sql[end..]);
    Ok(out)
}

/// Renames the table named by a stored `CREATE TABLE` statement, including
/// self-references in foreign keys.
pub(super) fn rename_table_in_table(sql: &str, new: &str) -> Result<String> {
    let tokens = tokens(sql)?;
    let parts = parse_table_sql(sql)?;
    let table = &tokens[parts.table_name];
    let Some(old) = token_name(table).map(str::to_owned) else {
        return Ok(sql.to_owned());
    };
    let mut edits = vec![(table.start, table.end, quote_ident(new))];
    edits.extend(reference_edits(&tokens, &old, new));
    Ok(apply_edits(sql, edits))
}

/// Renames the indexed table in a stored `CREATE INDEX` statement.
pub(super) fn rename_table_in_index(sql: &str, old: &str, new: &str) -> Result<String> {
    let tokens = tokens(sql)?;
    let Some(on) = tokens
        .iter()
        .position(|token| matches!(token.kind, TokenKind::Keyword(Keyword::On)))
    else {
        return Ok(sql.to_owned());
    };
    let target = (on + 1..tokens.len())
        .take_while(|&position| !matches!(tokens[position].kind, TokenKind::Punct(Punct::LParen)))
        .filter(|&position| name_matches(&tokens[position], old))
        .last();
    match target {
        Some(position) => Ok(replace_token(sql, &tokens, position, quote_ident(new))),
        None => Ok(sql.to_owned()),
    }
}

/// Edits that rename `REFERENCES old` targets to `new`.
fn reference_edits(tokens: &[Token], old: &str, new: &str) -> Vec<(usize, usize, String)> {
    let mut edits = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        if !matches!(token.kind, TokenKind::Keyword(Keyword::References)) {
            continue;
        }
        let target = (index + 1..tokens.len())
            .take_while(|&position| {
                !matches!(
                    tokens[position].kind,
                    TokenKind::Punct(Punct::LParen | Punct::Comma | Punct::RParen)
                )
            })
            .filter(|&position| name_matches(&tokens[position], old))
            .last();
        if let Some(position) = target {
            edits.push((
                tokens[position].start,
                tokens[position].end,
                quote_ident(new),
            ));
        }
    }
    edits
}

/// Renames `REFERENCES old` targets in another table's stored SQL.
pub(super) fn rename_table_references(sql: &str, old: &str, new: &str) -> Result<String> {
    let tokens = tokens(sql)?;
    Ok(apply_edits(sql, reference_edits(&tokens, old, new)))
}

/// Renames `old` in the column lists of `REFERENCES table(...)` clauses that
/// point at `table`, in another table's stored SQL.
pub(super) fn rename_column_in_references(
    sql: &str,
    table: &str,
    old: &str,
    new: &str,
    force_quote: bool,
) -> Result<String> {
    let tokens = tokens(sql)?;
    let mut edits = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        if !matches!(tokens[index].kind, TokenKind::Keyword(Keyword::References)) {
            index += 1;
            continue;
        }
        // Parse the referenced table name: `REFERENCES [schema.]table`.
        let mut cursor = index + 1;
        let Some(first) = tokens
            .get(cursor)
            .filter(|token| token_name(token).is_some())
        else {
            index += 1;
            continue;
        };
        let mut target = first;
        cursor += 1;
        if tokens
            .get(cursor)
            .is_some_and(|token| matches!(token.kind, TokenKind::Punct(Punct::Dot)))
            && let Some(next) = tokens.get(cursor + 1)
        {
            target = next;
            cursor += 2;
        }
        if !name_matches(target, table)
            || !tokens
                .get(cursor)
                .is_some_and(|token| matches!(token.kind, TokenKind::Punct(Punct::LParen)))
        {
            index = cursor;
            continue;
        }
        let open = cursor;
        let mut depth = 0usize;
        let mut close = None;
        for (position, token) in tokens.iter().enumerate().skip(open) {
            match token.kind {
                TokenKind::Punct(Punct::LParen) => depth += 1,
                TokenKind::Punct(Punct::RParen) => {
                    depth -= 1;
                    if depth == 0 {
                        close = Some(position);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(close) = close else {
            break;
        };
        for token in &tokens[open + 1..close] {
            if name_matches(token, old) {
                edits.push((
                    token.start,
                    token.end,
                    replacement_for(sql, token, new, force_quote),
                ));
            }
        }
        index = close + 1;
    }
    Ok(apply_edits(sql, edits))
}

/// Removes `IF NOT EXISTS` from a `CREATE` statement.
///
/// SQLite stores the statement without it in `sqlite_schema`, so `.schema`
/// and `SELECT sql` round-trip as if it was never written.
pub(super) fn strip_if_not_exists(sql: &str) -> String {
    let Ok(tokens) = tokens(sql) else {
        return sql.to_owned();
    };
    for window in tokens.windows(3) {
        if matches!(window[0].kind, TokenKind::Keyword(Keyword::If))
            && matches!(window[1].kind, TokenKind::Keyword(Keyword::Not))
            && matches!(window[2].kind, TokenKind::Keyword(Keyword::Exists))
        {
            let mut end = window[2].end;
            while end < sql.len() && sql.as_bytes()[end].is_ascii_whitespace() {
                end += 1;
            }
            return apply_edits(sql, vec![(window[0].start, end, String::new())]);
        }
    }
    sql.to_owned()
}

/// Token range of an object's explicit column list, `name ( ... )`.
fn object_column_list(tokens: &[Token], object: Option<usize>) -> Option<(usize, usize)> {
    let object = object?;
    if !matches!(
        tokens.get(object + 1).map(|token| &token.kind),
        Some(TokenKind::Punct(Punct::LParen))
    ) {
        return None;
    }
    let open = object + 1;
    let mut depth = 0usize;
    for (position, token) in tokens.iter().enumerate().skip(open) {
        match token.kind {
            TokenKind::Punct(Punct::LParen) => depth += 1,
            TokenKind::Punct(Punct::RParen) => {
                depth -= 1;
                if depth == 0 {
                    return Some((open, position));
                }
            }
            _ => {}
        }
    }
    None
}

/// CTE names declared by `WITH` clauses anywhere in the statement stream.
fn cte_names(tokens: &[Token]) -> Vec<String> {
    let mut names = Vec::new();
    let mut index = 0;
    while let Some(token) = tokens.get(index) {
        if !matches!(token.kind, TokenKind::Keyword(Keyword::With)) {
            index += 1;
            continue;
        }
        index += 1;
        if matches!(tokens[index].kind, TokenKind::Keyword(Keyword::Recursive)) {
            index += 1;
        }
        while let Some(name) = tokens.get(index).and_then(token_name) {
            names.push(name.to_owned());
            index += 1;
            // Optional column list.
            if matches!(
                tokens.get(index).map(|token| &token.kind),
                Some(TokenKind::Punct(Punct::LParen))
            ) {
                let mut depth = 0usize;
                while index < tokens.len() {
                    match tokens[index].kind {
                        TokenKind::Punct(Punct::LParen) => depth += 1,
                        TokenKind::Punct(Punct::RParen) => {
                            depth -= 1;
                            if depth == 0 {
                                index += 1;
                                break;
                            }
                        }
                        _ => {}
                    }
                    index += 1;
                }
            }
            if !matches!(
                tokens.get(index).map(|token| &token.kind),
                Some(TokenKind::Keyword(Keyword::As))
            ) {
                break;
            }
            index += 1;
            if !matches!(
                tokens.get(index).map(|token| &token.kind),
                Some(TokenKind::Punct(Punct::LParen))
            ) {
                break;
            }
            let mut depth = 0usize;
            while index < tokens.len() {
                match tokens[index].kind {
                    TokenKind::Punct(Punct::LParen) => depth += 1,
                    TokenKind::Punct(Punct::RParen) => {
                        depth -= 1;
                        if depth == 0 {
                            index += 1;
                            break;
                        }
                    }
                    _ => {}
                }
                index += 1;
            }
            if matches!(
                tokens.get(index).map(|token| &token.kind),
                Some(TokenKind::Punct(Punct::Comma))
            ) {
                index += 1;
                continue;
            }
            break;
        }
    }
    names
}

/// Token ranges `(open, close)` of CTE column-name lists in `WITH` clauses.
fn cte_column_list_ranges(tokens: &[Token]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut index = 0;
    while let Some(token) = tokens.get(index) {
        if !matches!(token.kind, TokenKind::Keyword(Keyword::With)) {
            index += 1;
            continue;
        }
        index += 1;
        if matches!(
            tokens.get(index).map(|t| &t.kind),
            Some(TokenKind::Keyword(Keyword::Recursive))
        ) {
            index += 1;
        }
        while tokens.get(index).and_then(token_name).is_some() {
            index += 1; // CTE name
            if matches!(
                tokens.get(index).map(|t| &t.kind),
                Some(TokenKind::Punct(Punct::LParen))
            ) {
                let open = index;
                let mut depth = 0usize;
                while index < tokens.len() {
                    match tokens[index].kind {
                        TokenKind::Punct(Punct::LParen) => depth += 1,
                        TokenKind::Punct(Punct::RParen) => {
                            depth -= 1;
                            if depth == 0 {
                                ranges.push((open, index));
                                index += 1;
                                break;
                            }
                        }
                        _ => {}
                    }
                    index += 1;
                }
            }
            if !matches!(
                tokens.get(index).map(|t| &t.kind),
                Some(TokenKind::Keyword(Keyword::As))
            ) {
                break;
            }
            index += 1; // AS
            if !matches!(
                tokens.get(index).map(|t| &t.kind),
                Some(TokenKind::Punct(Punct::LParen))
            ) {
                break;
            }
            let mut depth = 0usize;
            while index < tokens.len() {
                match tokens[index].kind {
                    TokenKind::Punct(Punct::LParen) => depth += 1,
                    TokenKind::Punct(Punct::RParen) => {
                        depth -= 1;
                        if depth == 0 {
                            index += 1;
                            break;
                        }
                    }
                    _ => {}
                }
                index += 1;
            }
            if matches!(
                tokens.get(index).map(|t| &t.kind),
                Some(TokenKind::Punct(Punct::Comma))
            ) {
                index += 1;
                continue;
            }
            break;
        }
    }
    ranges
}

/// Token ranges `(open, close)` of CTE bodies `AS ( ... )` in `WITH` clauses.
fn cte_body_ranges(tokens: &[Token]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut index = 0;
    while let Some(token) = tokens.get(index) {
        if !matches!(token.kind, TokenKind::Keyword(Keyword::With)) {
            index += 1;
            continue;
        }
        index += 1;
        if matches!(
            tokens.get(index).map(|t| &t.kind),
            Some(TokenKind::Keyword(Keyword::Recursive))
        ) {
            index += 1;
        }
        while tokens.get(index).and_then(token_name).is_some() {
            index += 1; // name
            if matches!(
                tokens.get(index).map(|t| &t.kind),
                Some(TokenKind::Punct(Punct::LParen))
            ) {
                let mut depth = 0usize;
                while index < tokens.len() {
                    match tokens[index].kind {
                        TokenKind::Punct(Punct::LParen) => depth += 1,
                        TokenKind::Punct(Punct::RParen) => {
                            depth -= 1;
                            if depth == 0 {
                                index += 1;
                                break;
                            }
                        }
                        _ => {}
                    }
                    index += 1;
                }
            }
            if !matches!(
                tokens.get(index).map(|t| &t.kind),
                Some(TokenKind::Keyword(Keyword::As))
            ) {
                break;
            }
            index += 1; // AS
            if !matches!(
                tokens.get(index).map(|t| &t.kind),
                Some(TokenKind::Punct(Punct::LParen))
            ) {
                break;
            }
            let open = index;
            let mut depth = 0usize;
            while index < tokens.len() {
                match tokens[index].kind {
                    TokenKind::Punct(Punct::LParen) => depth += 1,
                    TokenKind::Punct(Punct::RParen) => {
                        depth -= 1;
                        if depth == 0 {
                            ranges.push((open, index));
                            index += 1;
                            break;
                        }
                    }
                    _ => {}
                }
                index += 1;
            }
            if matches!(
                tokens.get(index).map(|t| &t.kind),
                Some(TokenKind::Punct(Punct::Comma))
            ) {
                index += 1;
                continue;
            }
            break;
        }
    }
    ranges
}

/// Marks the tokens that name a table (not a column, alias, index or CTE) in
/// a view or trigger definition.
fn table_reference_tokens(tokens: &[Token]) -> Vec<bool> {
    let ctes = cte_names(tokens);
    let mut marked = vec![false; tokens.len()];
    let mut expect_table = false;
    let mut in_from = false;
    let mut seen_from = false;
    let mut seen_on = false;
    let mut seen_begin = false;
    for (index, token) in tokens.iter().enumerate() {
        match token.kind {
            TokenKind::Keyword(Keyword::From) => {
                in_from = true;
                seen_from = true;
                expect_table = true;
                continue;
            }
            TokenKind::Keyword(Keyword::Join | Keyword::Update | Keyword::Into) => {
                expect_table = true;
                continue;
            }
            TokenKind::Keyword(Keyword::On) if !seen_on && !seen_from && !seen_begin => {
                seen_on = true;
                expect_table = true;
                continue;
            }
            TokenKind::Keyword(
                Keyword::Where
                | Keyword::Group
                | Keyword::Having
                | Keyword::Order
                | Keyword::Limit
                | Keyword::Union
                | Keyword::Intersect
                | Keyword::Except
                | Keyword::Set
                | Keyword::Values,
            ) => in_from = false,
            TokenKind::Keyword(Keyword::Begin) => seen_begin = true,
            TokenKind::Punct(Punct::Comma) if in_from => {
                expect_table = true;
                continue;
            }
            _ => {}
        }
        let next_is_dot = matches!(
            tokens.get(index + 1).map(|token| &token.kind),
            Some(TokenKind::Punct(Punct::Dot))
        );
        let previous_is_dot =
            index > 0 && matches!(tokens[index - 1].kind, TokenKind::Punct(Punct::Dot));
        if let Some(name) = token_name(token) {
            if expect_table {
                if next_is_dot {
                    // A schema qualifier: the table name follows the dot.
                } else {
                    if previous_is_dot || !ctes.iter().any(|cte| cte.eq_ignore_ascii_case(name)) {
                        marked[index] = true;
                    }
                    expect_table = false;
                }
            } else if next_is_dot {
                // A qualifier in an expression: rename it with its table.
                marked[index] = true;
            }
        } else if expect_table
            && !matches!(token.kind, TokenKind::Punct(Punct::Dot | Punct::LParen))
        {
            // A keyword in table position (`ON CONFLICT`, `FROM (SELECT ...)`).
            expect_table = false;
        }
    }
    marked
}

/// Renames only the `ON table` target of a trigger, leaving its body alone.
///
/// `PRAGMA legacy_alter_table=ON` keeps the old behaviour where `ALTER TABLE
/// ... RENAME TO` did not rewrite references inside trigger bodies or views.
pub(super) fn rename_table_in_trigger_on(
    sql: &str,
    old: &str,
    new: &str,
    object_name: &str,
) -> Result<String> {
    let tokens = tokens(sql)?;
    let object = object_name_token(&tokens, object_name);
    let Some(on) = tokens
        .iter()
        .position(|token| matches!(token.kind, TokenKind::Keyword(Keyword::On)))
    else {
        return Ok(sql.to_owned());
    };
    let target = (on + 1..tokens.len())
        .take_while(|&position| {
            !matches!(tokens[position].kind, TokenKind::Keyword(Keyword::Begin))
        })
        .filter(|&position| Some(position) != object && name_matches(&tokens[position], old))
        .last();
    match target {
        Some(position) => Ok(replace_token(sql, &tokens, position, quote_ident(new))),
        None => Ok(sql.to_owned()),
    }
}

/// Renames table references in a view or trigger definition.
pub(super) fn rename_table_in_view_trigger(
    sql: &str,
    old: &str,
    new: &str,
    object_name: &str,
) -> Result<String> {
    let tokens = tokens(sql)?;
    let object = object_name_token(&tokens, object_name);
    let object_columns = object_column_list(&tokens, object);
    let table_refs = table_reference_tokens(&tokens);
    let aliases = alias_names(&tokens);
    let column_lists = insert_column_lists(&tokens);
    let update_of = update_of_columns(&tokens);
    let edits = tokens
        .iter()
        .enumerate()
        .filter(|(index, token)| table_refs[*index] && name_matches(token, old))
        .filter(|(index, _)| Some(*index) != object)
        .filter(|(index, _)| {
            !object_columns.is_some_and(|(open, close)| *index > open && *index < close)
        })
        .filter(|(index, _)| !is_alias_token(&tokens, *index))
        .filter(|(index, _)| !is_alias_qualifier(&tokens, *index, &aliases))
        .filter(|(index, _)| !is_pseudo_column(&tokens, *index))
        .filter(|(index, _)| !update_of.contains(index))
        .filter(|(index, _)| {
            !column_lists
                .iter()
                .any(|&(open, close, _)| *index > open && *index < close)
        })
        .map(|(_, token)| (token.start, token.end, quote_ident(new)))
        .collect();
    Ok(apply_edits(sql, edits))
}

/// Whether a token starts a column or table constraint.
fn constraint_start(token: &Token) -> bool {
    matches!(
        token.kind,
        TokenKind::Keyword(
            Keyword::Constraint
                | Keyword::Primary
                | Keyword::Not
                | Keyword::Null
                | Keyword::Unique
                | Keyword::Check
                | Keyword::Default
                | Keyword::Collate
                | Keyword::References
                | Keyword::Generated
                | Keyword::As
        )
    )
}

/// Marks tokens in a stored `CREATE TABLE` that are not column references:
/// type names, `DEFAULT` expressions, collation names, referenced table names
/// and constraint names.
fn column_rename_skips(tokens: &[Token], parts: &TableSql) -> Vec<bool> {
    let mut skip = vec![false; tokens.len()];
    let table_name = token_name(&tokens[parts.table_name]);
    for segment in &parts.segments {
        let (first, last) = (segment.first, segment.last);
        let mut index = first;
        if segment.constraint {
            if matches!(tokens[first].kind, TokenKind::Keyword(Keyword::Constraint)) {
                if first + 1 < last {
                    skip[first + 1] = true;
                }
                index = first + 2;
            }
        } else {
            // The column name is at `first`; what follows is its type name.
            index = first + 1;
            while index < last && !constraint_start(&tokens[index]) {
                skip[index] = true;
                index += 1;
            }
        }
        while index < last {
            let token = &tokens[index];
            if matches!(token.kind, TokenKind::Keyword(Keyword::Default)) {
                let mut end = index + 1;
                let mut depth = 0usize;
                while end < last {
                    match tokens[end].kind {
                        TokenKind::Punct(Punct::LParen) => depth += 1,
                        TokenKind::Punct(Punct::RParen) => {
                            if depth == 0 {
                                break;
                            }
                            depth -= 1;
                        }
                        _ => {}
                    }
                    if depth == 0 && end > index + 1 && constraint_start(&tokens[end]) {
                        break;
                    }
                    end += 1;
                }
                skip[index..end].fill(true);
                index = end;
                continue;
            }
            if matches!(token.kind, TokenKind::Keyword(Keyword::Collate)) {
                skip[index] = true;
                if index + 1 < last {
                    skip[index + 1] = true;
                }
                index += 2;
                continue;
            }
            if matches!(token.kind, TokenKind::Keyword(Keyword::References)) {
                // The referenced table keeps its name. Its column list names a
                // column of the referenced table, so rename it only for a
                // self-reference (SQLite preserves other tables' column names).
                skip[index] = true;
                let mut end = index + 1;
                let mut target = None;
                while end < last && !matches!(tokens[end].kind, TokenKind::Punct(Punct::LParen)) {
                    if token_name(&tokens[end]).is_some() {
                        target = token_name(&tokens[end]);
                    }
                    skip[end] = true;
                    end += 1;
                }
                let self_reference = match (target, table_name) {
                    (Some(target), Some(table_name)) => target.eq_ignore_ascii_case(table_name),
                    _ => false,
                };
                if !self_reference
                    && end < last
                    && matches!(tokens[end].kind, TokenKind::Punct(Punct::LParen))
                {
                    let mut depth = 0usize;
                    while end < last {
                        match tokens[end].kind {
                            TokenKind::Punct(Punct::LParen) => depth += 1,
                            TokenKind::Punct(Punct::RParen) => {
                                depth -= 1;
                                skip[end] = true;
                                end += 1;
                                if depth == 0 {
                                    break;
                                }
                                continue;
                            }
                            _ => {}
                        }
                        skip[end] = true;
                        end += 1;
                    }
                }
                index = end;
                continue;
            }
            index += 1;
        }
    }
    skip
}

/// Renames a column token and its references in a stored `CREATE TABLE`.
pub(super) fn rename_column_in_table(
    sql: &str,
    old: &str,
    new: &str,
    force_quote: bool,
) -> Result<String> {
    let tokens = tokens(sql)?;
    let parts = parse_table_sql(sql)?;
    let table_name_start = tokens[parts.table_name].start;
    let skip = column_rename_skips(&tokens, &parts);
    let edits = tokens
        .iter()
        .enumerate()
        .filter(|(_, token)| name_matches(token, old))
        .filter(|(_, token)| token.start != table_name_start)
        .filter(|(index, _)| !skip[*index])
        .map(|(_, token)| {
            (
                token.start,
                token.end,
                replacement_for(sql, token, new, force_quote),
            )
        })
        .collect();
    Ok(apply_edits(sql, edits))
}

/// Renames column references in a stored `CREATE INDEX`.
pub(super) fn rename_column_in_index(
    sql: &str,
    old: &str,
    new: &str,
    force_quote: bool,
) -> Result<String> {
    let tokens = tokens(sql)?;
    let object = tokens
        .iter()
        .position(|token| matches!(token.kind, TokenKind::Keyword(Keyword::Index)))
        .and_then(|index| declared_name(&tokens, index))
        .map(|index| tokens[index].start);
    let on_table = tokens
        .iter()
        .position(|token| matches!(token.kind, TokenKind::Keyword(Keyword::On)))
        .and_then(|on| {
            (on + 1..tokens.len())
                .take_while(|&position| {
                    !matches!(tokens[position].kind, TokenKind::Punct(Punct::LParen))
                })
                .last()
        })
        .map(|position| tokens[position].start);
    let edits = tokens
        .iter()
        .filter(|token| name_matches(token, old))
        .filter(|token| Some(token.start) != object && Some(token.start) != on_table)
        .map(|token| {
            (
                token.start,
                token.end,
                replacement_for(sql, token, new, force_quote),
            )
        })
        .collect();
    Ok(apply_edits(sql, edits))
}

/// Bounds of the trigger statement or view query containing `index`.
fn statement_bounds(tokens: &[Token], index: usize) -> (usize, usize) {
    let mut start = 0;
    for position in (0..index).rev() {
        match tokens[position].kind {
            TokenKind::Punct(Punct::Semicolon) | TokenKind::Keyword(Keyword::Begin) => {
                start = position + 1;
                break;
            }
            _ => {}
        }
    }
    let mut end = tokens.len();
    for (position, token) in tokens.iter().enumerate().skip(index) {
        match token.kind {
            TokenKind::Punct(Punct::Semicolon) | TokenKind::Keyword(Keyword::End) => {
                end = position;
                break;
            }
            _ => {}
        }
    }
    (start, end)
}

/// Whether `table` is a relation in scope for the statement containing the
/// token at `index`: a FROM/JOIN item, or an UPDATE target.
fn statement_scope_contains(tokens: &[Token], index: usize, table: &str) -> bool {
    let (start, end) = statement_bounds(tokens, index);
    let cte_bodies = cte_body_ranges(tokens);
    let mut in_from = false;
    let mut expect_table = false;
    let mut position = start;
    while position < end {
        // Skip CTE bodies that do not contain the target index: their FROM
        // clauses do not put the table in scope for `index`.
        if let Some((_, close)) = cte_bodies
            .iter()
            .find(|(open, close)| *open <= position && position < *close && !(*open <= index && index < *close))
        {
            position = *close + 1;
            in_from = false;
            expect_table = false;
            continue;
        }
        let token = &tokens[position];
        match token.kind {
            TokenKind::Keyword(Keyword::Select) => {
                in_from = false;
                expect_table = false;
            }
            TokenKind::Keyword(Keyword::From | Keyword::Join) => {
                in_from = true;
                expect_table = true;
            }
            TokenKind::Keyword(Keyword::Update) => expect_table = true,
            TokenKind::Keyword(
                Keyword::Where
                | Keyword::Group
                | Keyword::Having
                | Keyword::Order
                | Keyword::Limit
                | Keyword::Union
                | Keyword::Intersect
                | Keyword::Except
                | Keyword::Set
                | Keyword::Values
                | Keyword::On,
            ) => in_from = false,
            TokenKind::Punct(Punct::Comma) if in_from => expect_table = true,
            _ if expect_table => {
                if let Some(name) = token_name(token) {
                    let schema_qualified = tokens
                        .get(position + 1)
                        .is_some_and(|next| matches!(next.kind, TokenKind::Punct(Punct::Dot)));
                    if schema_qualified {
                        position += 1;
                        continue;
                    }
                    if name.eq_ignore_ascii_case(table) {
                        return true;
                    }
                    expect_table = false;
                }
            }
            _ => {}
        }
        position += 1;
    }
    false
}

/// Renames column references in a view or trigger definition.
///
/// `table` and `columns` describe the table whose column is being renamed:
/// they decide whether an identifier is a column of that table (so it should
/// change) or a same-named column of another relation (so it should not).
#[allow(clippy::too_many_arguments)]
pub(super) fn rename_column_in_view_trigger(
    sql: &str,
    table: &str,
    columns: &[String],
    old: &str,
    new: &str,
    force_quote: bool,
    object_name: &str,
    table_aliases: &[String],
) -> Result<String> {
    let tokens = tokens(sql)?;
    let object = object_name_token(&tokens, object_name);
    let object_columns = object_column_list(&tokens, object);
    let aliases = alias_names(&tokens);
    let column_lists = insert_column_lists(&tokens);
    let update_of = update_of_columns(&tokens);
    let cte_cols = cte_column_list_ranges(&tokens);
    let trigger_on = parser::parse_trigger_def(sql)
        .ok()
        .map(|trigger| trigger.table);
    let is_renamed_column = columns
        .iter()
        .any(|column| column.eq_ignore_ascii_case(old));
    let edits = tokens
        .iter()
        .enumerate()
        .filter(|(index, token)| name_matches(token, old) && Some(*index) != object)
        .filter(|(index, _)| {
            !object_columns.is_some_and(|(open, close)| *index > open && *index < close)
        })
        .filter(|(index, _)| !cte_cols.iter().any(|(open, close)| *index > *open && *index < *close))
        .filter(|(index, _)| !is_alias_token(&tokens, *index))
        .filter(|(index, _)| {
            if let Some(qualifier) = qualifier(&tokens, *index) {
                if ["new", "old", "excluded"]
                    .iter()
                    .any(|pseudo| qualifier.eq_ignore_ascii_case(pseudo))
                {
                    // NEW/OLD are columns of the trigger's own table.
                    return trigger_on
                        .as_deref()
                        .is_some_and(|on| on.eq_ignore_ascii_case(table));
                }
                // A FROM alias shadows the table with the same name, unless
                // the alias is another name for the table being renamed.
                if table_aliases
                    .iter()
                    .any(|alias| alias.eq_ignore_ascii_case(qualifier))
                {
                    return true;
                }
                if is_alias_qualifier(&tokens, *index - 2, &aliases) {
                    return qualifier.eq_ignore_ascii_case(table);
                }
                return qualifier.eq_ignore_ascii_case(table);
            }
            if let Some(entry) = column_lists
                .iter()
                .find(|entry| *index > entry.0 && *index < entry.1)
            {
                return is_renamed_column
                    && entry
                        .2
                        .as_deref()
                        .is_some_and(|target| target.eq_ignore_ascii_case(table));
            }
            if update_of.contains(index) {
                return trigger_on
                    .as_deref()
                    .is_some_and(|on| on.eq_ignore_ascii_case(table));
            }
            // Unqualified references: rename when the table is in scope for
            // the enclosing statement.
            statement_scope_contains(&tokens, *index, table)
        })
        .map(|(_, token)| {
            (
                token.start,
                token.end,
                replacement_for(sql, token, new, force_quote),
            )
        })
        .collect();
    Ok(apply_edits(sql, edits))
}

fn in_scope(scope: &[String], name: &str) -> bool {
    scope
        .iter()
        .any(|relation| relation.eq_ignore_ascii_case(name))
}

fn check_column(table: Option<&str>, name: &str, scope: &[String], trigger: &str) -> Result<()> {
    let Some(table) = table else {
        return Ok(());
    };
    if ["new", "old", "excluded"]
        .iter()
        .any(|pseudo| table.eq_ignore_ascii_case(pseudo))
    {
        return Ok(());
    }
    if in_scope(scope, table) {
        return Ok(());
    }
    Err(Error::Message(format!(
        "error in trigger {trigger}: no such column: {table}.{name}"
    )))
}

#[allow(clippy::too_many_lines)]
fn validate_expr(expr: &Expr, scope: &[String], trigger: &str) -> Result<()> {
    match expr {
        Expr::Literal(_) | Expr::Parameter(_) | Expr::TriggerValue { .. } => Ok(()),
        Expr::Column { table, name } => check_column(table.as_deref(), name, scope, trigger),
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => validate_expr(expr, scope, trigger),
        Expr::Binary { left, right, .. } => {
            validate_expr(left, scope, trigger)?;
            validate_expr(right, scope, trigger)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            validate_expr(expr, scope, trigger)?;
            validate_expr(low, scope, trigger)?;
            validate_expr(high, scope, trigger)
        }
        Expr::InList { expr, list, .. } => {
            validate_expr(expr, scope, trigger)?;
            for item in list {
                validate_expr(item, scope, trigger)?;
            }
            Ok(())
        }
        Expr::Function { args, .. } => {
            for arg in args {
                validate_expr(arg, scope, trigger)?;
            }
            Ok(())
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            validate_expr(expr, scope, trigger)?;
            validate_expr(pattern, scope, trigger)?;
            if let Some(escape) = escape {
                validate_expr(escape, scope, trigger)?;
            }
            Ok(())
        }
        Expr::Subquery(query) => validate_query(query, scope, trigger),
        Expr::Exists { subquery, .. } => validate_query(subquery, scope, trigger),
        Expr::InSubquery { expr, subquery, .. } => {
            validate_expr(expr, scope, trigger)?;
            validate_query(subquery, scope, trigger)
        }
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            validate_expr(expr, scope, trigger)?;
            for arg in function_args.iter().flatten() {
                validate_expr(arg, scope, trigger)?;
            }
            Ok(())
        }
        Expr::Filter { function, filter } => {
            validate_expr(function, scope, trigger)?;
            validate_expr(filter, scope, trigger)
        }
        Expr::Row(items) => {
            for item in items {
                validate_expr(item, scope, trigger)?;
            }
            Ok(())
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            if let Some(base) = base {
                validate_expr(base, scope, trigger)?;
            }
            for (when, then) in whens {
                validate_expr(when, scope, trigger)?;
                validate_expr(then, scope, trigger)?;
            }
            if let Some(else_expr) = else_expr {
                validate_expr(else_expr, scope, trigger)?;
            }
            Ok(())
        }
        Expr::Raise { message, .. } => {
            if let Some(message) = message {
                validate_expr(message, scope, trigger)?;
            }
            Ok(())
        }
        Expr::Window {
            function,
            filter,
            window,
        } => {
            validate_expr(function, scope, trigger)?;
            if let Some(filter) = filter {
                validate_expr(filter, scope, trigger)?;
            }
            for expr in &window.partition_by {
                validate_expr(expr, scope, trigger)?;
            }
            for term in &window.order_by {
                validate_expr(&term.expr, scope, trigger)?;
            }
            Ok(())
        }
    }
}

fn validate_select(select: &Select, scope: &[String], trigger: &str) -> Result<()> {
    if let Some(with) = &select.with {
        for cte in &with.ctes {
            validate_query(&cte.body, scope, trigger)?;
        }
    }
    let mut local = scope.to_vec();
    for table in &select.from {
        let name = table.display_name();
        if !name.is_empty() {
            local.push(name.to_owned());
        }
    }
    for item in &select.items {
        if let crate::sql::ast::SelectItem::Expr { expr, .. } = item {
            validate_expr(expr, &local, trigger)?;
        }
    }
    for table in &select.from {
        if let Some(on) = &table.on {
            validate_expr(on, &local, trigger)?;
        }
        if let TableSource::Subquery(subquery) = &table.source {
            validate_query(subquery, scope, trigger)?;
        }
    }
    if let Some(filter) = &select.filter {
        validate_expr(filter, &local, trigger)?;
    }
    for group in &select.group_by {
        validate_expr(group, &local, trigger)?;
    }
    if let Some(having) = &select.having {
        validate_expr(having, &local, trigger)?;
    }
    for def in &select.window_defs {
        for expr in &def.spec.partition_by {
            validate_expr(expr, &local, trigger)?;
        }
        for term in &def.spec.order_by {
            validate_expr(&term.expr, &local, trigger)?;
        }
    }
    for term in &select.order_by {
        validate_expr(&term.expr, &local, trigger)?;
    }
    if let Some(limit) = &select.limit {
        validate_expr(limit, &local, trigger)?;
    }
    if let Some(offset) = &select.offset {
        validate_expr(offset, &local, trigger)?;
    }
    Ok(())
}

fn validate_compound(compound: &Compound, scope: &[String], trigger: &str) -> Result<()> {
    if let Some(with) = &compound.with {
        for cte in &with.ctes {
            validate_query(&cte.body, scope, trigger)?;
        }
    }
    for part in &compound.parts {
        validate_select(part, scope, trigger)?;
    }
    for term in &compound.order_by {
        validate_expr(&term.expr, scope, trigger)?;
    }
    if let Some(limit) = &compound.limit {
        validate_expr(limit, scope, trigger)?;
    }
    if let Some(offset) = &compound.offset {
        validate_expr(offset, scope, trigger)?;
    }
    Ok(())
}

fn validate_query(query: &Query, scope: &[String], trigger: &str) -> Result<()> {
    match query {
        Query::Select(select) => validate_select(select, scope, trigger),
        Query::Compound(compound) => validate_compound(compound, scope, trigger),
    }
}

fn validate_statement(statement: &Statement, scope: &[String], trigger: &str) -> Result<()> {
    match statement {
        Statement::Select(select) => validate_select(select, scope, trigger),
        Statement::Compound(compound) => validate_compound(compound, scope, trigger),
        Statement::Insert(insert) => {
            match &insert.source {
                InsertSource::Values(rows) => {
                    for row in rows {
                        for expr in row {
                            validate_expr(expr, scope, trigger)?;
                        }
                    }
                }
                InsertSource::Select(query) => validate_query(query, scope, trigger)?,
                InsertSource::DefaultValues => {}
            }
            let mut local = scope.to_vec();
            local.push(insert.table.clone());
            for upsert in &insert.upserts {
                if let Some(target) = &upsert.target
                    && let Some(filter) = &target.filter
                {
                    validate_expr(filter, &local, trigger)?;
                }
                if let UpsertAction::DoUpdate {
                    assignments,
                    filter,
                } = &upsert.action
                {
                    for (_, expr) in assignments {
                        validate_expr(expr, &local, trigger)?;
                    }
                    if let Some(filter) = filter {
                        validate_expr(filter, &local, trigger)?;
                    }
                }
            }
            Ok(())
        }
        Statement::Update(update) => {
            let mut local = scope.to_vec();
            local.push(update.table.clone());
            for assignment in &update.assignments {
                validate_expr(&assignment.value, &local, trigger)?;
            }
            if let Some(filter) = &update.filter {
                validate_expr(filter, &local, trigger)?;
            }
            Ok(())
        }
        Statement::Delete(delete) => {
            let mut local = scope.to_vec();
            local.push(delete.table.clone());
            if let Some(filter) = &delete.filter {
                validate_expr(filter, &local, trigger)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Validates that table-qualified column references in a trigger body name a
/// relation that is actually in scope, matching SQLite's `no such column`
/// error during ALTER TABLE.
pub(super) fn validate_trigger_columns(sql: &str, trigger: &str) -> Result<()> {
    let Ok(parsed) = parser::parse_trigger_def(sql) else {
        return Ok(());
    };
    let forbidden = match parsed.event {
        crate::sql::ast::TriggerEvent::Insert => Some("old"),
        crate::sql::ast::TriggerEvent::Delete => Some("new"),
        crate::sql::ast::TriggerEvent::Update(_) => None,
    };
    if let Some(side) = forbidden {
        let tokens = tokens(sql)?;
        for window in tokens.windows(3) {
            if name_matches(&window[0], side)
                && matches!(window[1].kind, TokenKind::Punct(Punct::Dot))
                && let Some(name) = token_name(&window[2])
            {
                return Err(Error::Message(format!(
                    "error in trigger {trigger}: no such column: {side}.{name}"
                )));
            }
        }
    }
    let scope = Vec::new();
    if let Some(when) = &parsed.when {
        validate_expr(when, &scope, trigger)?;
    }
    for statement in &parsed.body {
        validate_statement(statement, &scope, trigger)?;
    }
    Ok(())
}

/// Tracks column references written in a view or trigger while a column is
/// probed for `ALTER TABLE ... DROP/RENAME COLUMN`.
struct ColumnProbe {
    /// Table whose column is being probed.
    table: String,
    /// Column name being probed.
    column: String,
    /// Table the trigger lives on, for `NEW`/`OLD` references.
    trigger_table: Option<String>,
    /// Written references (`a` or `alias.a`) that resolve to `table.column`.
    hits: Vec<String>,
    /// Aliases that resolve to `table`.
    aliases: Vec<String>,
}

impl ColumnProbe {
    fn new(table: &str, column: &str) -> Self {
        Self {
            table: table.to_owned(),
            column: column.to_owned(),
            trigger_table: None,
            hits: Vec::new(),
            aliases: Vec::new(),
        }
    }

    fn note_alias(&mut self, visible: &str, underlying: Option<&str>) {
        if underlying.is_some_and(|name| name.eq_ignore_ascii_case(&self.table))
            && !visible.eq_ignore_ascii_case(&self.table)
            && !self
                .aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(visible))
        {
            self.aliases.push(visible.to_owned());
        }
    }

    fn column(&mut self, table: Option<&str>, name: &str, scope: &[(String, Option<String>)]) {
        if !name.eq_ignore_ascii_case(&self.column) {
            return;
        }
        if let Some(qualifier) = table {
            if ["new", "old", "excluded"]
                .iter()
                .any(|pseudo| qualifier.eq_ignore_ascii_case(pseudo))
            {
                if self
                    .trigger_table
                    .as_deref()
                    .is_some_and(|on| on.eq_ignore_ascii_case(&self.table))
                {
                    self.hits.push(format!("{qualifier}.{name}"));
                }
                return;
            }
            if qualifier.eq_ignore_ascii_case(&self.table)
                || scope.iter().any(|(visible, underlying)| {
                    visible.eq_ignore_ascii_case(qualifier)
                        && underlying
                            .as_deref()
                            .is_some_and(|name| name.eq_ignore_ascii_case(&self.table))
                })
            {
                self.hits.push(format!("{qualifier}.{name}"));
            }
            return;
        }
        if scope.iter().any(|(_, underlying)| {
            underlying
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case(&self.table))
        }) {
            self.hits.push(name.to_owned());
        }
    }
}

fn probe_table_ref(
    table: &TableRef,
    scope: &mut Vec<(String, Option<String>)>,
    probe: &mut ColumnProbe,
) {
    let visible = match (&table.alias, &table.source) {
        (Some(alias), _) => alias.clone(),
        (None, TableSource::Table(name) | TableSource::CteRef(name)) => name.clone(),
        (None, TableSource::RecursiveCte(cte)) => cte.name.clone(),
        (
            None,
            TableSource::Subquery(_)
            | TableSource::Function { .. }
            | TableSource::Join(_)
            | TableSource::TableValuedFunction { .. },
        ) => return,
    };
    let underlying = match &table.source {
        TableSource::Table(name) => Some(name.clone()),
        _ => None,
    };
    probe.note_alias(&visible, underlying.as_deref());
    scope.push((visible, underlying));
}

fn probe_query(query: &Query, scope: &[(String, Option<String>)], probe: &mut ColumnProbe) {
    match query {
        Query::Select(select) => probe_select(select, scope, probe),
        Query::Compound(compound) => probe_compound(compound, scope, probe),
    }
}

fn probe_compound(
    compound: &Compound,
    scope: &[(String, Option<String>)],
    probe: &mut ColumnProbe,
) {
    let mut local = scope.to_vec();
    if let Some(with) = &compound.with {
        for cte in &with.ctes {
            probe_query(&cte.body, scope, probe);
            local.push((cte.name.clone(), None));
        }
    }
    for part in &compound.parts {
        probe_select(part, &local, probe);
    }
    for term in &compound.order_by {
        probe_expr(&term.expr, &local, probe);
    }
    if let Some(limit) = &compound.limit {
        probe_expr(limit, &local, probe);
    }
    if let Some(offset) = &compound.offset {
        probe_expr(offset, &local, probe);
    }
}

fn probe_select(select: &Select, scope: &[(String, Option<String>)], probe: &mut ColumnProbe) {
    let mut local = scope.to_vec();
    if let Some(with) = &select.with {
        for cte in &with.ctes {
            probe_query(&cte.body, scope, probe);
            local.push((cte.name.clone(), None));
        }
    }
    for table in &select.from {
        probe_table_ref(table, &mut local, probe);
    }
    for item in &select.items {
        if let crate::sql::ast::SelectItem::Expr { expr, .. } = item {
            probe_expr(expr, &local, probe);
        }
    }
    for table in &select.from {
        if let Some(on) = &table.on {
            probe_expr(on, &local, probe);
        }
        if let TableSource::Subquery(subquery) = &table.source {
            probe_query(subquery, scope, probe);
        }
        if let TableSource::RecursiveCte(cte) = &table.source {
            probe_query(&cte.initial, scope, probe);
            probe_query(&cte.term, scope, probe);
        }
    }
    if let Some(filter) = &select.filter {
        probe_expr(filter, &local, probe);
    }
    for group in &select.group_by {
        probe_expr(group, &local, probe);
    }
    if let Some(having) = &select.having {
        probe_expr(having, &local, probe);
    }
    for def in &select.window_defs {
        for expr in &def.spec.partition_by {
            probe_expr(expr, &local, probe);
        }
        for term in &def.spec.order_by {
            probe_expr(&term.expr, &local, probe);
        }
    }
    for term in &select.order_by {
        probe_expr(&term.expr, &local, probe);
    }
    if let Some(limit) = &select.limit {
        probe_expr(limit, &local, probe);
    }
    if let Some(offset) = &select.offset {
        probe_expr(offset, &local, probe);
    }
}

fn probe_statement(
    statement: &Statement,
    scope: &[(String, Option<String>)],
    probe: &mut ColumnProbe,
) {
    match statement {
        Statement::Select(select) => probe_select(select, scope, probe),
        Statement::Compound(compound) => probe_compound(compound, scope, probe),
        Statement::Insert(insert) => {
            match &insert.source {
                InsertSource::Values(rows) => {
                    for row in rows {
                        for expr in row {
                            probe_expr(expr, scope, probe);
                        }
                    }
                }
                InsertSource::Select(query) => probe_query(query, scope, probe),
                InsertSource::DefaultValues => {}
            }
            let mut local = scope.to_vec();
            local.push((insert.table.clone(), Some(insert.table.clone())));
            for upsert in &insert.upserts {
                if let Some(target) = &upsert.target
                    && let Some(filter) = &target.filter
                {
                    probe_expr(filter, &local, probe);
                }
                if let UpsertAction::DoUpdate {
                    assignments,
                    filter,
                } = &upsert.action
                {
                    for (_, expr) in assignments {
                        probe_expr(expr, &local, probe);
                    }
                    if let Some(filter) = filter {
                        probe_expr(filter, &local, probe);
                    }
                }
            }
        }
        Statement::Update(update) => {
            let mut local = scope.to_vec();
            local.push((update.table.clone(), Some(update.table.clone())));
            for assignment in &update.assignments {
                probe_expr(&assignment.value, &local, probe);
            }
            if let Some(filter) = &update.filter {
                probe_expr(filter, &local, probe);
            }
        }
        Statement::Delete(delete) => {
            let mut local = scope.to_vec();
            local.push((delete.table.clone(), Some(delete.table.clone())));
            if let Some(filter) = &delete.filter {
                probe_expr(filter, &local, probe);
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_lines)]
fn probe_expr(expr: &Expr, scope: &[(String, Option<String>)], probe: &mut ColumnProbe) {
    match expr {
        Expr::Literal(_) | Expr::Parameter(_) | Expr::TriggerValue { .. } => {}
        Expr::Column { table, name } => probe.column(table.as_deref(), name, scope),
        Expr::Filter { function, filter } => {
            probe_expr(function, scope, probe);
            probe_expr(filter, scope, probe);
        }
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            probe_expr(expr, scope, probe);
            if let Some(args) = function_args {
                for arg in args {
                    probe_expr(arg, scope, probe);
                }
            }
        }
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => probe_expr(expr, scope, probe),
        Expr::Binary { left, right, .. } => {
            probe_expr(left, scope, probe);
            probe_expr(right, scope, probe);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            probe_expr(expr, scope, probe);
            probe_expr(low, scope, probe);
            probe_expr(high, scope, probe);
        }
        Expr::InList { expr, list, .. } => {
            probe_expr(expr, scope, probe);
            for item in list {
                probe_expr(item, scope, probe);
            }
        }
        Expr::Function { args, .. } => {
            for arg in args {
                probe_expr(arg, scope, probe);
            }
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            probe_expr(expr, scope, probe);
            probe_expr(pattern, scope, probe);
            if let Some(escape) = escape {
                probe_expr(escape, scope, probe);
            }
        }
        Expr::Subquery(query) => probe_query(query, scope, probe),
        Expr::Exists { subquery, .. } => probe_query(subquery, scope, probe),
        Expr::InSubquery { expr, subquery, .. } => {
            probe_expr(expr, scope, probe);
            probe_query(subquery, scope, probe);
        }
        Expr::Row(items) => {
            for item in items {
                probe_expr(item, scope, probe);
            }
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            if let Some(base) = base {
                probe_expr(base, scope, probe);
            }
            for (when, then) in whens {
                probe_expr(when, scope, probe);
                probe_expr(then, scope, probe);
            }
            if let Some(else_expr) = else_expr {
                probe_expr(else_expr, scope, probe);
            }
        }
        Expr::Raise { message, .. } => {
            if let Some(message) = message {
                probe_expr(message, scope, probe);
            }
        }
        Expr::Window {
            function,
            filter,
            window,
        } => {
            probe_expr(function, scope, probe);
            if let Some(filter) = filter {
                probe_expr(filter, scope, probe);
            }
            for expr in &window.partition_by {
                probe_expr(expr, scope, probe);
            }
            for term in &window.order_by {
                probe_expr(&term.expr, scope, probe);
            }
        }
    }
}

/// Probes a view or trigger definition for references to `table.column`.
///
/// Returns the written form of every matching reference (`a` or `alias.a`).
fn probe_object(sql: &str, kind: &str, table: &str, column: &str) -> ColumnProbe {
    let mut probe = ColumnProbe::new(table, column);
    match kind {
        "view" => {
            if let Ok(view) = parser::parse_view_def(sql) {
                probe_query(&view.select, &[], &mut probe);
            }
        }
        "trigger" => {
            if let Ok(trigger) = parser::parse_trigger_def(sql) {
                probe.trigger_table = Some(trigger.table.clone());
                let scope = vec![(trigger.table.clone(), Some(trigger.table.clone()))];
                if let Some(when) = &trigger.when {
                    probe_expr(when, &scope, &mut probe);
                }
                for statement in &trigger.body {
                    probe_statement(statement, &scope, &mut probe);
                }
            }
        }
        _ => {}
    }
    probe
}

/// The first written reference to `table.column` in a view or trigger, if any.
pub(super) fn object_references_column(
    sql: &str,
    kind: &str,
    table: &str,
    column: &str,
) -> Option<String> {
    probe_object(sql, kind, table, column)
        .hits
        .into_iter()
        .next()
}

/// Aliases in a view or trigger that resolve to `table`.
pub(super) fn aliases_for_table(sql: &str, kind: &str, table: &str) -> Vec<String> {
    probe_object(sql, kind, table, "\u{0}").aliases
}
