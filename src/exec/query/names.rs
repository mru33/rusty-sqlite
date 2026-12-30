#[allow(clippy::wildcard_imports)]
use super::*;

use std::collections::{HashMap, HashSet};

/// Rejects qualified column references that match more than one source.
pub(in crate::exec) fn validate_qualified_ambiguity(
    select: &Select,
    tables: &[SourceTable],
) -> Result<()> {
    check_select_clauses(select, tables)
}

/// Recursively validates qualified column references inside one expression.



/// Validates qualified references inside a CASE expression.
fn check_case_qualified(
    base: &Option<Box<Expr>>,
    whens: &[(Expr, Expr)],
    else_expr: &Option<Box<Expr>>,
    tables: &[SourceTable],
) -> Result<()> {
    if let Some(b) = base {
        check_qualified_expr(b, tables)?;
    }
    for (when, then) in whens {
        check_qualified_expr(when, tables)?;
        check_qualified_expr(then, tables)?;
    }
    if let Some(e) = else_expr {
        check_qualified_expr(e, tables)?;
    }
    Ok(())
}

/// Validates qualified references inside a window expression.
fn check_window_qualified(
    function: &Expr,
    filter: &Option<Box<Expr>>,
    window: &WindowSpec,
    tables: &[SourceTable],
) -> Result<()> {
    check_qualified_expr(function, tables)?;
    if let Some(f) = filter {
        check_qualified_expr(f, tables)?;
    }
    for p in &window.partition_by {
        check_qualified_expr(p, tables)?;
    }
    for term in &window.order_by {
        check_qualified_expr(&term.expr, tables)?;
    }
    Ok(())
}


/// Rejects a qualified column that matches more than one source table.
fn check_qualified_column(q: &str, name: &str, tables: &[SourceTable]) -> Result<()> {
    let matches = tables
        .iter()
        .filter(|t| {
            t.name.eq_ignore_ascii_case(q)
                && (t.columns.iter().any(|c| c.eq_ignore_ascii_case(name))
                    || (crate::exec::eval::is_rowid_name(name) && t.has_rowid))
        })
        .count();
    if matches > 1 {
        return Err(Error::AmbiguousColumn(format!("{q}.{name}")));
    }
    Ok(())
}

fn check_qualified_expr(expr: &Expr, tables: &[SourceTable]) -> Result<()> {
    match expr {
        Expr::Column {
            table: Some(q),
            name,
        } => check_qualified_column(q, name, tables),
        Expr::Column { .. }
        | Expr::Literal(_)
        | Expr::TriggerValue { .. }
        | Expr::Parameter(_)
        | Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::InSubquery { .. } => Ok(()),
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => check_qualified_expr(expr, tables),
        Expr::Binary { left, right, .. } => {
            check_qualified_expr(left, tables)?;
            check_qualified_expr(right, tables)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            check_qualified_expr(expr, tables)?;
            check_qualified_expr(low, tables)?;
            check_qualified_expr(high, tables)
        }
        Expr::InList { expr, list, .. } => {
            check_qualified_expr(expr, tables)?;
            for item in list {
                check_qualified_expr(item, tables)?;
            }
            Ok(())
        }
        Expr::Function { args, order_by, .. } => {
            for a in args {
                check_qualified_expr(a, tables)?;
            }
            for t in order_by {
                check_qualified_expr(&t.expr, tables)?;
            }
            Ok(())
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            check_qualified_expr(expr, tables)?;
            check_qualified_expr(pattern, tables)?;
            if let Some(e) = escape {
                check_qualified_expr(e, tables)?;
            }
            Ok(())
        }
        // Do not descend into subqueries: they have their own scope.
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            check_qualified_expr(expr, tables)?;
            if let Some(args) = function_args {
                for a in args {
                    check_qualified_expr(a, tables)?;
                }
            }
            Ok(())
        }
        Expr::Row(items) => {
            for i in items {
                check_qualified_expr(i, tables)?;
            }
            Ok(())
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => check_case_qualified(base, whens, else_expr, tables),
        Expr::Raise { message, .. } => {
            if let Some(m) = message {
                check_qualified_expr(m, tables)?;
            }
            Ok(())
        }
        Expr::Filter { function, filter } => {
            check_qualified_expr(function, tables)?;
            check_qualified_expr(filter, tables)
        }
        Expr::Window {
            function,
            filter,
            window,
        } => check_window_qualified(function, filter, window, tables),
    }
}


/// Runs qualified-reference validation over every clause of a SELECT.
fn check_select_clauses(select: &Select, tables: &[SourceTable]) -> Result<()> {
for item in &select.items {
    if let SelectItem::Expr { expr, .. } = item {
        check_qualified_expr(expr, tables)?;
    }
}
if let Some(f) = &select.filter {
    check_qualified_expr(f, tables)?;
}
for g in &select.group_by {
    check_qualified_expr(g, tables)?;
}
if let Some(h) = &select.having {
    check_qualified_expr(h, tables)?;
}
for t in &select.order_by {
    check_qualified_expr(&t.expr, tables)?;
}
for t in &select.from {
    if let Some(on) = &t.on {
        check_qualified_expr(on, tables)?;
    }
}
for def in &select.window_defs {
    for p in &def.spec.partition_by {
        check_qualified_expr(p, tables)?;
    }
    for o in &def.spec.order_by {
        check_qualified_expr(&o.expr, tables)?;
    }
    let _ = &def.spec.frame;
}
Ok(())
}


/// Builds the per-table slices an expression is evaluated against.
pub(in crate::exec) fn row_scope<'a>(
    tables: &'a [SourceTable],
    row: &'a SourceRow,
) -> Vec<TableRow<'a>> {
    let mut scope = Vec::with_capacity(tables.len());
    let mut offset = 0;
    for (index, table) in tables.iter().enumerate() {
        let width = table.columns.len();
        let merged = table
            .merged
            .iter()
            .map(|merge| {
                merge.as_ref().map(|merge| eval::MergedValue {
                    value: merge.eval(&row.values),
                    collation: merge.collation(),
                    affinity: merge.affinity(),
                })
            })
            .collect();
        scope.push(TableRow {
            name: &table.name,
            columns: &table.columns,
            values: row.values.get(offset..offset + width).unwrap_or(&[]),
            collations: &table.collations,
            affinities: &table.affinities,
            rowid: row.rowids.get(index).copied().flatten(),
            has_rowid: table.has_rowid,
            hidden: &table.hidden,
            merged,
            aux: table.aux.as_deref(),
        });
        offset += width;
    }
    scope
}

