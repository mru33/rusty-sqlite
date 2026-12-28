//! CLI-only modules used by the shell front end.

pub mod diskused;
pub mod expert;
pub mod inflate;
pub mod modes;
pub mod regex;
pub mod sha3;

use std::rc::Rc;

use rusty_sqlite::{
    exec::eval::functions,
    sql::{
        ast::{Expr, JoinConstraint, Select, SelectItem, TableDef, TableSource},
        lexer::{self, Punct, TokenKind},
    },
    storage::pager::Pager,
};

/// A FROM table with the columns visible to prepare-time validation.
struct ValidationScan {
    table: String,
    alias: String,
    /// Full table definition, including generated STORED/VIRTUAL columns.
    def: Rc<TableDef>,
    /// Columns hidden from unqualified lookup by `USING`/`NATURAL` joins.
    hidden: Vec<bool>,
}

impl ValidationScan {
    fn has_column(&self, name: &str, qualified: bool) -> bool {
        self.def
            .columns
            .iter()
            .enumerate()
            .any(|(index, column)| {
                (qualified || !self.hidden.get(index).copied().unwrap_or(false))
                    && column.name.eq_ignore_ascii_case(name)
            })
    }
}

/// Validates column and function references of a simple SELECT without
/// running it, mirroring [`expert::validate_select`] but reading base-table
/// definitions from the pager's cached `table_def` instead of executing a
/// `PRAGMA table_info` statement for every table.
///
/// Falls back to the expert implementation for temporary tables, attached
/// databases, or FROM entries that are not plain base tables.
pub fn validate_select(pager: &mut Pager, select: &Select) -> rusty_sqlite::Result<()> {
    if select.with.is_some() || select.from.is_empty() {
        return Ok(());
    }
    if !select
        .from
        .iter()
        .all(|table| matches!(table.source, TableSource::Table(_)))
    {
        return Ok(());
    }
    if !pager.attached_databases().is_empty() || pager.temp_schema_entries()?.is_some() {
        return expert::validate_select(pager, select);
    }
    let mut scans = Vec::with_capacity(select.from.len());
    for table_ref in &select.from {
        let Some(table_name) = table_ref.table_name() else {
            continue;
        };
        let Some(def) = pager.table_def(table_name)? else {
            // Views, virtual tables and missing tables have their own
            // behavior in the expert validator; keep it exact.
            return expert::validate_select(pager, select);
        };
        scans.push(ValidationScan {
            table: table_name.to_owned(),
            alias: table_ref.display_name().to_owned(),
            def,
            hidden: Vec::new(),
        });
    }
    apply_merged_columns(&mut scans, select);
    validate_select_columns(select, &scans)
}

/// Marks the right-hand columns hidden from unqualified lookup by `USING` and
/// `NATURAL` joins, mirroring how the executor merges those columns. This
/// matches `expert::apply_merged_columns`.
fn apply_merged_columns(scans: &mut [ValidationScan], select: &Select) {
    for scan in scans.iter_mut() {
        scan.hidden = vec![false; scan.def.columns.len()];
    }
    if scans.len() != select.from.len() {
        return;
    }
    for right_index in 0..scans.len() {
        let table_ref = &select.from[right_index];
        if right_index == 0 {
            continue;
        }
        let right_width = scans[right_index].def.columns.len();
        if table_ref.natural {
            let mut used_right = vec![false; right_width];
            for left_index in 0..right_index {
                let left_names: Vec<String> = scans[left_index]
                    .def
                    .columns
                    .iter()
                    .enumerate()
                    .filter(|(column_index, _)| {
                        !scans[left_index]
                            .hidden
                            .get(*column_index)
                            .copied()
                            .unwrap_or(false)
                    })
                    .map(|(_, column)| column.name.clone())
                    .collect();
                for name in left_names {
                    if let Some(right_column) = (0..right_width).find(|&column_index| {
                        !used_right[column_index]
                            && !scans[right_index].hidden[column_index]
                            && scans[right_index].def.columns[column_index]
                                .name
                                .eq_ignore_ascii_case(&name)
                    }) {
                        used_right[right_column] = true;
                        scans[right_index].hidden[right_column] = true;
                    }
                }
            }
        } else if let JoinConstraint::Using(names) = &table_ref.constraint {
            for name in names {
                if let Some(right_column) = (0..right_width).find(|&column_index| {
                    scans[right_index].def.columns[column_index]
                        .name
                        .eq_ignore_ascii_case(name)
                }) {
                    scans[right_index].hidden[right_column] = true;
                }
            }
        }
    }
}

