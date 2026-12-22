//! Token-span rewrites of stored schema SQL for `ALTER TABLE`.
//!
//! The stored SQL is kept as the user wrote it; these helpers splice text at
//! byte offsets taken from the lexer's tokens, so everything outside the
//! edited span (spacing, quoting, comments) survives unchanged.

use crate::{
    error::{Error, Result},
    sql::lexer::{self, Keyword, Punct, Token, TokenKind},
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
    if force_quote || !is_simple_ident(name) {
        quote_ident(name)
    } else {
        name.to_owned()
    }
}

fn tokens(sql: &str) -> Result<Vec<Token>> {
    lexer::tokenize(sql)
}

fn token_name(token: &Token) -> Option<&str> {
    match &token.kind {
        TokenKind::Ident(name) => Some(name),
        TokenKind::Keyword(keyword) => keyword.identifier_text(),
        _ => None,
    }
}

fn name_matches(token: &Token, name: &str) -> bool {
    token_name(token).is_some_and(|found| found.eq_ignore_ascii_case(name))
}

/// Whether the token at `index` is the name in `expr AS name`.
fn is_alias_token(tokens: &[Token], index: usize) -> bool {
    index > 0 && matches!(tokens[index - 1].kind, TokenKind::Keyword(Keyword::As))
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

/// Renames the table named by a stored `CREATE TABLE` statement.
pub(super) fn rename_table_in_table(sql: &str, new: &str) -> Result<String> {
    let tokens = tokens(sql)?;
    let parts = parse_table_sql(sql)?;
    Ok(replace_token(
        sql,
        &tokens,
        parts.table_name,
        quote_ident(new),
    ))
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

/// Renames `REFERENCES old` targets in another table's stored SQL.
pub(super) fn rename_table_references(sql: &str, old: &str, new: &str) -> Result<String> {
    let tokens = tokens(sql)?;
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
    Ok(apply_edits(sql, edits))
}

/// Renames table references in a view or trigger definition.
pub(super) fn rename_table_in_view_trigger(
    sql: &str,
    old: &str,
    new: &str,
    object_name: &str,
) -> Result<String> {
    let tokens = tokens(sql)?;
    let edits = tokens
        .iter()
        .enumerate()
        .filter(|(index, token)| name_matches(token, old) && !is_alias_token(&tokens, *index))
        .filter(|(_, token)| !name_matches(token, object_name))
        .map(|(_, token)| (token.start, token.end, quote_ident(new)))
        .collect();
    Ok(apply_edits(sql, edits))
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
    let text = replacement(new, force_quote);
    let edits = tokens
        .iter()
        .filter(|token| name_matches(token, old))
        .filter(|token| token.start != table_name_start)
        .map(|token| (token.start, token.end, text.clone()))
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
        .and_then(|index| tokens.get(index + 1))
        .map(|token| token.start);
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
    let text = replacement(new, force_quote);
    let edits = tokens
        .iter()
        .filter(|token| name_matches(token, old))
        .filter(|token| Some(token.start) != object && Some(token.start) != on_table)
        .map(|token| (token.start, token.end, text.clone()))
        .collect();
    Ok(apply_edits(sql, edits))
}

/// Renames column references in a view or trigger definition.
pub(super) fn rename_column_in_view_trigger(
    sql: &str,
    old: &str,
    new: &str,
    force_quote: bool,
    object_name: &str,
) -> Result<String> {
    let tokens = tokens(sql)?;
    let text = replacement(new, force_quote);
    let edits = tokens
        .iter()
        .enumerate()
        .filter(|(index, token)| name_matches(token, old) && !is_alias_token(&tokens, *index))
        .filter(|(_, token)| !name_matches(token, object_name))
        .map(|(_, token)| (token.start, token.end, text.clone()))
        .collect();
    Ok(apply_edits(sql, edits))
}

/// Whether a view or trigger definition mentions `name` as an identifier.
pub(super) fn references_identifier(sql: &str, name: &str, object_name: &str) -> bool {
    let Ok(tokens) = tokens(sql) else {
        return false;
    };
    tokens.iter().enumerate().any(|(index, token)| {
        name_matches(token, name)
            && !name_matches(token, object_name)
            && !is_alias_token(&tokens, index)
    })
}