/// Number of columns visible to `*`.
/// The `(table, column)` pairs a wildcard expands to, honouring a
/// `table.*` qualifier.
pub(in crate::exec) fn wildcard_columns(
    tables: &[SourceTable],
    qualifier: Option<&str>,
) -> Result<Vec<(usize, usize)>> {
    let table_indices: Vec<usize> = match qualifier {
        None => (0..tables.len()).collect(),
        Some(name) => {
            let indices: Vec<usize> = tables
                .iter()
                .enumerate()
                .filter(|(_, table)| table.name.eq_ignore_ascii_case(name))
                .map(|(index, _)| index)
                .collect();
            if indices.is_empty() {
                return Err(Error::TableNotFound(name.to_owned()));
            }
            indices
        }
    };

    // A wildcard is ambiguous when two sources with the same name expose a
    // column with the same name.
    let check_indices: Vec<usize> = match qualifier {
        Some(_) => table_indices.clone(),
        None => (0..tables.len()).collect(),
    };
    for i in 0..check_indices.len() {
        for j in (i + 1)..check_indices.len() {
            let a = &tables[check_indices[i]];
            let b = &tables[check_indices[j]];
            if a.name.is_empty() || b.name.is_empty() || !a.name.eq_ignore_ascii_case(&b.name) {
                continue;
            }
            for (ai, col_a) in a.columns.iter().enumerate() {
                if a.hidden.get(ai).copied().unwrap_or(false) {
                    continue;
                }
                for (bi, col_b) in b.columns.iter().enumerate() {
                    if b.hidden.get(bi).copied().unwrap_or(false) {
                        continue;
                    }
                    if col_a.eq_ignore_ascii_case(col_b) {
                        let q = if a.name.is_empty() {
                            b.name.as_str()
                        } else {
                            a.name.as_str()
                        };
                        return Err(Error::AmbiguousColumn(format!("{q}.{col_a}")));
                    }
                }
            }
        }
    }
    let mut columns = Vec::new();
    for index in table_indices {
        let table = &tables[index];
        for column in 0..table.columns.len() {
            if table.is_wildcard_visible(column) {
                columns.push((index, column));
            }
        }
    }
    Ok(columns)
}

/// Values of the columns a (possibly qualified) wildcard expands to.
pub(in crate::exec) fn visible_row_values_for(
    source: &Source,
    row: &SourceRow,
    qualifier: Option<&str>,
) -> Result<Vec<Value>> {
    let columns = wildcard_columns(&source.tables, qualifier)?;
    let offsets = table_offsets(&source.tables);
    Ok(columns
        .into_iter()
        .map(|(table, index)| {
            let global = offsets[table] + index;
            match source.tables[table]
                .merged
                .get(index)
                .and_then(Option::as_ref)
            {
                Some(merge) => merge.eval(&row.values),
                None => row.values.get(global).cloned().unwrap_or(Value::Null),
            }
        })
        .collect())
}

/// Byte offsets of each table's first column in a joined row.
pub(in crate::exec) fn table_offsets(tables: &[SourceTable]) -> Vec<usize> {
    let mut offsets = Vec::with_capacity(tables.len());
    let mut offset = 0;
    for table in tables {
        offsets.push(offset);
        offset += table.columns.len();
    }
    offsets
}

/// Whether a column reference in `query` could resolve against `context`,
/// which would make the subquery depend on the current row.
pub(in crate::exec) fn query_references_scope(query: &Query, context: &RowContext<'_>) -> bool {
    let mut found = false;
    visit_query(query, &mut |table, name| {
        found = found || column_may_resolve_outer(table, name, context);
    });
    found
}

pub(in crate::exec) fn column_may_resolve_outer(
    table: Option<&str>,
    name: &str,
    context: &RowContext<'_>,
) -> bool {
    let table = table.map(|table| eval::outer_column_table(table).1);
    let mut scope = Some(context);
    while let Some(current) = scope {
        let matches = match table {
            Some(qualifier) => current
                .tables
                .iter()
                .any(|source| source.name.eq_ignore_ascii_case(qualifier)),
            None => {
                current.tables.iter().any(|source| {
                    source
                        .columns
                        .iter()
                        .any(|column| column.eq_ignore_ascii_case(name))
                }) || (eval::is_rowid_name(name) && !current.tables.is_empty())
            }
        };
        if matches {
            return true;
        }
        scope = current.outer;
    }
    false
}

pub(in crate::exec) fn visit_query(query: &Query, visit: &mut impl FnMut(Option<&str>, &str)) {
    match query {
        Query::Select(select) => visit_select(select, visit),
        Query::Compound(compound) => {
            if let Some(with) = &compound.with {
                for cte in &with.ctes {
                    visit_query(&cte.body, visit);
                }
            }
            for part in &compound.parts {
                visit_select(part, visit);
            }
            for term in &compound.order_by {
                visit_expr(&term.expr, visit);
            }
            if let Some(expr) = &compound.limit {
                visit_expr(expr, visit);
            }
            if let Some(expr) = &compound.offset {
                visit_expr(expr, visit);
            }
        }
    }
}

fn visit_table_source(source: &TableSource, visit: &mut impl FnMut(Option<&str>, &str)) {
    match source {
        TableSource::Subquery(query) => visit_query(query, visit),
        TableSource::RecursiveCte(cte) => {
            visit_query(&cte.initial, visit);
            visit_query(&cte.term, visit);
            for term in &cte.order_by {
                visit_expr(&term.expr, visit);
            }
            if let Some(expr) = &cte.limit {
                visit_expr(expr, visit);
            }
            if let Some(expr) = &cte.offset {
                visit_expr(expr, visit);
            }
        }
        TableSource::Function { args, .. } | TableSource::TableValuedFunction { args, .. } => {
            for arg in args {
                visit_expr(arg, visit);
            }
        }
        TableSource::Join(tables) => {
            for table in tables {
                if let Some(on) = &table.on {
                    visit_expr(on, visit);
                }
                visit_table_source(&table.source, visit);
            }
        }
        TableSource::Table(_) | TableSource::CteRef(_) => {}
    }
}

pub(in crate::exec) fn visit_select(select: &Select, visit: &mut impl FnMut(Option<&str>, &str)) {
    if let Some(with) = &select.with {
        for cte in &with.ctes {
            visit_query(&cte.body, visit);
        }
    }
    for table in &select.from {
        if let Some(on) = &table.on {
            visit_expr(on, visit);
        }
        visit_table_source(&table.source, visit);
    }
    for item in &select.items {
        if let SelectItem::Expr { expr, .. } = item {
            visit_expr(expr, visit);
        }
    }
    if let Some(filter) = &select.filter {
        visit_expr(filter, visit);
    }
    for group in &select.group_by {
        visit_expr(group, visit);
    }
    if let Some(having) = &select.having {
        visit_expr(having, visit);
    }
    for def in &select.window_defs {
        visit_window(&def.spec, visit);
    }
    for term in &select.order_by {
        visit_expr(&term.expr, visit);
    }
    if let Some(expr) = &select.limit {
        visit_expr(expr, visit);
    }
    if let Some(expr) = &select.offset {
        visit_expr(expr, visit);
    }
}

pub(in crate::exec) fn visit_window(
    window: &WindowSpec,
    visit: &mut impl FnMut(Option<&str>, &str),
) {
    for expr in &window.partition_by {
        visit_expr(expr, visit);
    }
    for term in &window.order_by {
        visit_expr(&term.expr, visit);
    }
    if let Some(frame) = &window.frame {
        for bound in [&frame.start, &frame.end] {
            match bound {
                FrameBound::Preceding(expr) | FrameBound::Following(expr) => {
                    visit_expr(expr, visit);
                }
                FrameBound::UnboundedPreceding
                | FrameBound::CurrentRow
                | FrameBound::UnboundedFollowing => {}
            }
        }
    }
}