/// Checks every column and function reference in a single-table-shape SELECT
/// against the scans, matching the expert validator's order and errors.
fn validate_select_columns(
    select: &Select,
    scans: &[ValidationScan],
) -> rusty_sqlite::Result<()> {
    let aliases: Vec<&str> = select
        .items
        .iter()
        .filter_map(|item| match item {
            SelectItem::Expr {
                alias: Some(alias), ..
            } => Some(alias.as_str()),
            _ => None,
        })
        .collect();
    let check = |expr: &Expr| -> rusty_sqlite::Result<()> {
        let mut found_error: Option<rusty_sqlite::Error> = None;
        visit_columns(expr, &mut |table, name| {
            if found_error.is_some() || name == "*" {
                return;
            }
            if table.is_none() && aliases.iter().any(|alias| alias.eq_ignore_ascii_case(name)) {
                return;
            }
            if matches!(
                name.to_ascii_lowercase().as_str(),
                "rowid" | "_rowid_" | "oid"
            ) && !scans.is_empty()
            {
                let known_qualifier = table.as_deref().is_none_or(|qualifier| {
                    scans.iter().any(|scan| {
                        scan.alias.eq_ignore_ascii_case(qualifier)
                            || scan.table.eq_ignore_ascii_case(qualifier)
                    })
                });
                if known_qualifier {
                    return;
                }
            }
            match column_matches(table.as_deref(), name, scans) {
                0 => found_error = Some(rusty_sqlite::Error::NoSuchColumn(name.to_owned())),
                1 => {}
                _ => found_error = Some(rusty_sqlite::Error::AmbiguousColumn(name.to_owned())),
            }
        });
        if let Some(err) = found_error {
            return Err(err);
        }
        check_functions(expr)
    };
    for item in &select.items {
        if let SelectItem::Expr { expr, .. } = item {
            check(expr)?;
        }
    }
    if let Some(filter) = &select.filter {
        check(filter)?;
    }
    if let Some(having) = &select.having {
        check(having)?;
    }
    for expr in &select.group_by {
        check(expr)?;
    }
    for term in &select.order_by {
        check(&term.expr)?;
    }
    for table in &select.from {
        if let Some(on) = table.join_on() {
            check(on)?;
        }
    }
    Ok(())
}

/// Number of scans a possibly qualified column name could refer to.
fn column_matches(table: Option<&str>, name: &str, scans: &[ValidationScan]) -> usize {
    let mut found = 0;
    for scan in scans {
        if let Some(qualifier) = table
            && !scan.alias.eq_ignore_ascii_case(qualifier)
            && !scan.table.eq_ignore_ascii_case(qualifier)
        {
            continue;
        }
        if scan.has_column(name, table.is_some()) {
            found += 1;
        }
    }
    found
}

/// Reports an unknown function in an expression the way prepare would.
fn check_functions(expr: &Expr) -> rusty_sqlite::Result<()> {
    let mut missing: Option<String> = None;
    visit_functions(expr, &mut |name| {
        if missing.is_none() && functions::lookup(name).is_none() {
            missing = Some(name.to_owned());
        }
    });
    if let Some(name) = missing {
        return Err(rusty_sqlite::Error::Function(name));
    }
    Ok(())
}

/// Calls `f` for each column reference in an expression.
fn visit_columns(expr: &Expr, f: &mut impl FnMut(&Option<String>, &str)) {
    match expr {
        Expr::Column { table, name } => f(table, name),
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::InSubquery { expr, .. } => visit_columns(expr, f),
        Expr::Binary { left, right, .. } => {
            visit_columns(left, f);
            visit_columns(right, f);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            visit_columns(expr, f);
            visit_columns(low, f);
            visit_columns(high, f);
        }
        Expr::InList { expr, list, .. } => {
            visit_columns(expr, f);
            for item in list {
                visit_columns(item, f);
            }
        }
        Expr::Function { args, order_by, .. } => {
            for arg in args {
                visit_columns(arg, f);
            }
            for term in order_by {
                visit_columns(&term.expr, f);
            }
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            visit_columns(expr, f);
            visit_columns(pattern, f);
            if let Some(escape) = escape {
                visit_columns(escape, f);
            }
        }
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            visit_columns(expr, f);
            if let Some(args) = function_args {
                for arg in args {
                    visit_columns(arg, f);
                }
            }
        }
        Expr::Row(items) => {
            for item in items {
                visit_columns(item, f);
            }
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            if let Some(base) = base {
                visit_columns(base, f);
            }
            for (when, then) in whens {
                visit_columns(when, f);
                visit_columns(then, f);
            }
            if let Some(else_expr) = else_expr {
                visit_columns(else_expr, f);
            }
        }
        Expr::Filter { function, filter } => {
            visit_columns(function, f);
            visit_columns(filter, f);
        }
        Expr::Window {
            function, filter, ..
        } => {
            visit_columns(function, f);
            if let Some(filter) = filter {
                visit_columns(filter, f);
            }
        }
        Expr::Literal(_)
        | Expr::Parameter(_)
        | Expr::TriggerValue { .. }
        | Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::Raise { .. } => {}
    }
}

