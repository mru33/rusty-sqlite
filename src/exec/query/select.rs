#[allow(clippy::wildcard_imports)]
use super::*;

use crate::exec::batch::Batch;
use crate::sql::ast::NullsOrder;

pub(in crate::exec) fn execute_select(pager: &mut Pager, select: &Select) -> Result<QueryResult> {
    execute_select_with_outer(pager, select, None)
}

pub(in crate::exec) fn execute_select_with_outer(
    pager: &mut Pager,
    select: &Select,
    outer: Option<&RowContext<'_>>,
) -> Result<QueryResult> {
    if outer.is_some() {
        return execute_select_inner(pager, select, outer);
    }
    // A FROM subquery also runs without an outer scope: keep the enclosing
    // statement's cache instead of throwing it away. Only the outermost
    // SELECT owns (and clears) it.
    let owns_cache = SUBQUERY_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.is_none() {
            *cache = Some(HashMap::new());
            true
        } else {
            false
        }
    });
    let result = execute_select_inner(pager, select, outer);
    if owns_cache {
        SUBQUERY_CACHE.with(|cache| *cache.borrow_mut() = None);
    }
    result
}

/// Runs a SELECT, keeping each output column's collation and affinity.
///
/// The vectorized path only reports rows, so this always uses the scalar path
/// when the metadata matters (derived tables and views).
pub(in crate::exec) fn execute_select_output(
    pager: &mut Pager,
    select: &Select,
    outer: Option<&RowContext<'_>>,
) -> Result<SelectOutput> {
    if outer.is_some() {
        return execute_select_scalar(pager, select, outer);
    }
    let owns_cache = SUBQUERY_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.is_none() {
            *cache = Some(HashMap::new());
            true
        } else {
            false
        }
    });
    let result = execute_select_scalar(pager, select, outer);
    if owns_cache {
        SUBQUERY_CACHE.with(|cache| *cache.borrow_mut() = None);
    }
    result
}

pub(in crate::exec) fn execute_select_inner(
    pager: &mut Pager,
    select: &Select,
    outer: Option<&RowContext<'_>>,
) -> Result<QueryResult> {
    check_join_tables(&select.from)?;
    if outer.is_none()
        && vector_enabled()
        && let Some(result) = try_vector_select(pager, select)?
    {
        return Ok(result);
    }
    Ok(execute_select_scalar(pager, select, outer)?.result)
}

/// Evaluates a `VALUES` term: one row per expression list, with the columns
/// named `column1`, `column2`, ...
fn execute_values_rows(
    pager: &mut Pager,
    rows: &[Vec<Expr>],
    outer: Option<&RowContext<'_>>,
) -> Result<SelectOutput> {
    let width = rows.first().map_or(0, Vec::len);
    let scope: Vec<TableRow<'_>> = Vec::new();
    let context = RowContext::nested(&scope, outer);
    let mut result_rows = Vec::with_capacity(rows.len());
    for row in rows {
        if row.len() != width {
            return Err(Error::Message(
                "all VALUES must have the same number of terms".to_owned(),
            ));
        }
        let mut values = Vec::with_capacity(width);
        for expr in row {
            let mut hooks = ExecutorHooks { pager: &mut *pager };
            values.push(eval::eval_with(expr, &context, &mut hooks)?);
        }
        result_rows.push(values);
    }
    let columns = (1..=width).map(|index| format!("column{index}")).collect();
    Ok(SelectOutput {
        result: QueryResult {
            columns,
            rows: result_rows,
        },
        columns: vec![ColumnMeta::default(); width],
    })
}

/// Runs a query body, returning its result.
pub(in crate::exec) fn execute_query(pager: &mut Pager, query: &Query) -> Result<QueryResult> {
    match query {
        Query::Select(select) => execute_select(pager, select),
        Query::Compound(compound) => execute_compound(pager, compound),
    }
}

/// Whether the vectorized path is allowed (the `RUSTY_VECTOR` environment
/// variable can turn it off with `RUSTY_VECTOR=off`).
pub(in crate::exec) fn vector_enabled() -> bool {
    vector_switch(std::env::var("RUSTY_VECTOR").ok().as_deref())
}

pub(in crate::exec) fn vector_switch(value: Option<&str>) -> bool {
    !value.is_some_and(|value| value.eq_ignore_ascii_case("off"))
}