#[allow(clippy::too_many_lines, clippy::match_same_arms)]
pub(in crate::exec) fn visit_expr(expr: &Expr, visit: &mut impl FnMut(Option<&str>, &str)) {
    match expr {
        Expr::Column { table, name } => visit(table.as_deref(), name),
        Expr::Literal(_) | Expr::TriggerValue { .. } | Expr::Parameter(_) => {}
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => visit_expr(expr, visit),
        Expr::Binary { left, right, .. } => {
            visit_expr(left, visit);
            visit_expr(right, visit);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            visit_expr(expr, visit);
            visit_expr(low, visit);
            visit_expr(high, visit);
        }
        Expr::InList { expr, list, .. } => {
            visit_expr(expr, visit);
            for item in list {
                visit_expr(item, visit);
            }
        }
        Expr::Function { args, order_by, .. } => {
            for arg in args {
                visit_expr(arg, visit);
            }
            for term in order_by {
                visit_expr(&term.expr, visit);
            }
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            visit_expr(expr, visit);
            visit_expr(pattern, visit);
            if let Some(escape) = escape {
                visit_expr(escape, visit);
            }
        }
        Expr::Subquery(query) => visit_query(query, visit),
        Expr::Exists { subquery, .. } => visit_query(subquery, visit),
        Expr::InSubquery { expr, subquery, .. } => {
            visit_expr(expr, visit);
            visit_query(subquery, visit);
        }
        Expr::Row(items) => {
            for item in items {
                visit_expr(item, visit);
            }
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            if let Some(base) = base {
                visit_expr(base, visit);
            }
            for (when, then) in whens {
                visit_expr(when, visit);
                visit_expr(then, visit);
            }
            if let Some(else_expr) = else_expr {
                visit_expr(else_expr, visit);
            }
        }
        Expr::Raise { message, .. } => {
            if let Some(message) = message {
                visit_expr(message, visit);
            }
        }
        Expr::Filter { function, filter } => {
            visit_expr(function, visit);
            visit_expr(filter, visit);
        }
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            visit_expr(expr, visit);
            for arg in function_args.iter().flatten() {
                visit_expr(arg, visit);
            }
        }
        Expr::Window {
            function,
            filter,
            window,
        } => {
            visit_expr(function, visit);
            if let Some(filter) = filter {
                visit_expr(filter, visit);
            }
            visit_window(window, visit);
        }
    }
}

/// Replaces references to select-list aliases with their expressions.
///
/// Aliases are visible in WHERE / GROUP BY / HAVING / ORDER BY, including
/// from inside subqueries there, but a name that resolves in a nested scope
/// shadows the alias.
pub(in crate::exec) fn resolve_aliases(
    pager: &mut Pager,
    expr: &Expr,
    select: &Select,
) -> Result<Expr> {
    // Qualify simple alias expressions with their outer table first: when the
    // alias is substituted into a subquery, `t.a` keeps resolving outwards
    // even if the subquery has its own `a`.
    let outer_scope = select_scope_columns(pager, select);
    let aliases = select_aliases(select);
    let qualified_aliases = aliases
        .iter()
        .map(|(name, expr)| {
            let qualified = qualify_alias(expr, &outer_scope).unwrap_or_else(|| expr.clone());
            (name.clone(), qualified)
        })
        .collect::<Vec<_>>();
    // FROM-column names take priority over select-list aliases in HAVING,
    // WHERE, and ORDER BY (SQLite semantics). Build a shadow set that includes
    // both the original shadow and the FROM column names so that bare column
    // references matching a FROM table column are left unchanged.
    let from_columns = select_from_names(pager, select).unwrap_or_default();
    let capture = HashSet::new();
    resolve_aliases_scoped_with(
        pager,
        expr,
        &aliases,
        &qualified_aliases,
        &from_columns,
        &capture,
    )
}

/// The tables of a select's FROM with their column names, when every one is
/// known statically.
fn select_scope_columns(pager: &mut Pager, select: &Select) -> Vec<(String, Vec<String>)> {
    let ctes = select_cte_columns(pager, select);
    let mut scope = Vec::with_capacity(select.from.len());
    for table in &select.from {
        let Some(columns) = table_ref_column_names_in(pager, table, &ctes) else {
            return Vec::new();
        };
        let name = table.display_name();
        if name.is_empty() {
            // An unaliased derived table has no name to qualify with.
            return Vec::new();
        }
        scope.push((name.to_owned(), columns));
    }
    scope
}

/// Qualifies each bare column reference with the one outer table that has it.
#[allow(clippy::too_many_lines)]
fn qualify_alias(expr: &Expr, outer_scope: &[(String, Vec<String>)]) -> Option<Expr> {
    let recurse = |expr: &Expr| qualify_alias(expr, outer_scope);
    match expr {
        Expr::Column { table: None, name } => {
            let mut found: Option<&str> = None;
            for (table, columns) in outer_scope {
                if columns
                    .iter()
                    .any(|column| column.eq_ignore_ascii_case(name))
                {
                    if found.is_some() {
                        return None;
                    }
                    found = Some(table);
                }
            }
            found.map(|table| Expr::Column {
                table: Some(table.to_owned()),
                name: name.clone(),
            })
        }
        Expr::Column { table: Some(_), .. }
        | Expr::Literal(_)
        | Expr::Parameter(_)
        | Expr::TriggerValue { .. } => Some(expr.clone()),
        Expr::Parenthesized(inner) => Some(Expr::Parenthesized(Box::new(recurse(inner)?))),
        Expr::Unary { op, expr } => Some(Expr::Unary {
            op: *op,
            expr: Box::new(recurse(expr)?),
        }),
        Expr::Binary { left, op, right } => Some(Expr::Binary {
            left: Box::new(recurse(left)?),
            op: *op,
            right: Box::new(recurse(right)?),
        }),
        Expr::Between {
            expr,
            low,
            high,
            not,
        } => Some(Expr::Between {
            expr: Box::new(recurse(expr)?),
            low: Box::new(recurse(low)?),
            high: Box::new(recurse(high)?),
            not: *not,
        }),
        Expr::InList { expr, list, not } => Some(Expr::InList {
            expr: Box::new(recurse(expr)?),
            list: list.iter().map(recurse).collect::<Option<Vec<_>>>()?,
            not: *not,
        }),
        Expr::Function {
            name,
            args,
            distinct,
            order_by,
        } => Some(Expr::Function {
            name: name.clone(),
            args: args.iter().map(recurse).collect::<Option<Vec<_>>>()?,
            distinct: *distinct,
            order_by: order_by
                .iter()
                .map(|term| {
                    Some(crate::sql::ast::OrderTerm {
                        expr: recurse(&term.expr)?,
                        descending: term.descending,
                        nulls: term.nulls,
                    })
                })
                .collect::<Option<Vec<_>>>()?,
        }),
        Expr::Like {
            expr,
            pattern,
            escape,
        } => Some(Expr::Like {
            expr: Box::new(recurse(expr)?),
            pattern: Box::new(recurse(pattern)?),
            escape: match escape.as_ref() {
                Some(escape) => Some(Box::new(recurse(escape)?)),
                None => None,
            },
        }),
        Expr::Cast { expr, type_name } => Some(Expr::Cast {
            expr: Box::new(recurse(expr)?),
            type_name: type_name.clone(),
        }),
        Expr::Collate { expr, collation } => Some(Expr::Collate {
            expr: Box::new(recurse(expr)?),
            collation: collation.clone(),
        }),
        Expr::Row(items) => Some(Expr::Row(
            items.iter().map(recurse).collect::<Option<Vec<_>>>()?,
        )),
        Expr::Case {
            base,
            whens,
            else_expr,
        } => Some(Expr::Case {
            base: match base.as_ref() {
                Some(base) => Some(Box::new(recurse(base)?)),
                None => None,
            },
            whens: whens
                .iter()
                .map(|(when, then)| Some((recurse(when)?, recurse(then)?)))
                .collect::<Option<Vec<_>>>()?,
            else_expr: match else_expr.as_ref() {
                Some(expr) => Some(Box::new(recurse(expr)?)),
                None => None,
            },
        }),
        _ => None,
    }
}