/// Calls `f` for each scalar function name in an expression.
fn visit_functions(expr: &Expr, f: &mut impl FnMut(&str)) {
    match expr {
        Expr::Function {
            name,
            args,
            order_by,
            ..
        } => {
            f(name);
            for arg in args {
                visit_functions(arg, f);
            }
            for term in order_by {
                visit_functions(&term.expr, f);
            }
        }
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::InSubquery { expr, .. } => visit_functions(expr, f),
        Expr::Binary { left, right, .. } => {
            visit_functions(left, f);
            visit_functions(right, f);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            visit_functions(expr, f);
            visit_functions(low, f);
            visit_functions(high, f);
        }
        Expr::InList { expr, list, .. } => {
            visit_functions(expr, f);
            for item in list {
                visit_functions(item, f);
            }
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            visit_functions(expr, f);
            visit_functions(pattern, f);
            if let Some(escape) = escape {
                visit_functions(escape, f);
            }
        }
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            visit_functions(expr, f);
            if let Some(args) = function_args {
                for arg in args {
                    visit_functions(arg, f);
                }
            }
        }
        Expr::Row(items) => {
            for item in items {
                visit_functions(item, f);
            }
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            if let Some(base) = base {
                visit_functions(base, f);
            }
            for (when, then) in whens {
                visit_functions(when, f);
                visit_functions(then, f);
            }
            if let Some(else_expr) = else_expr {
                visit_functions(else_expr, f);
            }
        }
        Expr::Filter { function, filter } => {
            visit_functions(function, f);
            visit_functions(filter, f);
        }
        Expr::Window {
            function, filter, ..
        } => {
            visit_functions(function, f);
            if let Some(filter) = filter {
                visit_functions(filter, f);
            }
        }
        Expr::Literal(_)
        | Expr::Parameter(_)
        | Expr::TriggerValue { .. }
        | Expr::Column { .. }
        | Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::Raise { .. } => {}
    }
}

/// Splits SQL into statement texts at top-level semicolons. Semicolons inside
/// strings, comments and trigger bodies do not split.
pub fn split_statements(sql: &str) -> Vec<String> {
    split_statement_slices(sql)
        .into_iter()
        .map(str::to_owned)
        .collect()
}

/// Borrowing variant of [`split_statements`] for callers that only read the
/// statement text.
pub fn split_statement_slices(sql: &str) -> Vec<&str> {
    let Ok(tokens) = lexer::tokenize(sql) else {
        return vec![sql];
    };
    let mut out = Vec::new();
    let mut start = 0;
    let mut in_trigger = false;
    let mut case_depth = 0usize;
    let mut body_depth = 0usize;
    let mut saw_create = false;
    let mut rest_has_token = false;
    for token in &tokens {
        if !matches!(token.kind, TokenKind::Eof) {
            rest_has_token = true;
        }
        let word = sql.get(token.start..token.end).unwrap_or("");
        match &token.kind {
            TokenKind::Ident(_) | TokenKind::Keyword(_) => {
                if word.eq_ignore_ascii_case("CREATE") {
                    saw_create = true;
                } else if saw_create && !in_trigger {
                    if word.eq_ignore_ascii_case("TRIGGER") {
                        in_trigger = true;
                    } else if word.eq_ignore_ascii_case("TABLE")
                        || word.eq_ignore_ascii_case("INDEX")
                        || word.eq_ignore_ascii_case("VIEW")
                        || word.eq_ignore_ascii_case("VIRTUAL")
                    {
                        // Not a CREATE TRIGGER statement; avoid mistaking
                        // identifiers like column names for trigger keywords.
                        saw_create = false;
                    }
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
                    out.push(piece);
                }
                start = token.end;
                saw_create = false;
                in_trigger = false;
                case_depth = 0;
                rest_has_token = false;
            }
            _ => {}
        }
    }
    let rest = if out.is_empty() {
        sql[start..].trim()
    } else {
        sql[start..].trim_end()
    };
    if rest_has_token && !rest.trim().is_empty() {
        out.push(rest);
    }
    out
}
pub mod vtab;

#[cfg(test)]
mod tests {
    use super::split_statements;

    #[test]
    fn split_does_not_confuse_identifiers_with_trigger_body() {
        let sql = "CREATE TABLE t(trigger integer, begin integer); INSERT INTO t VALUES(1,2); SELECT * FROM t;";
        let stmts = split_statements(sql);
        assert_eq!(stmts.len(), 3, "stmts={stmts:?}");
        assert!(stmts[0].trim_start().starts_with("CREATE TABLE"));
        assert!(stmts[1].trim_start().starts_with("INSERT INTO"));
        assert!(stmts[2].trim_start().starts_with("SELECT"));
    }
}
