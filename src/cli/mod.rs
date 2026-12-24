//! CLI-only modules used by the shell front end.

pub mod diskused;
pub mod expert;
pub mod inflate;
pub mod modes;
pub mod regex;
pub mod sha3;

use rusty_sqlite::sql::lexer::{self, Punct, TokenKind};

/// Splits SQL into statement texts at top-level semicolons. Semicolons inside
/// strings, comments and trigger bodies do not split.
pub fn split_statements(sql: &str) -> Vec<String> {
    let Ok(tokens) = lexer::tokenize(sql) else {
        return vec![sql.to_owned()];
    };
    let mut out = Vec::new();
    let mut start = 0;
    let mut in_trigger = false;
    let mut case_depth = 0usize;
    let mut body_depth = 0usize;
    let mut saw_create = false;
    for token in &tokens {
        let word = sql.get(token.start..token.end).unwrap_or("");
        match &token.kind {
            TokenKind::Ident(_) | TokenKind::Keyword(_) => {
                if word.eq_ignore_ascii_case("CREATE") {
                    saw_create = true;
                } else if saw_create && word.eq_ignore_ascii_case("TRIGGER") {
                    in_trigger = true;
                }
                if in_trigger {
                    if word.eq_ignore_ascii_case("CASE") {
                        case_depth += 1;
                    } else if word.eq_ignore_ascii_case("BEGIN") {
                        body_depth += 1;
                    } else if word.eq_ignore_ascii_case("END") {
                        if case_depth > 0 {
                            case_depth -= 1;
                        } else {
                            body_depth = body_depth.saturating_sub(1);
                        }
                    }
                }
            }
            TokenKind::Punct(Punct::Semicolon) if body_depth == 0 => {
                let raw = &sql[start..token.end];
                // The first statement has no leading whitespace (the shell
                // strips it), but later statements in the same chunk keep the
                // space after the previous semicolon for .expert's SQL text.
                let piece = if out.is_empty() {
                    raw.trim()
                } else {
                    raw.trim_end()
                };
                if !piece.trim().is_empty() {
                    out.push(piece.to_owned());
                }
                start = token.end;
                saw_create = false;
                in_trigger = false;
                case_depth = 0;
            }
            _ => {}
        }
    }
    let rest = if out.is_empty() {
        sql[start..].trim()
    } else {
        sql[start..].trim_end()
    };
    if !rest.trim().is_empty()
        && lexer::tokenize(rest).is_ok_and(|tokens| {
            tokens
                .iter()
                .any(|token| !matches!(token.kind, TokenKind::Eof))
        })
    {
        out.push(rest.to_owned());
    }
    out
}
pub mod vtab;