/// Marks every qualified column in an alias expression as referring one scope
/// further out.
#[allow(clippy::too_many_lines)]
fn mark_outer_expr(expr: &Expr) -> Expr {
    let recurse = mark_outer_expr;
    match expr {
        Expr::Column {
            table: Some(table),
            name,
        } => Expr::Column {
            table: Some(eval::mark_outer_table(table)),
            name: name.clone(),
        },
        Expr::Column { table: None, name } => Expr::Column {
            table: None,
            name: name.clone(),
        },
        Expr::Literal(literal) => Expr::Literal(literal.clone()),
        Expr::Parameter(parameter) => Expr::Parameter(parameter.clone()),
        Expr::TriggerValue {
            literal,
            collation,
            affinity,
        } => Expr::TriggerValue {
            literal: literal.clone(),
            collation: collation.clone(),
            affinity: affinity.clone(),
        },
        Expr::Parenthesized(inner) => Expr::Parenthesized(Box::new(recurse(inner))),
        Expr::Unary { op, expr } => Expr::Unary {
            op: *op,
            expr: Box::new(recurse(expr)),
        },
        Expr::Binary { left, op, right } => Expr::Binary {
            left: Box::new(recurse(left)),
            op: *op,
            right: Box::new(recurse(right)),
        },
        Expr::Between {
            expr,
            low,
            high,
            not,
        } => Expr::Between {
            expr: Box::new(recurse(expr)),
            low: Box::new(recurse(low)),
            high: Box::new(recurse(high)),
            not: *not,
        },
        Expr::InList { expr, list, not } => Expr::InList {
            expr: Box::new(recurse(expr)),
            list: list.iter().map(recurse).collect(),
            not: *not,
        },
        Expr::Function {
            name,
            args,
            distinct,
            order_by,
        } => Expr::Function {
            name: name.clone(),
            args: args.iter().map(recurse).collect(),
            distinct: *distinct,
            order_by: order_by
                .iter()
                .map(|term| crate::sql::ast::OrderTerm {
                    expr: recurse(&term.expr),
                    descending: term.descending,
                    nulls: term.nulls,
                })
                .collect(),
        },
        Expr::Like {
            expr,
            pattern,
            escape,
        } => Expr::Like {
            expr: Box::new(recurse(expr)),
            pattern: Box::new(recurse(pattern)),
            escape: escape.as_ref().map(|escape| Box::new(recurse(escape))),
        },
        Expr::Cast { expr, type_name } => Expr::Cast {
            expr: Box::new(recurse(expr)),
            type_name: type_name.clone(),
        },
        Expr::Collate { expr, collation } => Expr::Collate {
            expr: Box::new(recurse(expr)),
            collation: collation.clone(),
        },
        Expr::Row(items) => Expr::Row(items.iter().map(recurse).collect()),
        Expr::Case {
            base,
            whens,
            else_expr,
        } => Expr::Case {
            base: base.as_ref().map(|base| Box::new(recurse(base))),
            whens: whens
                .iter()
                .map(|(when, then)| (recurse(when), recurse(then)))
                .collect(),
            else_expr: else_expr.as_ref().map(|expr| Box::new(recurse(expr))),
        },
        Expr::Raise { action, message } => Expr::Raise {
            action: *action,
            message: message.as_ref().map(|message| Box::new(recurse(message))),
        },
        Expr::Filter { function, filter } => Expr::Filter {
            function: Box::new(recurse(function)),
            filter: Box::new(recurse(filter)),
        },
        Expr::InTable {
            expr,
            table,
            function_args,
            not,
        } => Expr::InTable {
            expr: Box::new(recurse(expr)),
            table: table.clone(),
            function_args: function_args
                .as_ref()
                .map(|args| args.iter().map(recurse).collect()),
            not: *not,
        },
        // Subqueries and windows have their own scopes; leave them alone.
        other => other.clone(),
    }
}

/// Whether an alias expression carries an outer-scope marker.
fn aliases_have_marker(aliases: &[(String, Expr)]) -> bool {
    fn has(expr: &Expr) -> bool {
        match expr {
            Expr::Column {
                table: Some(table), ..
            } => eval::outer_column_table(table).0 > 0,
            Expr::Parenthesized(inner)
            | Expr::Unary { expr: inner, .. }
            | Expr::Cast { expr: inner, .. }
            | Expr::Collate { expr: inner, .. } => has(inner),
            Expr::Binary { left, right, .. } => has(left) || has(right),
            Expr::Between {
                expr, low, high, ..
            } => has(expr) || has(low) || has(high),
            Expr::InList { expr, list, .. } => has(expr) || list.iter().any(has),
            Expr::Function { args, order_by, .. } => {
                args.iter().any(has) || order_by.iter().any(|term| has(&term.expr))
            }
            Expr::Like {
                expr,
                pattern,
                escape,
            } => has(expr) || has(pattern) || escape.as_deref().is_some_and(has),
            Expr::Row(items) => items.iter().any(has),
            Expr::Case {
                base,
                whens,
                else_expr,
            } => {
                base.as_deref().is_some_and(has)
                    || whens.iter().any(|(when, then)| has(when) || has(then))
                    || else_expr.as_deref().is_some_and(has)
            }
            _ => false,
        }
    }
    aliases.iter().any(|(_, expr)| has(expr))
}

/// Marks aliases for a nested subquery scope.
fn mark_aliases(aliases: &[(String, Expr)]) -> Vec<(String, Expr)> {
    aliases
        .iter()
        .map(|(name, expr)| (name.clone(), mark_outer_expr(expr)))
        .collect()
}

/// Marks aliases for a FROM-clause subquery or CTE body: those do not see the
/// current query's own FROM scope, so an unmarked alias becomes one level out,
/// while an already-marked alias keeps its depth.
fn from_subquery_aliases(aliases: &[(String, Expr)]) -> Vec<(String, Expr)> {
    if aliases_have_marker(aliases) {
        aliases.to_vec()
    } else {
        mark_aliases(aliases)
    }
}

/// The select-list aliases, in order (the first match wins, as before).
fn select_aliases(select: &Select) -> Vec<(String, Expr)> {
    select
        .items
        .iter()
        .filter_map(|item| match item {
            SelectItem::Expr {
                expr,
                alias: Some(alias),
            } => Some((alias.clone(), expr.clone())),
            _ => None,
        })
        .collect()
}

/// Resolves aliases, avoiding names that `shadow` (a set of lowercase names
/// visible in a nested scope). `capture` holds the names defined by nested
/// scopes below the alias's own query; it is empty at the alias's own scope,
/// where its expression already resolves correctly, and grows as resolution
/// descends into a subquery.
fn resolve_aliases_scoped(
    pager: &mut Pager,
    expr: &Expr,
    aliases: &[(String, Expr)],
    shadow: &HashSet<String>,
    capture: &HashSet<String>,
) -> Result<Expr> {
    resolve_aliases_scoped_with(pager, expr, aliases, aliases, shadow, capture)
}