fn preflight_empty_select_subqueries(
    pager: &mut Pager,
    select: &Select,
    source: &Source,
    outer: Option<&RowContext<'_>>,
) -> Result<()> {
    let null_rows: Vec<Vec<Value>> = source
        .tables
        .iter()
        .map(|t| vec![Value::Null; t.columns.len()])
        .collect();
    let scope: Vec<TableRow<'_>> = source
        .tables
        .iter()
        .zip(&null_rows)
        .map(|(t, values)| TableRow {
            name: &t.name,
            columns: &t.columns,
            values,
            collations: &t.collations,
            affinities: &t.affinities,
            rowid: None,
            has_rowid: t.has_rowid,
            hidden: &t.hidden,
            merged: vec![None; t.columns.len()],
            aux: None,
        })
        .collect();
    let context = RowContext::nested(&scope, outer);

    for item in &select.items {
        if let SelectItem::Expr { expr, .. } = item {
            let mut hooks = ExecutorHooks { pager };
            let _ = eval::eval_with(expr, &context, &mut hooks)?;
        }
    }
    if let Some(filter) = &select.filter {
        let mut hooks = ExecutorHooks { pager };
        let _ = eval::eval_with(filter, &context, &mut hooks)?;
    }
    for group in &select.group_by {
        let mut hooks = ExecutorHooks { pager };
        let _ = eval::eval_with(group, &context, &mut hooks)?;
    }
    if let Some(having) = &select.having {
        let mut hooks = ExecutorHooks { pager };
        let _ = eval::eval_with(having, &context, &mut hooks)?;
    }
    for term in &select.order_by {
        let mut hooks = ExecutorHooks { pager };
        let _ = eval::eval_with(&term.expr, &context, &mut hooks)?;
    }
    if let Some(limit) = &select.limit {
        let mut hooks = ExecutorHooks { pager };
        let _ = eval::eval_with(limit, &context, &mut hooks)?;
    }
    if let Some(offset) = &select.offset {
        let mut hooks = ExecutorHooks { pager };
        let _ = eval::eval_with(offset, &context, &mut hooks)?;
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn execute_select_scalar(
    pager: &mut Pager,
    select: &Select,
    outer: Option<&RowContext<'_>>,
) -> Result<SelectOutput> {
    if let Some(rows) = &select.values {
        if select.with.is_some() {
            let mut q = Query::Select(select.clone());
            crate::exec::executor::resolve_query_ctes(&mut q)?;
            if let Query::Select(resolved) = q {
                return execute_values_rows(
                    pager,
                    resolved.values.as_deref().unwrap_or(rows),
                    outer,
                );
            }
        }
        return execute_values_rows(pager, rows, outer);
    }
    let mut select = select.clone();
    normalize_select(pager, &mut select)?;
    // Select-list aliases are visible in GROUP BY, HAVING and ORDER BY (a
    // SQLite extension), including from inside a subquery.
    let alias_scope = select.clone();
    for group in &mut select.group_by {
        *group = resolve_aliases(pager, group, &alias_scope)?;
    }
    if let Some(having) = &mut select.having {
        *having = resolve_aliases(pager, having, &alias_scope)?;
    }
    for term in &mut select.order_by {
        term.expr = resolve_aliases(pager, &term.expr, &alias_scope)?;
    }
    let select = &select;

    validate_select_windows(select)?;

    // The FROM clause is loaded before WHERE aliases are resolved: a real
    // column always wins over a select alias in WHERE, so the alias needs to
    // know which column names the FROM scope actually exposes.
    //
    // LIMIT/OFFSET are evaluated once here: a plain scan over a recursive CTE
    // can stop the recursion once it has enough rows, exactly as SQLite does.
    let (limit, offset) = row_limits(pager, select)?;
    let row_cap = if outer_cap_applies(select) {
        limit.map(|limit| limit.saturating_add(offset))
    } else {
        None
    };
    let order_hint: Vec<(Expr, bool)> = if select.from.len() == 1 {
        let mut hint = Vec::with_capacity(select.order_by.len());
        for term in &select.order_by {
            // An index scan uses SQLite's default NULL placement: first for
            // ASC, last for DESC. An explicit opposite NULLS order needs the
            // sorter, so drop the hint.
            let nulls_ok = match term.nulls {
                None => true,
                Some(crate::sql::ast::NullsOrder::First) => !term.descending,
                Some(crate::sql::ast::NullsOrder::Last) => term.descending,
            };
            if let Ok(expr) = resolve_order_expr(&term.expr, select)
                && nulls_ok
            {
                hint.push((expr, term.descending));
            } else {
                hint.clear();
                break;
            }
        }
        hint
    } else {
        Vec::new()
    };
    let needed = NeededColumns::collect(select);
    let mut source = load_from_hinted(
        pager,
        &select.from,
        select.filter.as_ref(),
        outer,
        row_cap,
        &order_hint,
        Some(&needed),
    )?;
    validate_qualified_ambiguity(select, &source.tables)?;

    if let Some(filter) = &select.filter {
        let filter = resolve_where_aliases(pager, filter, select, &source.tables)?;
        let mut kept = Vec::with_capacity(source.rows.len());
        for row in source.rows.drain(..) {
            let keep = {
                let scope = row_scope(&source.tables, &row);
                let context = RowContext::nested(&scope, outer);
                let mut hooks = ExecutorHooks { pager: &mut *pager };
                eval::is_truthy(&eval::eval_with(&filter, &context, &mut hooks)?)
            };
            if keep {
                kept.push(row);
            }
        }
        source.rows = kept;
    }

    let order_terms = select
        .order_by
        .iter()
        .map(|term| {
            Ok((
                resolve_order_term(&term.expr, select, &source)?,
                term.descending,
                term.nulls,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    let group_by = select
        .group_by
        .iter()
        .map(|expr| resolve_order_expr(expr, select))
        .collect::<Result<Vec<_>>>()?;
    let having = select
        .having
        .as_ref()
        .map(|having| resolve_aliases(pager, having, select))
        .transpose()?;
    let columns = output_columns(&source, select)?;
    let column_metas = output_column_metas(&source, select, outer);
    let order_collations: Vec<Collation> = order_terms
        .iter()
        .map(|(expr, _, _)| scope_collation(expr, &source.tables, outer))
        .collect();
    let group_collations: Vec<Collation> = group_by
        .iter()
        .map(|expr| scope_collation(expr, &source.tables, outer))
        .collect();

    // The rows windows run over: one per group for an aggregate query, one
    // per source row otherwise.
    let aggregate_query = is_aggregate_query(select);
    // An aggregate in ORDER BY only belongs to an aggregate query; otherwise
    // SQLite reports it as misuse instead of aggregating the whole table.
    if !aggregate_query {
        for (expr, _, _) in &order_terms {
            if let Some(name) = find_aggregate(expr) {
                return Err(Error::Message(format!("misuse of aggregate: {name}()")));
            }
        }
    }
    // Bare columns in a grouped query follow the row of the query's last
    // min()/max() extremum, when there is one.
    let extrema = query_extrema(select, &order_terms);
    let extremum = extrema.last();
    let mut eval_rows: Vec<EvalRow> = Vec::new();
    if aggregate_query {
        for group in group_indices(&source, &group_by, &group_collations, outer, pager)? {
            let group_rows: Vec<&SourceRow> =
                group.iter().map(|&index| &source.rows[index]).collect();
            let bare_row = match extremum {
                Some(extremum) => extremum_row(*extremum, &group_rows, &source, outer, pager)?,
                None => None,
            };
            if let Some(having) = &having
                && !eval::is_truthy(&eval_group(
                    having,
                    &group_rows,
                    &source,
                    outer,
                    pager,
                    bare_row,
                )?)
            {
                continue;
            }
            eval_rows.push(EvalRow {
                row: None,
                group: Some(group),
                bare_row,
            });
        }
    } else {
        for index in 0..source.rows.len() {
            eval_rows.push(EvalRow {
                row: Some(index),
                group: None,
                bare_row: None,
            });
        }
    }

    if eval_rows.is_empty() && !aggregate_query {
        preflight_empty_select_subqueries(pager, select, &source, outer)?;
    }

    // Window values are computed after grouping and HAVING, before ORDER BY
    // and LIMIT, once per occurrence in each select-list item and order term.
    let item_windows = select
        .items
        .iter()
        .map(|item| match item {
            SelectItem::Expr { expr, .. } => {
                compute_expr_windows(expr, select, &eval_rows, &source, outer, &mut *pager)
            }
            SelectItem::Wildcard(_) => Ok(Vec::new()),
        })
        .collect::<Result<Vec<_>>>()?;
    let order_windows = order_terms
        .iter()
        .map(|(expr, _, _)| {
            compute_expr_windows(expr, select, &eval_rows, &source, outer, &mut *pager)
        })
        .collect::<Result<Vec<_>>>()?;

    let no_windows =
        item_windows.iter().all(|w| w.is_empty()) && order_windows.iter().all(|w| w.is_empty());
    let lazy_limit = if !select.distinct && no_windows {
        limit.map(|l| l.saturating_add(offset))
    } else {
        None
    };

    let preselected = lazy_limit.is_some();
    let mut rows: Vec<KeyedRow> = if let Some(boundary) = lazy_limit {
        // Fast path: rank rows first and project only the rows that survive
        // ORDER BY/LIMIT/OFFSET (or natural-order LIMIT/OFFSET).
        if order_terms.is_empty() {
            // No ORDER BY: keep natural scan order, project only the wanted window.
            let end = boundary.min(eval_rows.len());
            let mut out = Vec::with_capacity(end.saturating_sub(offset));
            for eval_row in eval_rows.iter().take(end).skip(offset) {
                pager.exec_check()?;
                let projected = project_lazy_row(select, eval_row, &source, outer, pager)?;
                out.push((Vec::new(), projected));
            }
            out
        } else {
            // ORDER BY + LIMIT: select only [offset, offset + limit) in sort
            // order, then project those rows.
            let encoding = pager.header().text_encoding;
            let wanted = limit.unwrap_or(0);
            let direct_keys: Option<Vec<DirectOrderKey>> = order_terms
                .iter()
                .map(|(expr, _, _)| resolve_direct_order_key(expr, &source.tables))
                .collect();
            let selected: Vec<usize> =
                if !aggregate_query && let Some(direct) = direct_keys.as_deref() {
                    for (expr, _, _) in &order_terms {
                        validate_explicit_order_collation(expr, pager)?;
                    }
                    select_direct_order_indices(
                        &source,
                        &eval_rows,
                        direct,
                        &order_terms,
                        &order_collations,
                        encoding,
                        offset,
                        wanted,
                    )
                } else {
                    let mut keyed: Vec<(Vec<SortKey>, usize)> = Vec::with_capacity(eval_rows.len());
                    for (row_index, eval_row) in eval_rows.iter().enumerate() {
                        pager.exec_check()?;
                        let order_keys = order_terms
                            .iter()
                            .zip(&order_collations)
                            .map(|((expr, _, _), collation)| {
                                Ok((
                                    eval_eval_row(expr, eval_row, &source, outer, pager)?,
                                    *collation,
                                    encoding,
                                ))
                            })
                            .collect::<Result<Vec<_>>>()?;
                        keyed.push((order_keys, row_index));
                    }
                    select_keyed_indices(&keyed, &order_terms, offset, wanted)
                        .into_iter()
                        .map(|index| keyed[index].1)
                        .collect()
                };
            let mut out = Vec::with_capacity(selected.len());
            for row_index in selected {
                pager.exec_check()?;
                let eval_row = &eval_rows[row_index];
                let projected = project_lazy_row(select, eval_row, &source, outer, pager)?;
                out.push((Vec::new(), projected));
            }
            out
        }
    } else {
        let mut rows: Vec<KeyedRow> = Vec::new();
        for (row_index, eval_row) in eval_rows.iter().enumerate() {
            pager.exec_check()?;
            let order_keys = order_terms
                .iter()
                .zip(&order_collations)
                .zip(&order_windows)
                .map(|(((expr, _, _), collation), windows)| {
                    let mut counter = 0;
                    let expr = substitute_window_values(expr, windows, &mut counter, row_index);
                    Ok((
                        eval_eval_row(&expr, eval_row, &source, outer, pager)?,
                        *collation,
                        pager.header().text_encoding,
                    ))
                })
                .collect::<Result<Vec<_>>>()?;
            let mut projected = Vec::new();
            for (item, windows) in select.items.iter().zip(&item_windows) {
                match item {
                    SelectItem::Wildcard(qualifier) => {
                        let qualifier = qualifier.as_deref();
                        if let Some(group) = &eval_row.group {
                            if let Some(&index) = group.first() {
                                projected.extend(visible_row_values_for(
                                    &source,
                                    &source.rows[index],
                                    qualifier,
                                )?);
                            } else {
                                let width = wildcard_columns(&source.tables, qualifier)?.len();
                                projected.extend(std::iter::repeat_n(Value::Null, width));
                            }
                        } else {
                            let index = eval_row.row.expect("plain rows have a source row");
                            projected.extend(visible_row_values_for(
                                &source,
                                &source.rows[index],
                                qualifier,
                            )?);
                        }
                    }
                    SelectItem::Expr { expr, .. } => {
                        let mut counter = 0;
                        let expr = substitute_window_values(expr, windows, &mut counter, row_index);
                        projected.push(eval_eval_row(&expr, eval_row, &source, outer, pager)?);
                    }
                }
            }
            rows.push((order_keys, projected));
        }
        rows
    };

    if !select.distinct
        && let Some(limit) = limit
    {
        let boundary = limit.saturating_add(offset);
        if rows.len() > boundary {
            if order_terms.is_empty() {
                // No ORDER BY: keep the natural scan order, which is what
                // SQLite returns for a scalar subquery's first row.
                rows.truncate(boundary);
            } else if !lazy_limit.is_some() {
                rows = top_n_rows(rows, &order_terms, boundary);
            }
        } else if !order_terms.is_empty() && !lazy_limit.is_some() {
            sort_rows_by_keys(&mut rows, &order_terms);
        }
    } else if select.distinct {
        let collations: Vec<Collation> = column_metas
            .iter()
            .map(|meta| meta.collation.unwrap_or_default())
            .collect();
        rows = dedupe(rows, &collations, pager.header().text_encoding);
        sort_rows_by_keys(&mut rows, &order_terms);
    } else {
        sort_rows_by_keys(&mut rows, &order_terms);
    }

    let rows = if preselected {
        rows.into_iter().map(|(_, row)| row).collect()
    } else {
        rows.into_iter()
            .skip(offset)
            .take(limit.unwrap_or(usize::MAX))
            .map(|(_, row)| row)
            .collect()
    };
    Ok(SelectOutput {
        result: QueryResult { columns, rows },
        columns: column_metas,
    })
}

/// Projects one row for the lazy ORDER BY/LIMIT path, where no window
/// substitution is needed.
fn project_lazy_row(
    select: &Select,
    eval_row: &EvalRow,
    source: &Source,
    outer: Option<&RowContext<'_>>,
    pager: &mut Pager,
) -> Result<Vec<Value>> {
    let mut projected = Vec::new();
    for item in &select.items {
        match item {
            SelectItem::Wildcard(qualifier) => {
                let qualifier = qualifier.as_deref();
                if let Some(group) = &eval_row.group {
                    if let Some(&index) = group.first() {
                        projected.extend(visible_row_values_for(
                            source,
                            &source.rows[index],
                            qualifier,
                        )?);
                    } else {
                        let width = wildcard_columns(&source.tables, qualifier)?.len();
                        projected.extend(std::iter::repeat_n(Value::Null, width));
                    }
                } else {
                    let index = eval_row.row.expect("plain rows have a source row");
                    projected.extend(visible_row_values_for(
                        source,
                        &source.rows[index],
                        qualifier,
                    )?);
                }
            }
            SelectItem::Expr { expr, .. } => {
                projected.push(eval_eval_row(expr, eval_row, source, outer, pager)?);
            }
        }
    }
    Ok(projected)
}

// ---------------------------------------------------------------------------
// Vectorized execution
// ---------------------------------------------------------------------------

/// Runs a SELECT through the vectorized pipeline when it is supported.
///
/// Returns `None` whenever anything is outside the fast path, so the caller
/// falls back to [`execute_select_scalar`].
#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn try_vector_select(
    pager: &mut Pager,
    select: &Select,
) -> Result<Option<QueryResult>> {
    if select.with.is_some()
        || select.distinct
        || !select.window_defs.is_empty()
        || select.from.len() != 1
    {
        return Ok(None);
    }
    let aggregate_query = is_aggregate_query(select);
    let has_limit = select.limit.is_some() || select.offset.is_some();
    if has_limit && aggregate_query {
        // Aggregate queries with LIMIT/OFFSET stay on the scalar path.
        return Ok(None);
    }
    // ORDER BY is only supported here for aggregate queries, or for simple
    // non-aggregate ORDER BY ... LIMIT/OFFSET queries below.
    if !select.order_by.is_empty() && !aggregate_query && !has_limit {
        return Ok(None);
    }
    if has_limit && select.order_by.is_empty() {
        // Plain LIMIT/OFFSET without ORDER BY stays on the scalar path.
        return Ok(None);
    }
    let table_ref = &select.from[0];
    if table_ref
        .schema
        .as_deref()
        .is_some_and(|schema| !schema.eq_ignore_ascii_case("main"))
    {
        // The vector path scans with the main pager only.
        return Ok(None);
    }
    if !matches!(table_ref.source, TableSource::Table(_))
        || table_ref.join != JoinKind::Plain
        || !matches!(table_ref.constraint, JoinConstraint::None)
        || !table_ref.column_aliases.is_empty()
        || table_ref.indexed_by.is_some()
    {
        return Ok(None);
    }
    // An unqualified name may be shadowed by TEMP or an attached database,
    // which the vector path (main only) would not see.
    if table_ref.schema.is_none() {
        let name = table_ref.table_name().unwrap_or_default();
        // The temp schema tables live in the TEMP database, not main.
        if name.eq_ignore_ascii_case("sqlite_temp_schema")
            || name.eq_ignore_ascii_case("sqlite_temp_master")
            || temp_has_object(pager, name)?
        {
            return Ok(None);
        }
        for index in 0..pager.attached_databases().len() {
            if let Some(sub) = pager.attached_mut(index)
                && schema_has_object(sub, name)?
            {
                return Ok(None);
            }
        }
    }
    let Ok(info) = table_info(pager, table_ref) else {
        // Views (and unknown names) have no table definition: use the old path.
        return Ok(None);
    };
    if info.without_rowid || info.vtab.is_some() {
        return Ok(None);
    }
    if info
        .def
        .as_ref()
        .is_some_and(|def| def.columns.iter().any(|column| column.generated.is_some()))
    {
        // Generated columns need expression evaluation per row: use the
        // general path.
        return Ok(None);
    }

    if !select.items.iter().all(|item| match item {
        SelectItem::Wildcard(qualifier) => qualifier
            .as_deref()
            .is_none_or(|qualifier| qualifier.eq_ignore_ascii_case(&info.name)),
        SelectItem::Expr { expr, .. } => vector_expr_supported(expr, &info),
    }) || select
        .filter
        .as_ref()
        .is_some_and(|expr| !vector_expr_supported(expr, &info))
        || select.group_by.iter().any(|expr| {
            resolve_order_expr(expr, select)
                .map(|resolved| !vector_expr_supported(&resolved, &info))
                .unwrap_or(true)
        })
        || select
            .having
            .as_ref()
            .is_some_and(|expr| !vector_expr_supported(expr, &info))
    {
        return Ok(None);
    }

    let layout = ColumnLayout {
        table: info.name.clone(),
        columns: info.columns.clone(),
        collations: info.collations.clone(),
        affinities: info.affinities.clone(),
        has_rowid: !info.without_rowid,
    };
    if select
        .filter
        .as_ref()
        .is_some_and(|filter| or_probes(filter, &info, None).is_some())
    {
        // OR-by-union returns rows in branch order, not table order.
        return Ok(None);
    }
    let bounds = select
        .filter
        .as_ref()
        .and_then(|filter| rowid_bounds(filter, &info));
    if bounds.is_none()
        && select
            .filter
            .as_ref()
            .is_some_and(|filter| best_index_range(filter, &info, None, None).is_some())
    {
        // An index probe returns rows in index order, which the scan cannot
        // reproduce: keep the old path.
        return Ok(None);
    }
    let needed = NeededColumns::collect(select);
    if preferred_covering_index(&info, &needed, select.filter.as_ref()).is_some() {
        // A covering index scan returns rows in index order; the vectorized
        // scan walks the table in rowid order.
        return Ok(None);
    }

    let decode_columns = vector_decode_columns(select, &info);
    if aggregate_query {
        return vector_aggregate(
            pager,
            select,
            &info,
            &layout,
            bounds,
            decode_columns.as_deref(),
        );
    }
    if has_limit {
        let Some(specs) = resolve_vector_order_specs(select, &info, pager) else {
            return Ok(None);
        };
        let (limit, offset) = match row_limits(pager, select) {
            Ok((Some(limit), offset)) => (limit, offset),
            // Invalid or unbounded LIMIT/OFFSET falls back to the scalar path,
            // preserving its exact error and full-sort behavior.
            _ => return Ok(None),
        };
        let mut decode_columns = decode_columns;
        if let Some(columns) = &mut decode_columns {
            for spec in &specs {
                columns.push(spec.column);
            }
            columns.sort_unstable();
            columns.dedup();
        }
        return vector_order_limit(
            pager,
            select,
            &info,
            &layout,
            bounds,
            decode_columns.as_deref(),
            &specs,
            limit,
            offset,
        );
    }
    vector_project(
        pager,
        select,
        &info,
        &layout,
        bounds,
        decode_columns.as_deref(),
    )
}

/// Physical columns referenced by a vectorized single-table SELECT.
///
/// Returns `None` when every column has to be decoded: a wildcard, an
/// unsupported expression, or a name that does not map to a declared column
/// (such as a rowid pseudo-column or an output alias used in GROUP BY).
fn vector_decode_columns(select: &Select, info: &TableInfo) -> Option<Vec<usize>> {
    #[derive(Default)]
    struct Collector {
        wildcard: bool,
        unsupported: bool,
        names: std::collections::BTreeSet<String>,
    }

    impl Collector {
        fn add(&mut self, expr: &Expr) {
            match expr {
                Expr::Column { name, .. } => {
                    if name == "*" {
                        self.wildcard = true;
                    } else {
                        self.names.insert(name.clone());
                    }
                }
                Expr::Literal(_) | Expr::TriggerValue { .. } | Expr::Parameter(_) => {}
                Expr::Unary { expr, .. }
                | Expr::Parenthesized(expr)
                | Expr::Collate { expr, .. }
                | Expr::Cast { expr, .. } => self.add(expr),
                Expr::Binary { left, right, .. } => {
                    self.add(left);
                    self.add(right);
                }
                Expr::Between {
                    expr, low, high, ..
                } => {
                    self.add(expr);
                    self.add(low);
                    self.add(high);
                }
                Expr::InList { expr, list, .. } => {
                    self.add(expr);
                    for item in list {
                        self.add(item);
                    }
                }
                Expr::Function { args, order_by, .. } => {
                    for arg in args {
                        // `count(*)` reads no column.
                        if let Expr::Column { name, .. } = arg
                            && name == "*"
                        {
                            continue;
                        }
                        self.add(arg);
                    }
                    for term in order_by {
                        self.add(&term.expr);
                    }
                }
                Expr::Like {
                    expr,
                    pattern,
                    escape,
                } => {
                    self.add(expr);
                    self.add(pattern);
                    if let Some(escape) = escape {
                        self.add(escape);
                    }
                }
                Expr::Case {
                    base,
                    whens,
                    else_expr,
                } => {
                    if let Some(base) = base {
                        self.add(base);
                    }
                    for (when, then) in whens {
                        self.add(when);
                        self.add(then);
                    }
                    if let Some(else_expr) = else_expr {
                        self.add(else_expr);
                    }
                }
                Expr::Raise { message, .. } => {
                    if let Some(message) = message {
                        self.add(message);
                    }
                }
                Expr::Filter { function, filter } => {
                    self.add(function);
                    self.add(filter);
                }
                Expr::Subquery(_)
                | Expr::Exists { .. }
                | Expr::InSubquery { .. }
                | Expr::InTable { .. }
                | Expr::Row(_)
                | Expr::Window { .. } => self.unsupported = true,
            }
        }
    }

    let mut collector = Collector::default();
    for item in &select.items {
        match item {
            SelectItem::Wildcard(_) => collector.wildcard = true,
            SelectItem::Expr { expr, .. } => collector.add(expr),
        }
    }
    if let Some(filter) = &select.filter {
        collector.add(filter);
    }
    for expr in &select.group_by {
        collector.add(expr);
    }
    if let Some(having) = &select.having {
        collector.add(having);
    }
    for term in &select.order_by {
        collector.add(&term.expr);
    }
    if !select.window_defs.is_empty() {
        collector.unsupported = true;
    }
    if collector.wildcard || collector.unsupported {
        return None;
    }

    let mut columns = Vec::with_capacity(collector.names.len());
    for name in &collector.names {
        let index = info
            .columns
            .iter()
            .position(|column| column.eq_ignore_ascii_case(name))?;
        columns.push(index);
    }
    columns.sort_unstable();
    columns.dedup();
    Some(columns)
}

pub(in crate::exec) fn vector_input(
    info: &TableInfo,
    layout: &ColumnLayout,
    filter: Option<&Expr>,
    bounds: Option<(Option<i64>, Option<i64>)>,
    decode_columns: Option<&[usize]>,
) -> Result<VectorInput> {
    let mut spec = ScanSpec::new(info.root, info.columns.len());
    spec.name.clone_from(&info.name);
    spec.alias_indices.clone_from(&info.alias_indices);
    spec.affinities.clone_from(&info.affinities);
    for (index, expr) in &info.defaults {
        spec.defaults.push((
            *index,
            eval_constant(expr)?
                .apply_affinity(info.affinities.get(*index).copied().unwrap_or_default()),
        ));
    }
    spec.start = bounds.and_then(|bounds| bounds.0);
    spec.end = bounds.and_then(|bounds| bounds.1);
    spec.batch_rows = DEFAULT_BATCH_ROWS;
    spec.decode_columns = decode_columns.map(<[usize]>::to_vec);
    Ok(VectorInput {
        scan: TableScan::new(spec),
        filter: filter.map(|expr| Filter::compile(expr, layout)),
        layout: layout.clone(),
    })
}

pub(in crate::exec) fn vector_project(
    pager: &mut Pager,
    select: &Select,
    info: &TableInfo,
    layout: &ColumnLayout,
    bounds: Option<(Option<i64>, Option<i64>)>,
    decode_columns: Option<&[usize]>,
) -> Result<Option<QueryResult>> {
    let Some(expressions) = vector_item_expressions(select, info, false) else {
        return Ok(None);
    };
    let columns = output_columns(&vector_source(info), select)?;
    let project = Project::new(expressions);
    let mut input = vector_input(info, layout, select.filter.as_ref(), bounds, decode_columns)?;

    let mut rows = Vec::new();
    while let Some(batch) = input.scan.next_batch(pager)? {
        let batch = match &input.filter {
            Some(filter) => filter.apply(&batch, &input.layout)?,
            None => batch,
        };
        rows.extend(project.apply(&batch, &input.layout)?.rows());
    }
    Ok(Some(QueryResult { columns, rows }))
}

fn vector_order_column(select: &Select, columns: &[String], expr: &Expr) -> Option<usize> {
    let inner = match expr {
        Expr::Collate { expr, .. } => expr.as_ref(),
        other => other,
    };
    let ordinal = match inner {
        Expr::Literal(crate::sql::ast::Literal::Integer(n)) => Some(*n),
        Expr::Unary {
            op: crate::sql::ast::UnaryOp::Minus,
            expr,
        } => match expr.as_ref() {
            Expr::Literal(crate::sql::ast::Literal::Integer(n)) => Some(-*n),
            _ => None,
        },
        _ => None,
    };
    if let Some(ord) = ordinal {
        if ord >= 1 && (ord as usize) <= columns.len() {
            return Some((ord as usize) - 1);
        }
        return None;
    }
    if let Expr::Column { table: None, name } = inner {
        for (i, item) in select.items.iter().enumerate() {
            if let SelectItem::Expr {
                alias: Some(alias), ..
            } = item
                && alias.eq_ignore_ascii_case(name)
            {
                return Some(i);
            }
        }
        for (i, col) in columns.iter().enumerate() {
            if col.eq_ignore_ascii_case(name) {
                return Some(i);
            }
        }
    }
    None
}

fn sort_vector_aggregate_rows(
    select: &Select,
    columns: &[String],
    rows: &mut [Vec<Value>],
) -> Result<bool> {
    if select.order_by.is_empty() {
        return Ok(true);
    }
    let mut specs = Vec::with_capacity(select.order_by.len());
    for term in &select.order_by {
        // Only simple output-column references/collate-free terms are handled.
        if matches!(&term.expr, Expr::Collate { .. }) || term.nulls.is_some() {
            return Ok(false);
        }
        let Some(index) = vector_order_column(select, columns, &term.expr) else {
            return Ok(false);
        };
        specs.push((index, term.descending));
    }
    rows.sort_by(|a, b| {
        for (index, desc) in &specs {
            let av = a.get(*index).unwrap_or(&Value::Null);
            let bv = b.get(*index).unwrap_or(&Value::Null);
            let mut ord = av.sort_cmp(bv);
            if *desc {
                ord = ord.reverse();
            }
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
        std::cmp::Ordering::Equal
    });
    Ok(true)
}

#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn vector_aggregate(
    pager: &mut Pager,
    select: &Select,
    info: &TableInfo,
    layout: &ColumnLayout,
    bounds: Option<(Option<i64>, Option<i64>)>,
    decode_columns: Option<&[usize]>,
) -> Result<Option<QueryResult>> {
    if select.filter.as_ref().is_some_and(contains_aggregate) {
        return Ok(None);
    }
    let group_by = select
        .group_by
        .iter()
        .map(|expr| resolve_order_expr(expr, select))
        .collect::<Result<Vec<_>>>()?;
    if group_by.iter().any(contains_aggregate) {
        return Ok(None);
    }
    let having = select
        .having
        .as_ref()
        .map(|having| resolve_aliases(pager, having, select))
        .transpose()?;
    let Some(item_expressions) = vector_item_expressions(select, info, true) else {
        return Ok(None);
    };
    let columns = output_columns(&vector_source(info), select)?;

    let mut aggregates: Vec<AggregateSpec> = Vec::new();
    for expression in &item_expressions {
        if collect_aggregates(expression, &mut aggregates).is_err() {
            return Ok(None);
        }
    }
    if let Some(having) = &having
        && collect_aggregates(having, &mut aggregates).is_err()
    {
        return Ok(None);
    }
    if aggregates.iter().any(|spec| spec.check_arity().is_err()) {
        return Ok(None);
    }

    let table = layout.table_row(&[]);
    let context = RowContext::new(std::slice::from_ref(&table));
    let group_collations: Vec<Collation> = group_by
        .iter()
        .map(|expr| eval::sort_collation(expr, &context))
        .collect();
    let mut synthetic = ColumnLayout {
        table: info.name.clone(),
        columns: Vec::new(),
        collations: Vec::new(),
        affinities: Vec::new(),
        has_rowid: false,
    };
    for (index, expression) in group_by.iter().enumerate() {
        synthetic.columns.push(group_column_name(index));
        synthetic.collations.push(group_collations[index]);
        synthetic
            .affinities
            .push(eval::expression_affinity(expression, &context).unwrap_or(Affinity::Blob));
    }
    for index in 0..aggregates.len() {
        synthetic.columns.push(aggregate_column_name(index));
        synthetic.collations.push(Collation::Binary);
        synthetic.affinities.push(Affinity::Blob);
    }

    let mut projected = Vec::with_capacity(item_expressions.len());
    for expression in &item_expressions {
        match substitute_vector_expr(expression, &group_by, &aggregates) {
            Ok(expression) => projected.push(expression),
            Err(_) => return Ok(None),
        }
    }
    let having = match &having {
        Some(having) => match substitute_vector_expr(having, &group_by, &aggregates) {
            Ok(having) => Some(having),
            Err(_) => return Ok(None),
        },
        None => None,
    };

    let mut input = vector_input(
        info,
        layout,
        select.filter.as_ref(),
        bounds,
        decode_columns,
    )?;
    let mut aggregate = HashAggregate::new(
        group_by,
        aggregates,
        layout.clone(),
        group_collations,
        pager.header().text_encoding,
    );
    while let Some(batch) = input.scan.next_batch(pager)? {
        let batch = match &input.filter {
            Some(filter) => filter.apply(&batch, &input.layout)?,
            None => batch,
        };
        aggregate.push(&batch)?;
    }
    let grouped = aggregate.finish()?;
    let grouped = match &having {
        Some(having) => Filter::general(having).apply(&grouped, &synthetic)?,
        None => grouped,
    };
    let mut rows = Project::new(projected).apply(&grouped, &synthetic)?.rows();
    if !select.order_by.is_empty() && !sort_vector_aggregate_rows(select, &columns, &mut rows)? {
        return Ok(None);
    }
    Ok(Some(QueryResult { columns, rows }))
}

/// The select list as expressions, expanding `*`.
pub(in crate::exec) fn vector_item_expressions(
    select: &Select,
    info: &TableInfo,
    aggregate: bool,
) -> Option<Vec<Expr>> {
    let mut expressions = Vec::new();
    for item in &select.items {
        match item {
            SelectItem::Wildcard(qualifier) => {
                if let Some(qualifier) = qualifier
                    && !qualifier.eq_ignore_ascii_case(&info.name)
                {
                    return None;
                }
                if aggregate {
                    // A grouped wildcard reads bare columns from an
                    // arbitrary row: keep the old path.
                    return None;
                }
                for column in &info.columns {
                    expressions.push(Expr::Column {
                        table: None,
                        name: column.clone(),
                    });
                }
            }
            SelectItem::Expr { expr, .. } => expressions.push(expr.clone()),
        }
    }
    Some(expressions)
}

/// Table metadata for `output_columns`, without any rows.
pub(in crate::exec) fn vector_source(info: &TableInfo) -> Source {
    Source {
        tables: vec![SourceTable::new(
            info.name.clone(),
            info.columns.clone(),
            info.collations.clone(),
            info.affinities.clone(),
        )],
        rows: Vec::new(),
    }
}

/// Whether an expression can run on the vectorized path.
///
/// Rejects windows, subqueries and any column the base table does not have
/// (rowid pseudo-columns included), so the fast path never changes meaning.
pub(in crate::exec) fn vector_expr_supported(expr: &Expr, info: &TableInfo) -> bool {
    match expr {
        Expr::Column { table, name } => {
            if name == "*" {
                return true;
            }
            table
                .as_deref()
                .is_none_or(|qualifier| qualifier.eq_ignore_ascii_case(&info.name))
                && info
                    .columns
                    .iter()
                    .any(|column| column.eq_ignore_ascii_case(name))
        }
        Expr::Literal(_) | Expr::TriggerValue { .. } | Expr::Parameter(_) => true,
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => vector_expr_supported(expr, info),
        Expr::Binary { left, right, .. } => {
            vector_expr_supported(left, info) && vector_expr_supported(right, info)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            vector_expr_supported(expr, info)
                && vector_expr_supported(low, info)
                && vector_expr_supported(high, info)
        }
        Expr::InList { expr, list, .. } => {
            vector_expr_supported(expr, info)
                && list.iter().all(|item| vector_expr_supported(item, info))
        }
        Expr::Function {
            name,
            args,
            order_by,
            ..
        } => {
            // A window-only function without OVER is an error the old path
            // reports precisely; do not turn it into "no such function".
            !is_window_only_function(name)
                // An aggregate with its own ORDER BY folds the rows in that
                // order, which the vectorized path does not reproduce.
                && (!eval::is_aggregate(name, args.len()) || order_by.is_empty())
                && args.iter().all(|arg| vector_expr_supported(arg, info))
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            vector_expr_supported(expr, info)
                && vector_expr_supported(pattern, info)
                && escape
                    .as_deref()
                    .is_none_or(|escape| vector_expr_supported(escape, info))
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            base.as_deref()
                .is_none_or(|base| vector_expr_supported(base, info))
                && whens.iter().all(|(when, then)| {
                    vector_expr_supported(when, info) && vector_expr_supported(then, info)
                })
                && else_expr
                    .as_deref()
                    .is_none_or(|expr| vector_expr_supported(expr, info))
        }
        Expr::Raise { message, .. } => message
            .as_deref()
            .is_none_or(|message| vector_expr_supported(message, info)),
        Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::InSubquery { .. }
        | Expr::Row(_)
        | Expr::Window { .. }
        | Expr::InTable { .. }
        | Expr::Filter { .. } => false,
    }
}

/// The expression of a `(SELECT expr)` subquery that has no FROM and nothing
/// that would make inlining it change its meaning.
pub(in crate::exec) fn trivial_scalar_query(query: &Query) -> Option<&Expr> {
    let Query::Select(select) = query else {
        return None;
    };
    trivial_scalar_select(select)
}

pub(in crate::exec) fn trivial_scalar_select(select: &Select) -> Option<&Expr> {
    if select.with.is_some()
        || !select.from.is_empty()
        || select.filter.is_some()
        || !select.group_by.is_empty()
        || select.having.is_some()
        || !select.window_defs.is_empty()
        || !select.order_by.is_empty()
        || select.limit.is_some()
        || select.offset.is_some()
    {
        return None;
    }
    let [SelectItem::Expr { expr, .. }] = select.items.as_slice() else {
        return None;
    };
    if contains_aggregate(expr) || contains_window(expr) {
        return None;
    }
    Some(expr)
}

/// One ORDER BY term of the vectorized ORDER BY + LIMIT/OFFSET path, mapped
/// to a physical column of the scanned table.
#[derive(Clone, Copy)]
struct VectorOrderSpec {
    column: usize,
    collation: Collation,
    descending: bool,
    nulls: Option<NullsOrder>,
}

/// Resolves ORDER BY terms to physical columns for the vectorized path.
///
/// Returns `None` when any term is not a plain column reference after alias /
/// ordinal resolution, so the scalar path handles expressions, rowid
/// pseudo-columns and invalid collations exactly as before.
fn resolve_vector_order_specs(
    select: &Select,
    info: &TableInfo,
    pager: &mut Pager,
) -> Option<Vec<VectorOrderSpec>> {
    let source = vector_source(info);
    let mut specs = Vec::with_capacity(select.order_by.len());
    for term in &select.order_by {
        let resolved = resolve_order_term(&term.expr, select, &source).ok()?;
        if validate_explicit_order_collation(&resolved, pager).is_err() {
            return None;
        }
        let column = vector_order_physical_column(&resolved, info)?;
        let collation = scope_collation(&resolved, &source.tables, None);
        specs.push(VectorOrderSpec {
            column,
            collation,
            descending: term.descending,
            nulls: term.nulls,
        });
    }
    Some(specs)
}

/// The physical column read by an ORDER BY expression that is a plain column
/// reference, possibly wrapped in parentheses or an explicit COLLATE.
fn vector_order_physical_column(expr: &Expr, info: &TableInfo) -> Option<usize> {
    let mut inner = expr;
    loop {
        match inner {
            Expr::Collate { expr, .. } | Expr::Parenthesized(expr) => inner = expr,
            _ => break,
        }
    }
    let Expr::Column { table, name } = inner else {
        return None;
    };
    if table
        .as_deref()
        .is_some_and(|qualifier| !qualifier.eq_ignore_ascii_case(&info.name))
    {
        return None;
    }
    info.columns
        .iter()
        .position(|column| column.eq_ignore_ascii_case(name))
}

fn compare_vector_order_values(
    left: &Value,
    right: &Value,
    collation: Collation,
    encoding: TextEncoding,
    descending: bool,
    nulls: Option<NullsOrder>,
) -> Ordering {
    if nulls.is_none() {
        let ordering = match (left, right) {
            (Value::Integer(left), Value::Integer(right)) => Some(left.cmp(right)),
            (Value::Text(left), Value::Text(right))
                if collation == Collation::Binary && encoding == TextEncoding::Utf8 =>
            {
                Some(left.as_bytes().cmp(right.as_bytes()))
            }
            (Value::Blob(left), Value::Blob(right)) => Some(left.cmp(right)),
            _ => None,
        };
        if let Some(ordering) = ordering {
            return if descending {
                ordering.reverse()
            } else {
                ordering
            };
        }
    }
    if let Some(nulls) = nulls {
        let left_null = left.is_null();
        let right_null = right.is_null();
        if left_null != right_null {
            let ordering = if left_null {
                Ordering::Less
            } else {
                Ordering::Greater
            };
            return if nulls == NullsOrder::First {
                ordering
            } else {
                ordering.reverse()
            };
        }
    }
    let ordering = left.sort_cmp_with_encoding(right, collation, encoding);
    if descending {
        ordering.reverse()
    } else {
        ordering
    }
}

fn compare_vector_order_keys(
    left: &[Value],
    right: &[Value],
    specs: &[VectorOrderSpec],
    encoding: TextEncoding,
) -> Ordering {
    for (index, spec) in specs.iter().enumerate() {
        let ordering = compare_vector_order_values(
            &left[index],
            &right[index],
            spec.collation,
            encoding,
            spec.descending,
            spec.nulls,
        );
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    Ordering::Equal
}

static VECTOR_NULL_VALUE: Value = Value::Null;

fn compare_batch_row_to_keys(
    batch: &Batch,
    logical: usize,
    specs: &[VectorOrderSpec],
    keys: &[Value],
    encoding: TextEncoding,
) -> Ordering {
    for (index, spec) in specs.iter().enumerate() {
        let value = batch
            .value(spec.column, logical)
            .unwrap_or(&VECTOR_NULL_VALUE);
        let ordering = compare_vector_order_values(
            value,
            &keys[index],
            spec.collation,
            encoding,
            spec.descending,
            spec.nulls,
        );
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    Ordering::Equal
}

/// One row held by the bounded top-N heap.
struct VectorTopRow {
    keys: Vec<Value>,
    seq: usize,
    values: Vec<Value>,
}

fn vector_top_row_cmp(
    left: &VectorTopRow,
    right: &VectorTopRow,
    specs: &[VectorOrderSpec],
    encoding: TextEncoding,
) -> Ordering {
    match compare_vector_order_keys(&left.keys, &right.keys, specs, encoding) {
        Ordering::Equal => left.seq.cmp(&right.seq),
        other => other,
    }
}

fn vector_heap_sift_up(
    heap: &mut [VectorTopRow],
    mut index: usize,
    specs: &[VectorOrderSpec],
    encoding: TextEncoding,
) {
    while index > 0 {
        let parent = (index - 1) / 2;
        if vector_top_row_cmp(&heap[index], &heap[parent], specs, encoding)
            == Ordering::Greater
        {
            heap.swap(index, parent);
            index = parent;
        } else {
            break;
        }
    }
}

fn vector_heap_sift_down(
    heap: &mut [VectorTopRow],
    mut index: usize,
    specs: &[VectorOrderSpec],
    encoding: TextEncoding,
) {
    loop {
        let left = index * 2 + 1;
        if left >= heap.len() {
            break;
        }
        let mut largest = left;
        let right = left + 1;
        if right < heap.len()
            && vector_top_row_cmp(&heap[right], &heap[left], specs, encoding)
                == Ordering::Greater
        {
            largest = right;
        }
        if vector_top_row_cmp(&heap[largest], &heap[index], specs, encoding)
            == Ordering::Greater
        {
            heap.swap(index, largest);
            index = largest;
        } else {
            break;
        }
    }
}

/// Direct batch column index of a select expression, mirroring `Project`.
fn vector_direct_column(expression: &Expr, layout: &ColumnLayout) -> Option<usize> {
    let mut expression = expression;
    while let Expr::Parenthesized(inner) = expression {
        expression = inner;
    }
    let Expr::Column { table, name } = expression else {
        return None;
    };
    if let Some(qualifier) = table
        && !qualifier.eq_ignore_ascii_case(&layout.table)
    {
        return None;
    }
    layout
        .columns
        .iter()
        .position(|column| column.eq_ignore_ascii_case(name))
}

/// Evaluates the select list for one already materialized row.
fn project_vector_values(
    expressions: &[Expr],
    values: &[Value],
    layout: &ColumnLayout,
    pager: &mut Pager,
) -> Result<Vec<Value>> {
    let mut projected = Vec::with_capacity(expressions.len());
    for expression in expressions {
        if let Some(index) = vector_direct_column(expression, layout) {
            projected.push(values.get(index).cloned().unwrap_or(Value::Null));
        } else {
            let table = layout.table_row(values);
            let context = RowContext::new(std::slice::from_ref(&table));
            let mut hooks = ExecutorHooks { pager: &mut *pager };
            projected.push(eval::eval_with(expression, &context, &mut hooks)?);
        }
    }
    Ok(projected)
}

/// Vectorized non-aggregate `ORDER BY ... LIMIT/OFFSET` over one base table.
///
/// Small `LIMIT + OFFSET` windows use a bounded in-memory heap while scanning;
/// larger windows keep only the referenced columns column-wise and select the
/// requested sorted window without materializing scalar rows.
#[allow(clippy::too_many_arguments)]
fn vector_order_limit(
    pager: &mut Pager,
    select: &Select,
    info: &TableInfo,
    layout: &ColumnLayout,
    bounds: Option<(Option<i64>, Option<i64>)>,
    decode_columns: Option<&[usize]>,
    specs: &[VectorOrderSpec],
    limit: usize,
    offset: usize,
) -> Result<Option<QueryResult>> {
    const MAX_HEAP_WINDOW: usize = 1024;

    let Some(expressions) = vector_item_expressions(select, info, false) else {
        return Ok(None);
    };
    let columns = output_columns(&vector_source(info), select)?;
    let boundary = limit.saturating_add(offset);
    let encoding = pager.header().text_encoding;
    let mut input = vector_input(info, layout, select.filter.as_ref(), bounds, decode_columns)?;

    if boundary <= MAX_HEAP_WINDOW {
        let mut heap: Vec<VectorTopRow> = Vec::with_capacity(boundary);
        let mut seq = 0usize;
        while let Some(batch) = input.scan.next_batch(pager)? {
            let batch = match &input.filter {
                Some(filter) => filter.apply(&batch, &input.layout)?,
                None => batch,
            };
            for logical in 0..batch.len() {
                let current_seq = seq;
                seq += 1;
                let accepted = if boundary == 0 {
                    false
                } else if heap.len() < boundary {
                    true
                } else {
                    compare_batch_row_to_keys(
                        &batch,
                        logical,
                        specs,
                        &heap[0].keys,
                        encoding,
                    ) == Ordering::Less
                };
                if !accepted {
                    continue;
                }
                let keys = specs
                    .iter()
                    .map(|spec| {
                        batch
                            .value(spec.column, logical)
                            .cloned()
                            .unwrap_or(Value::Null)
                    })
                    .collect();
                let values = crate::exec::vector::batch_row_values(&batch, logical);
                let entry = VectorTopRow {
                    keys,
                    seq: current_seq,
                    values,
                };
                if heap.len() < boundary {
                    heap.push(entry);
                    let last = heap.len() - 1;
                    vector_heap_sift_up(&mut heap, last, specs, encoding);
                } else {
                    heap[0] = entry;
                    vector_heap_sift_down(&mut heap, 0, specs, encoding);
                }
            }
        }
        heap.sort_by(|left, right| vector_top_row_cmp(left, right, specs, encoding));
        let mut rows = Vec::new();
        for entry in heap.iter().skip(offset).take(limit) {
            rows.push(project_vector_values(
                &expressions,
                &entry.values,
                layout,
                pager,
            )?);
        }
        return Ok(Some(QueryResult { columns, rows }));
    }

    // Larger windows: keep only the referenced columns column-wise, then
    // partition/select the requested sorted window.
    let needed_columns: Vec<usize> = match decode_columns {
        Some(columns) => columns.to_vec(),
        None => (0..layout.columns.len()).collect(),
    };
    let mut collected: Vec<Vec<Value>> = needed_columns
        .iter()
        .map(|_| Vec::new())
        .collect();
    let mut row_count = 0usize;
    while let Some(batch) = input.scan.next_batch(pager)? {
        let batch = match &input.filter {
            Some(filter) => filter.apply(&batch, &input.layout)?,
            None => batch,
        };
        for logical in 0..batch.len() {
            for (slot, &column) in needed_columns.iter().enumerate() {
                collected[slot].push(
                    batch
                        .value(column, logical)
                        .cloned()
                        .unwrap_or(Value::Null),
                );
            }
            row_count += 1;
        }
    }
    let spec_slots: Vec<usize> = specs
        .iter()
        .map(|spec| {
            needed_columns
                .iter()
                .position(|&column| column == spec.column)
                .expect("order key column is decoded")
        })
        .collect();
    let mut compare = |left: usize, right: usize| -> Ordering {
        if left == right {
            return Ordering::Equal;
        }
        for (spec, &slot) in specs.iter().zip(&spec_slots) {
            let ordering = compare_vector_order_values(
                &collected[slot][left],
                &collected[slot][right],
                spec.collation,
                encoding,
                spec.descending,
                spec.nulls,
            );
            if ordering != Ordering::Equal {
                return ordering;
            }
        }
        left.cmp(&right)
    };
    let selected = select_vector_positions(row_count, offset, limit, &mut compare);
    let mut rows = Vec::with_capacity(selected.len());
    for index in selected {
        let mut values = vec![Value::Null; layout.columns.len()];
        for (slot, &column) in needed_columns.iter().enumerate() {
            values[column] = collected[slot][index].clone();
        }
        rows.push(project_vector_values(
            &expressions,
            &values,
            layout,
            pager,
        )?);
    }
    Ok(Some(QueryResult { columns, rows }))
}

/// Selects the row indices at sorted positions `offset..offset + limit`.
fn select_vector_positions(
    len: usize,
    offset: usize,
    limit: usize,
    compare: &mut impl FnMut(usize, usize) -> Ordering,
) -> Vec<usize> {
    if limit == 0 || offset >= len {
        return Vec::new();
    }
    let end = offset.saturating_add(limit).min(len);
    let take = end - offset;
    if offset == 0 {
        if take.saturating_mul(4) < len {
            return top_n_vector_positions(0..len, take, compare);
        }
        let mut indices: Vec<usize> = (0..len).collect();
        indices.select_nth_unstable_by(take - 1, |&left, &right| compare(left, right));
        indices.truncate(take);
        indices.sort_unstable_by(|&left, &right| compare(left, right));
        return indices;
    }
    let mut indices: Vec<usize> = (0..len).collect();
    indices.select_nth_unstable_by(offset, |&left, &right| compare(left, right));
    if end == len {
        indices[offset..].sort_unstable_by(|&left, &right| compare(left, right));
        return indices[offset..].to_vec();
    }
    let pivot = indices[offset];
    if take == 1 {
        return vec![pivot];
    }
    let need = take - 1;
    let right = &mut indices[offset + 1..];
    let rest = if need.saturating_mul(4) < right.len() {
        top_n_vector_positions(right.iter().copied(), need, compare)
    } else {
        right.select_nth_unstable_by(need - 1, |&left, &right| compare(left, right));
        let mut picked = right[..need].to_vec();
        picked.sort_unstable_by(|&left, &right| compare(left, right));
        picked
    };
    let mut out = Vec::with_capacity(take);
    out.push(pivot);
    out.extend(rest);
    out
}

fn top_n_vector_positions<I>(
    iter: I,
    keep: usize,
    compare: &mut impl FnMut(usize, usize) -> Ordering,
) -> Vec<usize>
where
    I: IntoIterator<Item = usize>,
{
    if keep == 0 {
        return Vec::new();
    }
    let mut heap: Vec<usize> = Vec::with_capacity(keep);
    for index in iter {
        if heap.len() < keep {
            heap.push(index);
            let last = heap.len() - 1;
            vector_index_sift_up(&mut heap, last, compare);
        } else if compare(index, heap[0]) == Ordering::Less {
            heap[0] = index;
            vector_index_sift_down(&mut heap, 0, compare);
        }
    }
    heap.sort_unstable_by(|&left, &right| compare(left, right));
    heap
}

fn vector_index_sift_up(
    heap: &mut [usize],
    mut index: usize,
    compare: &mut impl FnMut(usize, usize) -> Ordering,
) {
    while index > 0 {
        let parent = (index - 1) / 2;
        if compare(heap[index], heap[parent]) == Ordering::Greater {
            heap.swap(index, parent);
            index = parent;
        } else {
            break;
        }
    }
}

fn vector_index_sift_down(
    heap: &mut [usize],
    mut index: usize,
    compare: &mut impl FnMut(usize, usize) -> Ordering,
) {
    loop {
        let left = index * 2 + 1;
        if left >= heap.len() {
            break;
        }
        let mut largest = left;
        let right = left + 1;
        if right < heap.len() && compare(heap[right], heap[left]) == Ordering::Greater {
            largest = right;
        }
        if compare(heap[largest], heap[index]) == Ordering::Greater {
            heap.swap(index, largest);
            index = largest;
        } else {
            break;
        }
    }
}

/// Validates explicit `COLLATE` names before the direct ORDER BY key path
/// reads values without evaluating the expression tree.
fn validate_explicit_order_collation(expr: &Expr, pager: &mut Pager) -> Result<()> {
    match expr {
        Expr::Collate { expr, collation } => {
            resolve_collation(pager, Some(collation.as_str()))?;
            validate_explicit_order_collation(expr, pager)
        }
        Expr::Parenthesized(inner) => validate_explicit_order_collation(inner, pager),
        _ => Ok(()),
    }
}
