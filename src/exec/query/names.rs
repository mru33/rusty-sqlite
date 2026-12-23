#[allow(clippy::wildcard_imports)]
use super::*;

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
    let mut columns = Vec::new();
    for index in table_indices {
        let table = &tables[index];
        for column in 0..table.columns.len() {
            if table.is_visible(column) {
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
        TableSource::Function { args, .. } => {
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
        Expr::Function { args, .. } => {
            for arg in args {
                visit_expr(arg, visit);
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

/// Replaces select-list aliases inside a window specification.
fn resolve_window_aliases(window: &WindowSpec, select: &Select) -> Result<WindowSpec> {
    let mut window = window.clone();
    window.partition_by = window
        .partition_by
        .iter()
        .map(|expr| resolve_aliases(expr, select))
        .collect::<Result<_>>()?;
    for term in &mut window.order_by {
        term.expr = resolve_aliases(&term.expr, select)?;
    }
    if let Some(frame) = &mut window.frame {
        for bound in [&mut frame.start, &mut frame.end] {
            match bound {
                FrameBound::Preceding(expr) | FrameBound::Following(expr) => {
                    **expr = resolve_aliases(expr, select)?;
                }
                FrameBound::UnboundedPreceding
                | FrameBound::CurrentRow
                | FrameBound::UnboundedFollowing => {}
            }
        }
    }
    Ok(window)
}

/// Replaces references to select-list aliases with their expressions.
#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn resolve_aliases(expr: &Expr, select: &Select) -> Result<Expr> {
    Ok(match expr {
        Expr::Column { table: None, name } => {
            let mut resolved = None;
            for item in &select.items {
                if let SelectItem::Expr {
                    expr,
                    alias: Some(alias),
                } = item
                    && alias.eq_ignore_ascii_case(name)
                {
                    resolved = Some(expr.clone());
                    break;
                }
            }
            resolved.unwrap_or_else(|| expr.clone())
        }
        Expr::Unary { op, expr } => Expr::Unary {
            op: *op,
            expr: Box::new(resolve_aliases(expr, select)?),
        },
        Expr::Binary { left, op, right } => Expr::Binary {
            left: Box::new(resolve_aliases(left, select)?),
            op: *op,
            right: Box::new(resolve_aliases(right, select)?),
        },
        Expr::Between {
            expr,
            low,
            high,
            not,
        } => Expr::Between {
            expr: Box::new(resolve_aliases(expr, select)?),
            low: Box::new(resolve_aliases(low, select)?),
            high: Box::new(resolve_aliases(high, select)?),
            not: *not,
        },
        Expr::InList { expr, list, not } => Expr::InList {
            expr: Box::new(resolve_aliases(expr, select)?),
            list: list
                .iter()
                .map(|item| resolve_aliases(item, select))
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
                .map(|arg| resolve_aliases(arg, select))
                .collect::<Result<_>>()?,
            distinct: *distinct,
            order_by: order_by.clone(),
        },
        Expr::Like {
            expr,
            pattern,
            escape,
        } => Expr::Like {
            expr: Box::new(resolve_aliases(expr, select)?),
            pattern: Box::new(resolve_aliases(pattern, select)?),
            escape: escape
                .as_ref()
                .map(|escape| resolve_aliases(escape, select).map(Box::new))
                .transpose()?,
        },
        Expr::Parenthesized(expr) => Expr::Parenthesized(Box::new(resolve_aliases(expr, select)?)),
        Expr::Cast { expr, type_name } => Expr::Cast {
            expr: Box::new(resolve_aliases(expr, select)?),
            type_name: type_name.clone(),
        },
        Expr::Collate { expr, collation } => Expr::Collate {
            expr: Box::new(resolve_aliases(expr, select)?),
            collation: collation.clone(),
        },
        Expr::Case {
            base,
            whens,
            else_expr,
        } => Expr::Case {
            base: base
                .as_ref()
                .map(|base| resolve_aliases(base, select).map(Box::new))
                .transpose()?,
            whens: whens
                .iter()
                .map(|(when, then)| {
                    Ok((
                        resolve_aliases(when, select)?,
                        resolve_aliases(then, select)?,
                    ))
                })
                .collect::<Result<_>>()?,
            else_expr: else_expr
                .as_ref()
                .map(|expr| resolve_aliases(expr, select).map(Box::new))
                .transpose()?,
        },
        Expr::InSubquery {
            expr,
            subquery,
            not,
        } => Expr::InSubquery {
            expr: Box::new(resolve_aliases(expr, select)?),
            subquery: subquery.clone(),
            not: *not,
        },
        Expr::Raise { action, message } => Expr::Raise {
            action: *action,
            message: message
                .as_ref()
                .map(|message| resolve_aliases(message, select).map(Box::new))
                .transpose()?,
        },
        Expr::Subquery(query) => match trivial_scalar_query(query) {
            // `(SELECT x)` with no FROM is just `x`, so it can be inlined and
            // its column references resolved against the outer select. Keep
            // the parentheses so an integer result is not read as an ordinal.
            Some(inner) => Expr::Parenthesized(Box::new(resolve_aliases(inner, select)?)),
            None => Expr::Subquery(query.clone()),
        },
        Expr::Window {
            function,
            filter,
            window,
        } => Expr::Window {
            function: Box::new(resolve_aliases(function, select)?),
            filter: filter
                .as_ref()
                .map(|filter| resolve_aliases(filter, select).map(Box::new))
                .transpose()?,
            window: resolve_window_aliases(window, select)?,
        },
        Expr::Filter { function, filter } => Expr::Filter {
            function: Box::new(resolve_aliases(function, select)?),
            filter: Box::new(resolve_aliases(filter, select)?),
        },
        Expr::InTable {
            expr,
            table,
            function_args,
            not,
        } => Expr::InTable {
            expr: Box::new(resolve_aliases(expr, select)?),
            table: table.clone(),
            function_args: function_args
                .as_ref()
                .map(|args| {
                    args.iter()
                        .map(|arg| resolve_aliases(arg, select))
                        .collect::<Result<Vec<_>>>()
                })
                .transpose()?,
            not: *not,
        },
        Expr::Column { table: Some(_), .. }
        | Expr::Exists { .. }
        | Expr::Row(_)
        | Expr::TriggerValue { .. }
        | Expr::Parameter(_)
        | Expr::Literal(_) => expr.clone(),
    })
}

/// Resolves select-list aliases in a WHERE clause.
///
/// Unlike GROUP BY, HAVING and ORDER BY, WHERE prefers a real column over a
/// select alias of the same name, so aliases shadowed by a column in the FROM
/// scope are left out of the alias scope (including inside inlined
/// subqueries).
pub(in crate::exec) fn resolve_where_aliases(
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
        return resolve_aliases(expr, select);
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
    resolve_aliases(expr, &scope)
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
                    });
                }
            }
            SelectItem::Expr { expr, .. } => metas.push(ColumnMeta {
                affinity: eval::expression_affinity(expr, &context),
                collation: Some(eval::sort_collation(expr, &context)),
            }),
        }
    }
    metas
}

/// The name SQLite gives an output column.
pub(in crate::exec) fn output_name(expr: &Expr) -> String {
    match expr {
        Expr::Column { name, .. } => name.clone(),
        _ => expr.to_string(),
    }
}