#[allow(clippy::too_many_lines)]
fn resolve_aliases_scoped_with(
    pager: &mut Pager,
    expr: &Expr,
    aliases: &[(String, Expr)],
    nested_aliases: &[(String, Expr)],
    shadow: &HashSet<String>,
    capture: &HashSet<String>,
) -> Result<Expr> {
    let recurse = |pager: &mut Pager, expr: &Expr| {
        resolve_aliases_scoped_with(pager, expr, aliases, nested_aliases, shadow, capture)
    };
    Ok(match expr {
        Expr::Column { table: None, name } => {
            if shadow.contains(&name.to_ascii_lowercase()) {
                expr.clone()
            } else {
                match aliases
                    .iter()
                    .find(|(alias, _)| alias.eq_ignore_ascii_case(name))
                {
                    // Substituting an expression whose own names resolve in a
                    // nested scope would change its meaning (name capture), so
                    // leave the alias reference alone there.
                    Some((_, alias_expr)) if !alias_captured(alias_expr, capture) => {
                        alias_expr.clone()
                    }
                    _ => expr.clone(),
                }
            }
        }
        Expr::Column { table: Some(_), .. }
        | Expr::Literal(_)
        | Expr::Parameter(_)
        | Expr::TriggerValue { .. } => expr.clone(),
        Expr::Unary { op, expr } => Expr::Unary {
            op: *op,
            expr: Box::new(recurse(pager, expr)?),
        },
        Expr::Binary { left, op, right } => Expr::Binary {
            left: Box::new(recurse(pager, left)?),
            op: *op,
            right: Box::new(recurse(pager, right)?),
        },
        Expr::Between {
            expr,
            low,
            high,
            not,
        } => Expr::Between {
            expr: Box::new(recurse(pager, expr)?),
            low: Box::new(recurse(pager, low)?),
            high: Box::new(recurse(pager, high)?),
            not: *not,
        },
        Expr::InList { expr, list, not } => Expr::InList {
            expr: Box::new(recurse(pager, expr)?),
            list: list
                .iter()
                .map(|item| recurse(pager, item))
                .collect::<Result<_>>()?,
            not: *not,
        },
        Expr::Function {
            name,
            args,
            distinct,
            order_by,
        } => Expr::Function {
            name: name.clone(),
            args: args
                .iter()
                .map(|arg| recurse(pager, arg))
                .collect::<Result<_>>()?,
            distinct: *distinct,
            order_by: order_by
                .iter()
                .map(|term| {
                    Ok(crate::sql::ast::OrderTerm {
                        expr: recurse(pager, &term.expr)?,
                        descending: term.descending,
                        nulls: term.nulls,
                    })
                })
                .collect::<Result<_>>()?,
        },
        Expr::Like {
            expr,
            pattern,
            escape,
        } => Expr::Like {
            expr: Box::new(recurse(pager, expr)?),
            pattern: Box::new(recurse(pager, pattern)?),
            escape: escape
                .as_ref()
                .map(|escape| recurse(pager, escape).map(Box::new))
                .transpose()?,
        },
        Expr::Parenthesized(expr) => Expr::Parenthesized(Box::new(recurse(pager, expr)?)),
        Expr::Cast { expr, type_name } => Expr::Cast {
            expr: Box::new(recurse(pager, expr)?),
            type_name: type_name.clone(),
        },
        Expr::Collate { expr, collation } => Expr::Collate {
            expr: Box::new(recurse(pager, expr)?),
            collation: collation.clone(),
        },
        Expr::Case {
            base,
            whens,
            else_expr,
        } => Expr::Case {
            base: base
                .as_ref()
                .map(|base| recurse(pager, base).map(Box::new))
                .transpose()?,
            whens: whens
                .iter()
                .map(|(when, then)| Ok((recurse(pager, when)?, recurse(pager, then)?)))
                .collect::<Result<_>>()?,
            else_expr: else_expr
                .as_ref()
                .map(|expr| recurse(pager, expr).map(Box::new))
                .transpose()?,
        },
        Expr::Raise { action, message } => Expr::Raise {
            action: *action,
            message: message
                .as_ref()
                .map(|message| recurse(pager, message).map(Box::new))
                .transpose()?,
        },
        Expr::Row(items) => Expr::Row(
            items
                .iter()
                .map(|item| recurse(pager, item))
                .collect::<Result<_>>()?,
        ),
        Expr::Window {
            function,
            filter,
            window,
        } => Expr::Window {
            function: Box::new(recurse(pager, function)?),
            filter: filter
                .as_ref()
                .map(|filter| recurse(pager, filter).map(Box::new))
                .transpose()?,
            window: resolve_window_aliases(
                pager,
                window,
                aliases,
                nested_aliases,
                shadow,
                capture,
            )?,
        },
        // `(SELECT x)` with no FROM is just `x`, so it can be inlined and its
        // column references resolved against the outer select. Keep the
        // parentheses so an integer result is not read as an ordinal.
        Expr::Subquery(query) => {
            if let Some(inner) = trivial_scalar_query(query) {
                Expr::Parenthesized(Box::new(recurse(pager, inner)?))
            } else {
                let nested = mark_aliases(nested_aliases);
                Expr::Subquery(Box::new(resolve_query_aliases(
                    pager, query, &nested, shadow, capture,
                )?))
            }
        }
        Expr::Exists { subquery, not } => {
            let nested = mark_aliases(nested_aliases);
            Expr::Exists {
                subquery: Box::new(resolve_query_aliases(
                    pager, subquery, &nested, shadow, capture,
                )?),
                not: *not,
            }
        }
        Expr::InSubquery {
            expr,
            subquery,
            not,
        } => {
            let nested = mark_aliases(nested_aliases);
            Expr::InSubquery {
                expr: Box::new(recurse(pager, expr)?),
                subquery: Box::new(resolve_query_aliases(
                    pager, subquery, &nested, shadow, capture,
                )?),
                not: *not,
            }
        }
        Expr::Filter { function, filter } => Expr::Filter {
            function: Box::new(recurse(pager, function)?),
            filter: Box::new(recurse(pager, filter)?),
        },
        Expr::InTable {
            expr,
            table,
            function_args,
            not,
        } => Expr::InTable {
            expr: Box::new(recurse(pager, expr)?),
            table: table.clone(),
            function_args: function_args
                .as_ref()
                .map(|args| {
                    args.iter()
                        .map(|arg| recurse(pager, arg))
                        .collect::<Result<Vec<_>>>()
                })
                .transpose()?,
            not: *not,
        },
    })
}

fn resolve_window_aliases(
    pager: &mut Pager,
    window: &WindowSpec,
    aliases: &[(String, Expr)],
    nested_aliases: &[(String, Expr)],
    shadow: &HashSet<String>,
    capture: &HashSet<String>,
) -> Result<WindowSpec> {
    let mut window = window.clone();
    for expr in &mut window.partition_by {
        *expr = resolve_aliases_scoped_with(
            pager,
            expr,
            aliases,
            nested_aliases,
            shadow,
            capture,
        )?;
    }
    for term in &mut window.order_by {
        term.expr = resolve_aliases_scoped_with(
            pager,
            &term.expr,
            aliases,
            nested_aliases,
            shadow,
            capture,
        )?;
    }
    if let Some(frame) = &mut window.frame {
        for bound in [&mut frame.start, &mut frame.end] {
            if let FrameBound::Preceding(expr) | FrameBound::Following(expr) = bound {
                **expr = resolve_aliases_scoped_with(
                    pager,
                    expr,
                    aliases,
                    nested_aliases,
                    shadow,
                    capture,
                )?;
            }
        }
    }
    Ok(window)
}

/// Resolves aliases inside a subquery. Its own FROM columns and select-list
/// aliases shadow the enclosing select's aliases. LIMIT and OFFSET are left
/// alone: SQLite does not resolve outer names there.
fn resolve_query_aliases(
    pager: &mut Pager,
    query: &Query,
    aliases: &[(String, Expr)],
    shadow: &HashSet<String>,
    capture: &HashSet<String>,
) -> Result<Query> {
    Ok(match query {
        Query::Select(select) => {
            Query::Select(resolve_select_aliases(pager, select, aliases, shadow, capture)?)
        }
        Query::Compound(compound) => {
            let mut compound = compound.clone();
            let mut inner = shadow.clone();
            let mut inner_capture = capture.clone();
            if let Some(columns) = query_column_names_in(pager, query, &HashMap::new()) {
                let lowered = columns.into_iter().map(|name| name.to_ascii_lowercase());
                inner.extend(lowered.clone());
                inner_capture.extend(lowered);
            }
            if let Some(with) = &mut compound.with {
                let cte_aliases = from_subquery_aliases(aliases);
                for cte in &mut with.ctes {
                    *cte.body = resolve_query_aliases(
                        pager,
                        &cte.body,
                        &cte_aliases,
                        &inner,
                        &inner_capture,
                    )?;
                }
            }
            for part in &mut compound.parts {
                *part = resolve_select_aliases(pager, part, aliases, shadow, capture)?;
            }
            for term in &mut compound.order_by {
                term.expr = resolve_aliases_scoped(
                    pager,
                    &term.expr,
                    aliases,
                    &inner,
                    &inner_capture,
                )?;
            }
            Query::Compound(compound)
        }
    })
}


/// Resolves aliases inside a recursive CTE's initial/term queries and its
/// ORDER BY, extending the recursive scope with the CTE column names.
fn resolve_recursive_cte_aliases(
    pager: &mut Pager,
    cte: &mut RecursiveCte,
    aliases: &[(String, Expr)],
    shadow: &HashSet<String>,
    capture: &HashSet<String>,
) -> Result<()> {
    let nested = from_subquery_aliases(aliases);
    *cte.initial = resolve_query_aliases(pager, &cte.initial, &nested, shadow, capture)?;
    let mut recursive = shadow.clone();
    let mut recursive_capture = capture.clone();
    if let Some(columns) = query_column_names(pager, &cte.initial) {
        let lowered = columns
            .into_iter()
            .map(|name| name.to_ascii_lowercase())
            .collect::<Vec<_>>();
        recursive.extend(lowered.iter().cloned());
        recursive_capture.extend(lowered);
    }
    *cte.term = resolve_query_aliases(
        pager,
        &cte.term,
        &nested,
        &recursive,
        &recursive_capture,
    )?;
    for term in &mut cte.order_by {
        term.expr = resolve_aliases_scoped(
            pager,
            &term.expr,
            aliases,
            &recursive,
            &recursive_capture,
        )?;
    }
    Ok(())
}


/// Resolves aliases in each select-list expression, synthesizing an output
/// alias when a bare column was rewritten by alias substitution.
fn resolve_select_item_aliases(
    pager: &mut Pager,
    items: &mut [SelectItem],
    aliases: &[(String, Expr)],
    scope: &HashSet<String>,
    capture: &HashSet<String>,
) -> Result<()> {
    for item in items {
        if let SelectItem::Expr { expr, alias } = item {
            let original_name = match expr {
                Expr::Column { table: None, name } => Some(name.clone()),
                _ => None,
            };
            let resolved = resolve_aliases_scoped(pager, expr, aliases, scope, capture)?;
            if alias.is_none() && original_name.is_some() && resolved != *expr {
                *alias = original_name;
            }
            *expr = resolved;
        }
    }
    Ok(())
}

fn resolve_select_aliases(
    pager: &mut Pager,
    select: &Select,
    aliases: &[(String, Expr)],
    shadow: &HashSet<String>,
    capture: &HashSet<String>,
) -> Result<Select> {
    let mut select = select.clone();
    let Some(names) = select_from_names(pager, &select) else {
        // A FROM source whose columns cannot be known statically: leave the
        // subquery untouched rather than risk substituting a shadowed name.
        return Ok(select);
    };
    // Select-list aliases are visible in WHERE / GROUP BY / HAVING / ORDER BY
    // of their own query, but not in its select list or FROM clause.
    let mut from_scope = shadow.clone();
    from_scope.extend(names.clone());
    let mut clause_scope = from_scope.clone();
    let mut from_capture = capture.clone();
    from_capture.extend(names);
    // Table names only matter for capture: an alias expression qualified by a
    // table name must not be substituted under a nested table of that name.
    // They are not bare column names, so they do not shadow the alias target.
    from_capture.extend(select_table_names(&select));
    let mut clause_capture = from_capture.clone();
    for item in &select.items {
        if let SelectItem::Expr {
            alias: Some(alias), ..
        } = item
        {
            let alias = alias.to_ascii_lowercase();
            clause_scope.insert(alias.clone());
            clause_capture.insert(alias);
        }
    }
    if let Some(with) = &mut select.with {
        let cte_aliases = from_subquery_aliases(aliases);
        for cte in &mut with.ctes {
            *cte.body = resolve_query_aliases(
                pager,
                &cte.body,
                &cte_aliases,
                shadow,
                capture,
            )?;
        }
    }
    for table in &mut select.from {
        if let Some(on) = &mut table.on {
            *on = resolve_aliases_scoped(pager, on, aliases, &from_scope, &from_capture)?;
        }
        match &mut table.source {
            // A FROM subquery cannot see its siblings (no LATERAL), only the
            // enclosing scopes. A view body is resolved on its own.
            TableSource::Subquery(query) => {
                if table.is_view {
                    let empty = HashSet::new();
                    **query =
                        resolve_query_aliases(pager, query, &[], &empty, &empty)?;
                } else {
                    let nested = from_subquery_aliases(aliases);
                    **query =
                        resolve_query_aliases(pager, query, &nested, shadow, capture)?;
                }
            }
            TableSource::RecursiveCte(cte) => {
                resolve_recursive_cte_aliases(
                    pager, cte, aliases, shadow, capture,
                )?;
            }
            TableSource::Table(_) | TableSource::CteRef(_) => {}
            TableSource::Function { args, .. } | TableSource::TableValuedFunction { args, .. } => {
                for arg in args {
                    *arg = resolve_aliases_scoped(pager, arg, aliases, shadow, capture)?;
                }
            }
            TableSource::Join(tables) => {
                for table in tables {
                    if let Some(on) = &mut table.on {
                        *on = resolve_aliases_scoped(
                            pager,
                            on,
                            aliases,
                            &from_scope,
                            &from_capture,
                        )?;
                    }
                }
            }
        }
    }
    resolve_select_item_aliases(
        pager,
        &mut select.items,
        aliases,
        &from_scope,
        &from_capture,
    )?;
    resolve_select_clause_aliases(
        pager,
        &mut select,
        aliases,
        &clause_scope,
        &clause_capture,
    )?;
    Ok(select)
}

/// Resolves aliases in WHERE/GROUP BY/HAVING/WINDOW/ORDER BY clauses.
fn resolve_select_clause_aliases(
    pager: &mut Pager,
    select: &mut Select,
    aliases: &[(String, Expr)],
    scope: &HashSet<String>,
    capture: &HashSet<String>,
) -> Result<()> {
    if let Some(filter) = &mut select.filter {
        *filter = resolve_aliases_scoped(pager, filter, aliases, scope, capture)?;
    }
    for group in &mut select.group_by {
        *group = resolve_aliases_scoped(pager, group, aliases, scope, capture)?;
    }
    if let Some(having) = &mut select.having {
        *having = resolve_aliases_scoped(pager, having, aliases, scope, capture)?;
    }
    for def in &mut select.window_defs {
        def.spec = resolve_window_aliases(pager, &def.spec, aliases, aliases, scope, capture)?;
    }
    for term in &mut select.order_by {
        term.expr = resolve_aliases_scoped(pager, &term.expr, aliases, scope, capture)?;
    }
    Ok(())
}

/// Whether substituting `expr` inside a nested scope could be captured: one
/// of its names resolves there, or it contains a subquery of its own.
fn alias_captured(expr: &Expr, shadow: &HashSet<String>) -> bool {
    if shadow.is_empty() {
        return false;
    }
    let recurse = |expr: &Expr| alias_captured(expr, shadow);
    match expr {
        Expr::Column { table, name } => match table {
            Some(table) => shadow.contains(&table.to_ascii_lowercase()),
            None => shadow.contains(&name.to_ascii_lowercase()),
        },
        Expr::Literal(_) | Expr::Parameter(_) | Expr::TriggerValue { .. } => false,
        // A nested subquery brings its own scope, which this check cannot see.
        Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. } => true,
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => recurse(expr),
        Expr::Binary { left, right, .. } => recurse(left) || recurse(right),
        Expr::Between {
            expr, low, high, ..
        } => recurse(expr) || recurse(low) || recurse(high),
        Expr::InList { expr, list, .. } => recurse(expr) || list.iter().any(&recurse),
        Expr::Function { args, order_by, .. } => {
            args.iter().any(&recurse) || order_by.iter().any(|term| recurse(&term.expr))
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => recurse(expr) || recurse(pattern) || escape.as_deref().is_some_and(recurse),
        Expr::Row(items) => items.iter().any(&recurse),
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            base.as_deref().is_some_and(recurse)
                || whens
                    .iter()
                    .any(|(when, then)| recurse(when) || recurse(then))
                || else_expr.as_deref().is_some_and(recurse)
        }
        Expr::Raise { message, .. } => message.as_deref().is_some_and(recurse),
        Expr::Window {
            function,
            filter,
            window,
        } => {
            recurse(function)
                || filter.as_deref().is_some_and(recurse)
                || window.partition_by.iter().any(&recurse)
                || window.order_by.iter().any(|term| recurse(&term.expr))
                || window.frame.as_ref().is_some_and(|frame| {
                    [&frame.start, &frame.end]
                        .into_iter()
                        .any(|bound| match bound {
                            FrameBound::Preceding(expr) | FrameBound::Following(expr) => {
                                recurse(expr)
                            }
                            FrameBound::UnboundedPreceding
                            | FrameBound::CurrentRow
                            | FrameBound::UnboundedFollowing => false,
                        })
                })
        }
        Expr::Filter { function, filter } => recurse(function) || recurse(filter),
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            recurse(expr)
                || function_args
                    .as_ref()
                    .is_some_and(|args| args.iter().any(&recurse))
        }
    }
}

/// Lowercase FROM column names (and rowid names) that shadow an enclosing
/// alias inside `select`.
fn select_from_names(pager: &mut Pager, select: &Select) -> Option<HashSet<String>> {
    let ctes = select_cte_columns(pager, select);
    let mut names = HashSet::new();
    for table in &select.from {
        names.extend(
            table_ref_column_names_in(pager, table, &ctes)?
                .into_iter()
                .map(|name| name.to_ascii_lowercase()),
        );
    }
    if !select.from.is_empty() {
        for rowid in ["rowid", "_rowid_", "oid"] {
            names.insert(rowid.to_owned());
        }
    }
    Some(names)
}

/// Lowercase table qualifiers visible in `select`'s FROM clause.
fn select_table_names(select: &Select) -> HashSet<String> {
    let mut names = HashSet::new();
    for table in &select.from {
        let name = table.display_name();
        if !name.is_empty() {
            names.insert(name.to_ascii_lowercase());
        }
    }
    names
}

/// Column names of local CTEs in a SELECT's WITH clause, in declaration order.
fn select_cte_columns(pager: &mut Pager, select: &Select) -> HashMap<String, Vec<String>> {
    let mut columns = HashMap::new();
    if let Some(with) = &select.with {
        for cte in &with.ctes {
            let names = if cte.columns.is_empty() {
                query_column_names_in(pager, &cte.body, &columns)
            } else {
                Some(cte.columns.clone())
            };
            if let Some(names) = names {
                columns.insert(cte.name.to_ascii_lowercase(), names);
            }
        }
    }
    columns
}

/// The column names a FROM item exposes, or `None` when they cannot be known
/// without executing it.
fn table_ref_column_names_in(
    pager: &mut Pager,
    table_ref: &TableRef,
    ctes: &HashMap<String, Vec<String>>,
) -> Option<Vec<String>> {
    let mut columns = match &table_ref.source {
        TableSource::Table(name) => {
            if name.eq_ignore_ascii_case("sqlite_schema")
                || name.eq_ignore_ascii_case("sqlite_master")
            {
                ["type", "name", "tbl_name", "rootpage", "sql"]
                    .map(str::to_owned)
                    .to_vec()
            } else {
                pager
                    .table_def(name)
                    .ok()??
                    .columns
                    .iter()
                    .map(|column| column.name.clone())
                    .collect()
            }
        }
        TableSource::Subquery(query) => query_column_names(pager, query)?,
        TableSource::RecursiveCte(cte) => {
            if cte.columns.is_empty() {
                query_column_names(pager, &cte.initial)?
            } else {
                cte.columns.clone()
            }
        }
        TableSource::Join(tables) => {
            let mut names = Vec::new();
            for table in tables {
                names.extend(table_ref_column_names_in(pager, table, ctes)?);
            }
            names
        }
        TableSource::Function { name, .. } | TableSource::TableValuedFunction { name, .. } => {
            table_function_columns(name)?
        }
        TableSource::CteRef(name) => ctes.get(&name.to_ascii_lowercase())?.clone(),
    };
    for (index, alias) in table_ref.column_aliases.iter().enumerate() {
        if index < columns.len() {
            columns[index].clone_from(alias);
        } else {
            columns.push(alias.clone());
        }
    }
    Some(columns)
}

fn table_function_columns(name: &str) -> Option<Vec<String>> {
    let lower = name.to_ascii_lowercase();
    if let Some(base) = lower.strip_prefix("pragma_") {
        let cols: &[&str] = match base {
            "table_info" => &["cid", "name", "type", "notnull", "dflt_value", "pk"],
            "table_xinfo" => &["cid", "name", "type", "notnull", "dflt_value", "pk", "hidden"],
            "index_list" => &["seq", "name", "unique", "origin", "partial"],
            "index_info" => &["seqno", "cid", "name"],
            "index_xinfo" => &["seqno", "cid", "name", "desc", "coll", "key"],
            "foreign_key_list" | "foreign_key_check" => {
                &["id", "seq", "table", "from", "to", "on_update", "on_delete", "match"]
            }
            "database_list" => &["seq", "name", "file"],
            "collation_list" => &["seq", "name"],
            "function_list" => &["name", "builtin", "type", "enc", "narg", "flags"],
            "module_list" | "pragma_list" => &["name"],
            "compile_options" => &["compile_options"],
            "integrity_check" => &["integrity_check"],
            "quick_check" => &["quick_check"],
            "wal_checkpoint" => &["busy", "log", "checkpointed"],
            "table_list" => &["schema", "name", "type", "ncol", "wr", "strict"],
            _ => return None,
        };
        return Some(cols.iter().map(|c| (*c).to_owned()).collect());
    }
    let cols: &[&str] = match lower.as_str() {
        "json_each" | "json_tree" => &[
            "key", "value", "type", "atom", "id", "parent", "fullkey", "path", "json", "root",
        ],
        "generate_series" => &["value", "start", "stop", "step"],
        _ => return None,
    };
    Some(cols.iter().map(|c| (*c).to_owned()).collect())
}

/// Output column names of a query, when they can be known statically.
fn query_column_names(pager: &mut Pager, query: &Query) -> Option<Vec<String>> {
    let empty = HashMap::new();
    query_column_names_in(pager, query, &empty)
}

fn query_column_names_in(
    pager: &mut Pager,
    query: &Query,
    outer_ctes: &HashMap<String, Vec<String>>,
) -> Option<Vec<String>> {
    match query {
        Query::Select(select) => select_column_names_in(pager, select, outer_ctes),
        Query::Compound(compound) => {
            let mut ctes = outer_ctes.clone();
            if let Some(with) = &compound.with {
                for cte in &with.ctes {
                    let names = if cte.columns.is_empty() {
                        query_column_names_in(pager, &cte.body, &ctes)
                    } else {
                        Some(cte.columns.clone())
                    };
                    if let Some(names) = names {
                        ctes.insert(cte.name.to_ascii_lowercase(), names);
                    }
                }
            }
            let first = compound.parts.first()?;
            select_column_names_in(pager, first, &ctes)
        }
    }
}

fn select_column_names_in(
    pager: &mut Pager,
    select: &Select,
    outer_ctes: &HashMap<String, Vec<String>>,
) -> Option<Vec<String>> {
    let mut ctes = outer_ctes.clone();
    ctes.extend(select_cte_columns(pager, select));
    let mut columns = Vec::new();
    for item in &select.items {
        match item {
            SelectItem::Wildcard(_) => {
                for table in &select.from {
                    columns.extend(table_ref_column_names_in(pager, table, &ctes)?);
                }
            }
            SelectItem::Expr { expr, alias } => {
                columns.push(alias.clone().unwrap_or_else(|| output_name(expr)));
            }
        }
    }
    Some(columns)
}

/// Resolves select-list aliases in a WHERE clause.
///
/// Unlike GROUP BY, HAVING and ORDER BY, WHERE prefers a real column over a
/// select alias of the same name, so aliases shadowed by a column in the FROM
/// scope are left out of the alias scope (including inside inlined
/// subqueries).
pub(in crate::exec) fn resolve_where_aliases(
    pager: &mut Pager,
    expr: &Expr,
    select: &Select,
    tables: &[SourceTable],
) -> Result<Expr> {
    let shadowed: Vec<&str> = select
        .items
        .iter()
        .filter_map(|item| match item {
            SelectItem::Expr {
                alias: Some(alias), ..
            } if scope_has_column(tables, alias) => Some(alias.as_str()),
            _ => None,
        })
        .collect();
    if shadowed.is_empty() {
        return resolve_aliases(pager, expr, select);
    }
    let mut scope = select.clone();
    scope.items.retain(|item| match item {
        SelectItem::Expr {
            alias: Some(alias), ..
        } => !shadowed
            .iter()
            .any(|shadowed| shadowed.eq_ignore_ascii_case(alias)),
        _ => true,
    });
    resolve_aliases(pager, expr, &scope)
}

/// Whether an unqualified name resolves to a column in `tables`.
pub(in crate::exec) fn scope_has_column(tables: &[SourceTable], name: &str) -> bool {
    tables.iter().any(|table| {
        (0..table.columns.len())
            .any(|index| table.is_visible(index) && table.columns[index].eq_ignore_ascii_case(name))
    }) || (eval::is_rowid_name(name) && !tables.is_empty())
}

/// Output column names, expanding wildcards.
pub(in crate::exec) fn output_columns(source: &Source, select: &Select) -> Result<Vec<String>> {
    let mut columns = Vec::new();
    for item in &select.items {
        match item {
            SelectItem::Wildcard(qualifier) => {
                if source.tables.is_empty() && qualifier.is_none() {
                    return Err(Error::Syntax {
                        message: "no tables specified".to_owned(),
                        offset: 0,
                    });
                }
                for (table, column) in wildcard_columns(&source.tables, qualifier.as_deref())? {
                    columns.push(source.tables[table].columns[column].clone());
                }
            }
            SelectItem::Expr { expr, alias } => {
                columns.push(alias.clone().unwrap_or_else(|| output_name(expr)));
            }
        }
    }
    Ok(columns)
}

/// Metadata for each output column, parallel to [`output_columns`].
pub(in crate::exec) fn output_column_metas(
    source: &Source,
    select: &Select,
    outer: Option<&RowContext<'_>>,
) -> Vec<ColumnMeta> {
    let scope = metadata_scope(&source.tables);
    let context = RowContext::nested(&scope, outer);
    let mut metas = Vec::new();
    for item in &select.items {
        match item {
            SelectItem::Wildcard(qualifier) => {
                let Ok(columns) = wildcard_columns(&source.tables, qualifier.as_deref()) else {
                    continue;
                };
                for (table, index) in columns {
                    let table = &source.tables[table];
                    metas.push(ColumnMeta {
                        affinity: table.affinities.get(index).copied(),
                        collation: table.collations.get(index).copied(),
                        type_name: table
                            .types
                            .get(index)
                            .cloned()
                            .flatten()
                            .unwrap_or_else(|| "BLOB".to_owned()),
                    });
                }
            }
            SelectItem::Expr { expr, .. } => {
                let affinity = eval::expression_affinity(expr, &context).or_else(|| match expr {
                    Expr::Cast { type_name, .. } => Some(Affinity::of_type(Some(type_name))),
                    _ => None,
                });
                metas.push(ColumnMeta {
                    affinity,
                    collation: Some(eval::sort_collation(expr, &context)),
                    type_name: expression_type_name(expr, &source.tables),
                });
            }
        }
    }
    metas
}

/// The declared type name SQLite reports for an expression in a view.
///
/// A bare column carries its source column's declared type, defaulting to
/// `BLOB` when the column was not typed; a CAST reports its target affinity's
/// canonical name; every other expression has no declared type.
fn expression_type_name(expr: &Expr, tables: &[SourceTable]) -> String {
    match expr {
        Expr::Column { table, name } => {
            for source in tables {
                if table
                    .as_deref()
                    .is_some_and(|qualifier| !source.name.eq_ignore_ascii_case(qualifier))
                {
                    continue;
                }
                let Some(index) = source
                    .columns
                    .iter()
                    .enumerate()
                    .position(|(index, column)| {
                        !source.hidden.get(index).copied().unwrap_or(false)
                            && column.eq_ignore_ascii_case(name)
                    })
                else {
                    continue;
                };
                return source
                    .types
                    .get(index)
                    .cloned()
                    .flatten()
                    .unwrap_or_else(|| "BLOB".to_owned());
            }
            "BLOB".to_owned()
        }
        Expr::Cast { type_name, .. } => match Affinity::of_type(Some(type_name)) {
            Affinity::Text => "TEXT".to_owned(),
            Affinity::Numeric => "NUM".to_owned(),
            Affinity::Integer => "INT".to_owned(),
            Affinity::Real => "REAL".to_owned(),
            Affinity::Blob => "BLOB".to_owned(),
        },
        Expr::Parenthesized(inner) | Expr::Collate { expr: inner, .. } => {
            expression_type_name(inner, tables)
        }
        _ => String::new(),
    }
}

/// The name SQLite gives an output column.
pub(in crate::exec) fn output_name(expr: &Expr) -> String {
    match expr {
        Expr::Column { name, .. } => name.clone(),
        _ => expr.to_string(),
    }
}
