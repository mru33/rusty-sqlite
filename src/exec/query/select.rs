#[allow(clippy::wildcard_imports)]
use super::*;

use crate::exec::batch::Batch;
use crate::exec::values::eval_mod;
use crate::exec::vector::aggregate::KeylessRawPlan;
use crate::exec::vector::prefilter::RecordPrefilter;
use crate::sql::ast::NullsOrder;
use std::borrow::Cow;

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
    if outer.is_none() && vector_enabled() {
        if let Some(result) = try_vector_select(pager, select)? {
            return Ok(result);
        }
        if let Some(result) = try_vector_join_aggregate(pager, select)? {
            return Ok(result);
        }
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

/// Evaluates a preflight expression, keeping prepare-time resolution errors
/// while ignoring runtime errors from branches SQLite never executes on an
/// empty result.
fn preflight_eval(
    pager: &mut Pager,
    expr: &Expr,
    context: &RowContext<'_>,
) -> Result<()> {
    let mut hooks = ExecutorHooks { pager };
    match eval::eval_with(expr, context, &mut hooks) {
        // Runtime errors from branches SQLite never executes on an empty
        // result, including RAISE in a trigger body, are not failures here.
        Ok(_) | Err(Error::Message(_) | Error::Raise { .. }) => Ok(()),
        Err(err) => Err(err),
    }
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
            preflight_eval(pager, expr, &context)?;
        }
    }
    if let Some(filter) = &select.filter {
        preflight_eval(pager, filter, &context)?;
    }
    for group in &select.group_by {
        preflight_eval(pager, group, &context)?;
    }
    if let Some(having) = &select.having {
        preflight_eval(pager, having, &context)?;
    }
    for term in &select.order_by {
        preflight_eval(pager, &term.expr, &context)?;
    }
    if let Some(limit) = &select.limit {
        preflight_eval(pager, limit, &context)?;
    }
    if let Some(offset) = &select.offset {
        preflight_eval(pager, offset, &context)?;
    }
    Ok(())
}

/// Inlines a top-level select-list alias in a GROUP BY or ORDER BY term.
///
/// `resolve_aliases` keeps an alias unexpanded when the aliased expression
/// names a FROM table (to avoid capture in nested scopes); in the query's own
/// clause the later `resolve_order_expr` still expands it. Doing that here,
/// before the FROM clause is loaded, lets column pruning see the columns the
/// alias actually reads instead of falling back to decoding every column.
fn inline_select_alias(expr: &Expr, select: &Select) -> Expr {
    let (collation, inner) = match expr {
        Expr::Collate { expr, collation } => (Some(collation.as_str()), expr.as_ref()),
        other => (None, other),
    };
    if let Expr::Column { table: None, name } = inner {
        for item in &select.items {
            if let SelectItem::Expr {
                expr: alias_expr,
                alias: Some(alias),
            } = item
                && alias.eq_ignore_ascii_case(name)
            {
                return match collation {
                    Some(collation) => Expr::Collate {
                        expr: Box::new(alias_expr.clone()),
                        collation: collation.to_owned(),
                    },
                    None => alias_expr.clone(),
                };
            }
        }
    }
    expr.clone()
}

/// A source column or rowid that a simple WHERE predicate reads directly.
#[derive(Clone, Copy)]
enum FilterTarget {
    Column(usize),
    RowId(usize),
}

/// A direct `target op constant` WHERE comparison.
struct FastCompare {
    target: FilterTarget,
    op: BinaryOp,
    constant: Value,
    target_affinity: Option<Affinity>,
    collation: Collation,
    /// Whether the column appeared on the right-hand side of the comparison.
    reversed: bool,
}

/// A direct `target BETWEEN low AND high` WHERE predicate.
struct FastBetween {
    target: FilterTarget,
    low: Value,
    high: Value,
    low_target_affinity: Option<Affinity>,
    high_target_affinity: Option<Affinity>,
    low_collation: Collation,
    high_collation: Collation,
    not: bool,
}

/// A WHERE predicate compiled to direct row reads.
enum FastFilter {
    Compare(FastCompare),
    Between(FastBetween),
    And(Vec<FastFilter>),
}

/// Placeholder for a missing column value in a source row.
static NULL_FILTER_VALUE: Value = Value::Null;

fn is_filter_comparison(op: BinaryOp) -> bool {
    matches!(
        op,
        BinaryOp::Eq
            | BinaryOp::NotEq
            | BinaryOp::Lt
            | BinaryOp::LtEq
            | BinaryOp::Gt
            | BinaryOp::GtEq
    )
}

/// Strips parentheses from a simple expression.
fn strip_parentheses(mut expr: &Expr) -> &Expr {
    while let Expr::Parenthesized(inner) = expr {
        expr = inner;
    }
    expr
}

/// Resolves a plain column or rowid reference to its position in a source row.
///
/// Returns `None` for anything that needs the general evaluator: ambiguity,
/// merged `USING`/`NATURAL` columns, missing columns, or outer-scope rowids.
fn compile_filter_target(
    expr: &Expr,
    tables: &[SourceTable],
    has_outer: bool,
) -> Option<FilterTarget> {
    let Expr::Column { table, name } = strip_parentheses(expr) else {
        return None;
    };
    if name == "*" {
        return None;
    }
    let mut offset = 0usize;
    if let Some(qualifier) = table.as_deref() {
        let (skip, qualifier) = eval::outer_column_table(qualifier);
        if skip != 0 {
            return None;
        }
        let mut found: Option<FilterTarget> = None;
        for (table_index, source) in tables.iter().enumerate() {
            if source.name.eq_ignore_ascii_case(qualifier) {
                let candidate = if let Some(index) = source
                    .columns
                    .iter()
                    .position(|column| column.eq_ignore_ascii_case(name))
                {
                    Some(FilterTarget::Column(offset + index))
                } else if eval::is_rowid_name(name) && source.has_rowid {
                    Some(FilterTarget::RowId(table_index))
                } else {
                    None
                };
                if candidate.is_some() {
                    if found.is_some() {
                        return None;
                    }
                    found = candidate;
                }
            }
            offset += source.columns.len();
        }
        return found;
    }

    let mut found: Option<FilterTarget> = None;
    for source in tables {
        if let Some(index) = source.columns.iter().enumerate().find_map(|(index, column)| {
            (!source.hidden.get(index).copied().unwrap_or(false)
                && column.eq_ignore_ascii_case(name))
            .then_some(index)
        }) {
            if source.merged.get(index).is_some_and(Option::is_some) {
                return None;
            }
            if found.is_some() {
                return None;
            }
            found = Some(FilterTarget::Column(offset + index));
        }
        offset += source.columns.len();
    }
    if found.is_some() {
        return found;
    }
    // An unqualified rowid can fall through to an enclosing scope when the
    // current row is NULL-extended, so leave that to the general evaluator.
    // Otherwise SQLite resolves it when exactly one source has a rowid
    // (derived tables and WITHOUT ROWID tables do not count).
    if !has_outer && eval::is_rowid_name(name) {
        let mut rowid_source = None;
        for (index, source) in tables.iter().enumerate() {
            if !source.has_rowid {
                continue;
            }
            if rowid_source.is_some() {
                return None;
            }
            rowid_source = Some(index);
        }
        if let Some(index) = rowid_source {
            return Some(FilterTarget::RowId(index));
        }
    }
    None
}

/// Whether any clause of `select` itself (outside subquery bodies) contains
/// an unqualified rowid reference.
fn select_has_unqualified_rowid(select: &Select) -> bool {
    select.items.iter().any(|item| match item {
        SelectItem::Expr { expr, .. } => expr_has_unqualified_rowid(expr),
        SelectItem::Wildcard(_) => false,
    }) || select
        .filter
        .as_ref()
        .is_some_and(expr_has_unqualified_rowid)
        || select
            .group_by
            .iter()
            .any(expr_has_unqualified_rowid)
        || select
            .having
            .as_ref()
            .is_some_and(expr_has_unqualified_rowid)
        || select
            .order_by
            .iter()
            .any(|term| expr_has_unqualified_rowid(&term.expr))
        || select
            .window_defs
            .iter()
            .any(|def| window_has_unqualified_rowid(&def.spec))
}

/// Qualifies unqualified rowid references against the current SELECT scope,
/// falling through to enclosing scopes only when the current scope has no
/// shadowing column and no rowid-capable source. Mirrors SQLite's unqualified
/// rowid resolution so the evaluator sees an explicit table instead of
/// treating the pseudo-column as ambiguous.
fn qualify_unique_rowid_refs(
    select: &Select,
    tables: &[SourceTable],
    outer: Option<&RowContext<'_>>,
) -> Option<Select> {
    if !select_has_unqualified_rowid(select) {
        return None;
    }
    let sources = rowid_sources(tables);
    let changed = std::cell::Cell::new(false);
    let resolve = |table: Option<&str>, name: &str| -> Option<Expr> {
        if table.is_some() {
            return None;
        }
        let qualifier = resolve_rowid_qualifier(&sources, outer, name)?;
        changed.set(true);
        Some(Expr::Column {
            table: Some(qualifier),
            name: name.to_owned(),
        })
    };
    let mut qualified = select.clone();
    for item in &mut qualified.items {
        if let SelectItem::Expr { expr, .. } = item {
            *expr = rewrite_expr(expr, &resolve);
        }
    }
    if let Some(filter) = &mut qualified.filter {
        *filter = rewrite_expr(filter, &resolve);
    }
    for expr in &mut qualified.group_by {
        *expr = rewrite_expr(expr, &resolve);
    }
    if let Some(having) = &mut qualified.having {
        *having = rewrite_expr(having, &resolve);
    }
    for term in &mut qualified.order_by {
        term.expr = rewrite_expr(&term.expr, &resolve);
    }
    for def in &mut qualified.window_defs {
        rewrite_window_spec(&mut def.spec, &resolve);
    }
    changed.get().then_some(qualified)
}

/// Evaluates a plain literal operand, rejecting subquery-carried metadata
/// (which the general evaluator handles with its affinity/collation).
fn compile_filter_constant(expr: &Expr) -> Option<Value> {
    match strip_parentheses(expr) {
        Expr::Literal(literal) => match literal {
            Literal::Null => Some(Value::Null),
            Literal::Integer(value) => Some(Value::Integer(*value)),
            Literal::Real(value) => Some(Value::Real(*value)),
            Literal::Text(value) => Some(Value::Text(value.clone())),
            Literal::Blob(value) => Some(Value::Blob(value.clone())),
            Literal::SubqueryValue { .. } => None,
        },
        _ => None,
    }
}

fn compile_fast_compare(
    left: &Expr,
    op: BinaryOp,
    right: &Expr,
    tables: &[SourceTable],
    has_outer: bool,
    context: &RowContext<'_>,
) -> Option<FastCompare> {
    let (target, constant, target_on_left) =
        if let Some(target) = compile_filter_target(left, tables, has_outer)
            && let Some(constant) = compile_filter_constant(right)
        {
            (target, constant, true)
        } else if let Some(constant) = compile_filter_constant(left)
            && let Some(target) = compile_filter_target(right, tables, has_outer)
        {
            (target, constant, false)
        } else {
            return None;
        };
    let (left_affinity, right_affinity) = eval::comparison_affinities(left, right, context);
    let collation = eval::comparison_collation(left, right, context);
    let (target_affinity, constant_affinity) = if target_on_left {
        (left_affinity, right_affinity)
    } else {
        (right_affinity, left_affinity)
    };
    let constant = eval::apply_optional_affinity(constant, constant_affinity);
    Some(FastCompare {
        target,
        op,
        constant,
        target_affinity,
        collation,
        reversed: !target_on_left,
    })
}

fn compile_fast_between(
    value: &Expr,
    low: &Expr,
    high: &Expr,
    not: bool,
    tables: &[SourceTable],
    has_outer: bool,
    context: &RowContext<'_>,
) -> Option<FastBetween> {
    let target = compile_filter_target(value, tables, has_outer)?;
    let low_value = compile_filter_constant(low)?;
    let high_value = compile_filter_constant(high)?;
    let (low_target_affinity, low_affinity) =
        eval::comparison_affinities(value, low, context);
    let (high_target_affinity, high_affinity) =
        eval::comparison_affinities(value, high, context);
    Some(FastBetween {
        target,
        low: eval::apply_optional_affinity(low_value, low_affinity),
        high: eval::apply_optional_affinity(high_value, high_affinity),
        low_target_affinity,
        high_target_affinity,
        low_collation: eval::comparison_collation(value, low, context),
        high_collation: eval::comparison_collation(value, high, context),
        not,
    })
}

fn compile_fast_filter_expr(
    filter: &Expr,
    tables: &[SourceTable],
    has_outer: bool,
    context: &RowContext<'_>,
) -> Option<FastFilter> {
    match filter {
        Expr::Parenthesized(inner) => {
            compile_fast_filter_expr(inner, tables, has_outer, context)
        }
        Expr::Binary { left, op, right } if is_filter_comparison(*op) => {
            compile_fast_compare(left, *op, right, tables, has_outer, context)
                .map(FastFilter::Compare)
        }
        Expr::Binary {
            left,
            op: BinaryOp::And,
            right,
        } => {
            let left = compile_fast_filter_expr(left, tables, has_outer, context)?;
            let right = compile_fast_filter_expr(right, tables, has_outer, context)?;
            Some(FastFilter::And(vec![left, right]))
        }
        Expr::Between {
            expr,
            low,
            high,
            not,
        } => compile_fast_between(expr, low, high, *not, tables, has_outer, context)
            .map(FastFilter::Between),
        _ => None,
    }
}

/// Compiles a simple WHERE predicate so the per-row filter loop can read
/// source values directly without building a `RowContext` or evaluating
/// through the expression interpreter.
fn compile_fast_filter(
    filter: &Expr,
    tables: &[SourceTable],
    outer: Option<&RowContext<'_>>,
) -> Option<FastFilter> {
    let empty_values: Vec<Value> = Vec::new();
    let scope: Vec<TableRow<'_>> = tables
        .iter()
        .map(|table| TableRow {
            name: &table.name,
            columns: &table.columns,
            values: &empty_values,
            collations: &table.collations,
            affinities: &table.affinities,
            rowid: None,
            has_rowid: table.has_rowid,
            hidden: &table.hidden,
            merged: Vec::new(),
            aux: table.aux.as_deref(),
        })
        .collect();
    let context = RowContext::new(&scope);
    compile_fast_filter_expr(filter, tables, outer.is_some(), &context)
}

fn filter_target_value(target: FilterTarget, row: &SourceRow) -> Cow<'_, Value> {
    match target {
        FilterTarget::Column(index) => {
            Cow::Borrowed(row.values.get(index).unwrap_or(&NULL_FILTER_VALUE))
        }
        FilterTarget::RowId(table) => Cow::Owned(
            row.rowids
                .get(table)
                .copied()
                .flatten()
                .map_or(Value::Null, Value::Integer),
        ),
    }
}

fn compare_filter_value(
    field: &Value,
    constant: &Value,
    target_affinity: Option<Affinity>,
    op: BinaryOp,
    collation: Collation,
    reversed: bool,
    encoding: TextEncoding,
) -> Option<bool> {
    let converted: Cow<'_, Value> = match target_affinity {
        Some(affinity) => Cow::Owned(eval::apply_optional_affinity(field.clone(), Some(affinity))),
        None => Cow::Borrowed(field),
    };
    let ordering = match (converted.as_ref(), constant) {
        (Value::Integer(left), Value::Integer(right)) => left.cmp(right),
        _ => converted
            .as_ref()
            .compare_with_encoding(constant, collation, encoding)?,
    };
    let ordering = if reversed {
        ordering.reverse()
    } else {
        ordering
    };
    Some(match op {
        BinaryOp::Eq => ordering == Ordering::Equal,
        BinaryOp::NotEq => ordering != Ordering::Equal,
        BinaryOp::Lt => ordering == Ordering::Less,
        BinaryOp::LtEq => ordering != Ordering::Greater,
        BinaryOp::Gt => ordering == Ordering::Greater,
        BinaryOp::GtEq => ordering != Ordering::Less,
        _ => false,
    })
}

fn eval_fast_filter(filter: &FastFilter, row: &SourceRow, encoding: TextEncoding) -> bool {
    match filter {
        FastFilter::Compare(compare) => {
            let field = filter_target_value(compare.target, row);
            compare_filter_value(
                field.as_ref(),
                &compare.constant,
                compare.target_affinity,
                compare.op,
                compare.collation,
                compare.reversed,
                encoding,
            ) == Some(true)
        }
        FastFilter::Between(between) => {
            let field = filter_target_value(between.target, row);
            let low = compare_filter_value(
                field.as_ref(),
                &between.low,
                between.low_target_affinity,
                BinaryOp::GtEq,
                between.low_collation,
                false,
                encoding,
            );
            let high = compare_filter_value(
                field.as_ref(),
                &between.high,
                between.high_target_affinity,
                BinaryOp::LtEq,
                between.high_collation,
                false,
                encoding,
            );
            let result = match (low, high) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            };
            if between.not {
                result == Some(false)
            } else {
                result == Some(true)
            }
        }
        FastFilter::And(predicates) => predicates
            .iter()
            .all(|predicate| eval_fast_filter(predicate, row, encoding)),
    }
}

/// Fills a reusable scope buffer for a row when a WHERE predicate needs the
/// general evaluator, avoiding a fresh scope allocation per row.
fn fill_filter_scope<'a>(
    scope: &mut Vec<TableRow<'a>>,
    tables: &'a [SourceTable],
    row: &'a SourceRow,
    has_merged: bool,
) {
    scope.clear();
    let mut offset = 0;
    for (index, table) in tables.iter().enumerate() {
        let width = table.columns.len();
        let merged = if has_merged && table.merged.iter().any(Option::is_some) {
            table
                .merged
                .iter()
                .map(|merge| {
                    merge.as_ref().map(|merge| eval::MergedValue {
                        value: merge.eval(&row.values),
                        collation: merge.collation(),
                        affinity: merge.affinity(),
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        scope.push(TableRow {
            name: &table.name,
            columns: &table.columns,
            values: row.values.get(offset..offset + width).unwrap_or(&[]),
            collations: &table.collations,
            affinities: &table.affinities,
            rowid: row.rowids.get(index).copied().flatten(),
            hidden: &table.hidden,
            has_rowid: table.has_rowid,
            merged,
            aux: table.aux.as_deref(),
        });
        offset += width;
    }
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
    // Column pruning must see the columns a GROUP BY / ORDER BY alias reads,
    // not the alias name. Resolve the same top-level alias the local group_by
    // and resolve_order_term do later, on a temporary copy so clause semantics
    // are unchanged.
    let needed = {
        let mut resolved = select.clone();
        for group in &mut resolved.group_by {
            *group = inline_select_alias(group, &alias_scope);
        }
        for term in &mut resolved.order_by {
            term.expr = inline_select_alias(&term.expr, &alias_scope);
        }
        NeededColumns::collect(&resolved)
    };
    let mut source = load_from_hinted(
        pager,
        &select.from,
        select.filter.as_ref(),
        outer,
        row_cap,
        &order_hint,
        Some(&needed),
    )?;
    let qualified_select = qualify_unique_rowid_refs(select, &source.tables, outer);
    let select = qualified_select.as_ref().unwrap_or(select);
    validate_qualified_ambiguity(select, &source.tables)?;

    if let Some(filter) = &select.filter {
        let filter = resolve_where_aliases(pager, filter, select, &source.tables)?;
        let encoding = pager.header().text_encoding;
        let mut kept = Vec::with_capacity(source.rows.len());
        if let Some(fast) = compile_fast_filter(&filter, &source.tables, outer) {
            for row in source.rows.drain(..) {
                pager.exec_check()?;
                if eval_fast_filter(&fast, &row, encoding) {
                    kept.push(row);
                }
            }
        } else {
            let keep_flags = {
                let tables = &source.tables;
                let has_merged = tables
                    .iter()
                    .any(|table| table.merged.iter().any(Option::is_some));
                let mut scope: Vec<TableRow<'_>> = Vec::with_capacity(tables.len());
                let mut hooks = ExecutorHooks { pager: &mut *pager };
                let mut keep_flags = Vec::with_capacity(source.rows.len());
                for row in &source.rows {
                    fill_filter_scope(&mut scope, tables, row, has_merged);
                    let context = RowContext::nested(&scope, outer);
                    keep_flags
                        .push(eval::is_truthy(&eval::eval_with(&filter, &context, &mut hooks)?));
                }
                keep_flags
            };
            kept.extend(
                source
                    .rows
                    .drain(..)
                    .zip(keep_flags)
                    .filter_map(|(row, keep)| keep.then_some(row)),
            );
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
    // Fast path: plain SELECT projection with no aggregates/windows/order/
    // distinct/limit. Avoids EvalRow/KeyedRow vectors for common scans and
    // INSERT ... SELECT shapes.
    if !aggregate_query
        && !select.distinct
        && order_terms.is_empty()
        && select.limit.is_none()
        && select.window_defs.is_empty()
        && select.having.is_none()
        && !select
            .items
            .iter()
            .any(|item| matches!(item, SelectItem::Expr { expr, .. } if contains_window(expr)))
        && !select.filter.as_ref().is_some_and(contains_window)
        && !select.group_by.iter().any(contains_window)
    {
        if source.rows.is_empty() {
            preflight_empty_select_subqueries(pager, select, &source, outer)?;
        }
        let start = offset.min(source.rows.len());
        let mut out = Vec::with_capacity(source.rows.len().saturating_sub(start));
        let has_merged = source
            .tables
            .iter()
            .any(|table| table.merged.iter().any(Option::is_some));
        let mut scope: Vec<TableRow<'_>> = Vec::with_capacity(source.tables.len());
        for row in source.rows.iter().skip(start) {
            pager.exec_check()?;
            fill_filter_scope(&mut scope, &source.tables, row, has_merged);
            let context = RowContext::nested(&scope, outer);
            let mut projected = Vec::with_capacity(select.items.len());
            for item in &select.items {
                match item {
                    SelectItem::Wildcard(qualifier) => {
                        projected.extend(visible_row_values_for(
                            &source,
                            row,
                            qualifier.as_deref(),
                        )?);
                    }
                    SelectItem::Expr { expr, .. } => {
                        let mut hooks = ExecutorHooks { pager: &mut *pager };
                        projected.push(eval::eval_with(expr, &context, &mut hooks)?);
                    }
                }
            }
            out.push(projected);
        }
        return Ok(SelectOutput {
            result: QueryResult { columns, rows: out },
            columns: column_metas,
        });
    }
    // Bare columns in a grouped query follow the row of the query's last
    // min()/max() extremum, when there is one.
    let extrema = query_extrema(select, &order_terms);
    let extremum = extrema.last();
    let mut eval_rows: Vec<EvalRow> = Vec::with_capacity(if aggregate_query {
        0
    } else {
        source.rows.len()
    });
    if aggregate_query {
        for group in group_indices(&source, &group_by, &group_collations, outer, pager)? {
            let group_rows: Vec<&SourceRow> = if extremum.is_some() || having.is_some() {
                group.iter().map(|&index| &source.rows[index]).collect()
            } else {
                Vec::new()
            };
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
        item_windows.iter().all(std::vec::Vec::is_empty) && order_windows.iter().all(std::vec::Vec::is_empty);
    let lazy_limit = if !select.distinct && no_windows {
        limit.map(|l| l.saturating_add(offset))
    } else {
        None
    };

    let preselected = lazy_limit.is_some();
    let simple_projection =
        !select.distinct && no_windows && order_terms.is_empty() && lazy_limit.is_none();
    let (mut rows, direct_rows): (Vec<KeyedRow>, Option<Vec<Vec<Value>>>) =
        if let Some(boundary) = lazy_limit {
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
                (out, None)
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
                            super::order::Pagination {
                                offset,
                                limit: wanted,
                            },
                        )
                    } else {
                        let mut keyed: Vec<(Vec<SortKey>, usize)> =
                            Vec::with_capacity(eval_rows.len());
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
                (out, None)
            }
        } else if simple_projection {
            // Plain SELECT without ORDER BY/DISTINCT/windows/LIMIT: project rows
            // directly and avoid per-row sort-key allocations.
            let mut out = Vec::with_capacity(eval_rows.len().saturating_sub(offset));
            for eval_row in eval_rows.iter().skip(offset) {
                pager.exec_check()?;
                out.push(project_lazy_row(select, eval_row, &source, outer, pager)?);
            }
            (Vec::new(), Some(out))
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
                let mut projected = Vec::with_capacity(select.items.len());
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
                            let expr =
                                substitute_window_values(expr, windows, &mut counter, row_index);
                            projected.push(eval_eval_row(&expr, eval_row, &source, outer, pager)?);
                        }
                    }
                }
                rows.push((order_keys, projected));
            }
            (rows, None)
        };

    if let Some(rows) = direct_rows {
        return Ok(SelectOutput {
            result: QueryResult { columns, rows },
            columns: column_metas,
        });
    }

    if !select.distinct
        && let Some(limit) = limit
    {
        let boundary = limit.saturating_add(offset);
        if rows.len() > boundary {
            if order_terms.is_empty() {
                // No ORDER BY: keep the natural scan order, which is what
                // SQLite returns for a scalar subquery's first row.
                rows.truncate(boundary);
            } else if lazy_limit.is_none() {
                rows = top_n_rows(rows, &order_terms, boundary);
            }
        } else if !order_terms.is_empty() && lazy_limit.is_none() {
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
    let mut projected = Vec::with_capacity(select.items.len());
    if let Some(group) = &eval_row.group {
        for item in &select.items {
            match item {
                SelectItem::Wildcard(qualifier) => {
                    let qualifier = qualifier.as_deref();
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
                }
                SelectItem::Expr { expr, .. } => {
                    projected.push(eval_eval_row(expr, eval_row, source, outer, pager)?);
                }
            }
        }
        return Ok(projected);
    }

    let index = eval_row.row.expect("plain rows have a source row");
    let row = &source.rows[index];
    let has_merged = source
        .tables
        .iter()
        .any(|table| table.merged.iter().any(Option::is_some));
    let mut scope: Vec<TableRow<'_>> = Vec::with_capacity(source.tables.len());
    fill_filter_scope(&mut scope, &source.tables, row, has_merged);
    let context = RowContext::nested(&scope, outer);
    for item in &select.items {
        match item {
            SelectItem::Wildcard(qualifier) => {
                projected.extend(visible_row_values_for(
                    source,
                    row,
                    qualifier.as_deref(),
                )?);
            }
            SelectItem::Expr { expr, .. } => {
                let mut hooks = ExecutorHooks { pager: &mut *pager };
                projected.push(eval::eval_with(expr, &context, &mut hooks)?);
            }
        }
    }
    Ok(projected)
}

// ---------------------------------------------------------------------------
// Vectorized execution
// ---------------------------------------------------------------------------

/// The validated inputs shared by the buffered and streaming vectorized
/// SELECT paths.
struct VectorSelectPlan {
    info: TableInfo,
    layout: ColumnLayout,
    bounds: Option<(Option<i64>, Option<i64>)>,
    decode_columns: Option<Vec<usize>>,
    aggregate_query: bool,
    has_limit: bool,
    exact_prefilter: Option<RecordPrefilter>,
}

/// Runs the vectorized single-table SELECT shape checks once.
///
/// Returns `None` whenever anything is outside the fast path, so the caller
/// falls back to [`execute_select_scalar`].
#[allow(clippy::too_many_lines)]
fn prepare_vector_select(pager: &mut Pager, select: &Select) -> Result<Option<VectorSelectPlan>> {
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
                .map_or(true, |resolved| !vector_expr_supported(&resolved, &info))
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

    let exact_prefilter = if pager.header().text_encoding == TextEncoding::Utf8 {
        select
            .filter
            .as_ref()
            .and_then(|expr| compile_exact_prefilter(expr, &info, &layout))
    } else {
        None
    };
    let exact_filter = exact_prefilter.is_some();
    let rowid_filter_covered = bounds.is_some()
        && select
            .filter
            .as_ref()
            .is_some_and(|filter| rowid_bounds_cover_filter(filter, &info));
    let decode_columns =
        vector_decode_columns(select, &info, !exact_filter && !rowid_filter_covered);
    Ok(Some(VectorSelectPlan {
        info,
        layout,
        bounds,
        decode_columns,
        aggregate_query,
        has_limit,
        exact_prefilter,
    }))
}

/// Runs a SELECT through the vectorized pipeline when it is supported.
///
/// Returns `None` whenever anything is outside the fast path, so the caller
/// falls back to [`execute_select_scalar`].
pub(in crate::exec) fn try_vector_select(
    pager: &mut Pager,
    select: &Select,
) -> Result<Option<QueryResult>> {
    let Some(plan) = prepare_vector_select(pager, select)? else {
        return Ok(None);
    };
    let VectorSelectPlan {
        info,
        layout,
        bounds,
        decode_columns,
        aggregate_query,
        has_limit,
        exact_prefilter,
    } = plan;
    if aggregate_query {
        return vector_aggregate(
            pager,
            select,
            &info,
            &layout,
            bounds,
            decode_columns.as_deref(),
            exact_prefilter.as_ref(),
        );
    }
    if has_limit {
        let Some((specs, reverse_ties)) = resolve_vector_order_specs(select, &info, pager) else {
            return Ok(None);
        };
        // Invalid or unbounded LIMIT/OFFSET falls back to the scalar path,
        // preserving its exact error and full-sort behavior.
        let Ok((Some(limit), offset)) = row_limits(pager, select) else {
            return Ok(None);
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
            reverse_ties,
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

/// Runs a SELECT through the streaming vectorized projection path when it is
/// supported, delivering rows to `sink` instead of materializing them.
///
/// Returns `None` before calling `sink` whenever the query is outside the
/// streaming fast path, so the caller can execute the ordinary path once.
pub(in crate::exec) fn execute_select_streaming(
    pager: &mut Pager,
    select: &Select,
    sink: &mut dyn RowSink,
) -> Result<Option<()>> {
    check_join_tables(&select.from)?;
    if !vector_enabled() {
        return Ok(None);
    }
    let Some(plan) = prepare_vector_select(pager, select)? else {
        return Ok(None);
    };
    if plan.aggregate_query || plan.has_limit {
        return Ok(None);
    }
    vector_project_stream(
        pager,
        select,
        &plan.info,
        &plan.layout,
        plan.bounds,
        plan.decode_columns.as_deref(),
        sink,
    )
}

#[derive(Default)]
struct DecodeColumnCollector {
    wildcard: bool,
    unsupported: bool,
    names: std::collections::BTreeSet<String>,
}

impl DecodeColumnCollector {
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

/// Physical columns referenced by a vectorized single-table SELECT.
///
/// Returns `None` when every column has to be decoded: a wildcard, an
/// unsupported expression, or a name that does not map to a declared column
/// (such as a rowid pseudo-column). GROUP BY and ORDER BY aliases and
/// ordinals are resolved before collecting their columns.
fn vector_decode_columns(
    select: &Select,
    info: &TableInfo,
    include_filter: bool,
) -> Option<Vec<usize>> {

    let mut collector = DecodeColumnCollector::default();
    for item in &select.items {
        match item {
            SelectItem::Wildcard(_) => collector.wildcard = true,
            SelectItem::Expr { expr, .. } => collector.add(expr),
        }
    }
    if include_filter
        && let Some(filter) = &select.filter
    {
        collector.add(filter);
    }
    for expr in &select.group_by {
        match resolve_order_expr(expr, select) {
            Ok(resolved) => collector.add(&resolved),
            Err(_) => return None,
        }
    }
    if let Some(having) = &select.having {
        collector.add(having);
    }
    for term in &select.order_by {
        match resolve_order_expr(&term.expr, select) {
            Ok(resolved) => collector.add(&resolved),
            Err(_) => return None,
        }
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

/// Whether every column a prefilter inspects is a direct stored column of
/// `info` (not a rowid alias, default-filled or generated column).
fn prefilter_columns_are_direct(
    info: &TableInfo,
    layout: &ColumnLayout,
    prefilter: &RecordPrefilter,
) -> bool {
    if prefilter.is_empty() || info.without_rowid || info.vtab.is_some() {
        return false;
    }
    let Some(def) = info.def.as_ref() else {
        return false;
    };
    if def.columns.iter().any(|column| column.generated.is_some()) {
        return false;
    }
    if layout.columns.len() != info.columns.len()
        || !layout
            .columns
            .iter()
            .zip(&info.columns)
            .all(|(layout, column)| layout.eq_ignore_ascii_case(column))
    {
        return false;
    }
    prefilter.columns().all(|column| {
        column < info.columns.len()
            && !info.alias_indices.contains(&column)
            && !info.defaults.iter().any(|(target, _)| *target == column)
    })
}

/// Whether every column a prefilter inspects is a direct stored column of
/// `info` that is decoded into the batch.
fn prefilter_is_safe(
    info: &TableInfo,
    layout: &ColumnLayout,
    decode_columns: Option<&[usize]>,
    prefilter: &RecordPrefilter,
) -> bool {
    prefilter_columns_are_direct(info, layout, prefilter)
        && prefilter.columns().all(|column| {
            decode_columns.is_none_or(|columns| columns.contains(&column))
        })
}

/// Whether an exact prefilter inspects only direct stored columns of `info`.
///
/// Exact prefilters evaluate filter-only columns straight from the raw record,
/// so those columns do not need to be in `decode_columns`.
fn prefilter_is_safe_exact(
    info: &TableInfo,
    layout: &ColumnLayout,
    prefilter: &RecordPrefilter,
) -> bool {
    prefilter.is_exact() && prefilter_columns_are_direct(info, layout, prefilter)
}

/// Compiles `expr` into an exact prefilter when it is safe to use against
/// `info`.
fn compile_exact_prefilter(
    expr: &Expr,
    info: &TableInfo,
    layout: &ColumnLayout,
) -> Option<RecordPrefilter> {
    let filter = Filter::compile(expr, layout);
    let prefilter = filter.exact_prefilter(layout)?;
    prefilter_is_safe_exact(info, layout, &prefilter).then_some(prefilter)
}

pub(in crate::exec) fn vector_input(
    info: &TableInfo,
    layout: &ColumnLayout,
    filter: Option<&Expr>,
    bounds: Option<(Option<i64>, Option<i64>)>,
    decode_columns: Option<&[usize]>,
) -> Result<VectorInput> {
    vector_input_with_exact(info, layout, filter, bounds, decode_columns, None)
}

/// Builds a vector input, reusing an already compiled exact prefilter when
/// the caller has one for the same filter and layout.
pub(in crate::exec) fn vector_input_with_exact(
    info: &TableInfo,
    layout: &ColumnLayout,
    filter: Option<&Expr>,
    bounds: Option<(Option<i64>, Option<i64>)>,
    decode_columns: Option<&[usize]>,
    exact_prefilter: Option<&RecordPrefilter>,
) -> Result<VectorInput> {
    vector_input_with_exact_inner(
        info,
        layout,
        filter,
        bounds,
        decode_columns,
        exact_prefilter,
        false,
    )
}

/// Like [`vector_input_with_exact`], but when `for_count` is set the scan is
/// built with [`TableScan::new_for_count`], skipping the decode fields that
/// `count_rows` never reads. `for_count` is only an optimization hint: the
/// caller still checks the count conditions afterwards, and batch scans
/// materialize the decode fields on demand, so a scan built this way stays
/// correct if the count path is not taken.
fn vector_input_with_exact_inner(
    info: &TableInfo,
    layout: &ColumnLayout,
    filter: Option<&Expr>,
    bounds: Option<(Option<i64>, Option<i64>)>,
    decode_columns: Option<&[usize]>,
    exact_prefilter: Option<&RecordPrefilter>,
    for_count: bool,
) -> Result<VectorInput> {
    // When the rowid scan bounds exactly enforce the whole WHERE clause, the
    // residual filter (and any prefilter) is redundant.
    let filter = match filter {
        Some(expr) if bounds.is_some() && rowid_bounds_cover_filter(expr, info) => None,
        other => other,
    };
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
    let mut compiled_filter = None;
    let mut exact_authoritative = false;
    if let Some(prefilter) = exact_prefilter
        && filter.is_some()
        && crate::storage::record::current_text_encoding() == TextEncoding::Utf8
    {
        spec.prefilter = Some(prefilter.clone());
        exact_authoritative = true;
    } else if let Some(expr) = filter {
        let filter = Filter::compile(expr, layout);
        if crate::storage::record::current_text_encoding() == TextEncoding::Utf8
            && let Some(prefilter) = filter.exact_prefilter(layout)
            && prefilter_is_safe_exact(info, layout, &prefilter)
        {
            spec.prefilter = Some(prefilter);
            exact_authoritative = true;
        } else if let Some(prefilter) = filter.prefilter(layout)
            && prefilter_is_safe(info, layout, decode_columns, &prefilter)
        {
            spec.prefilter = Some(prefilter);
        }
        compiled_filter = Some(filter);
    }
    Ok(VectorInput {
        scan: if for_count {
            TableScan::new_for_count(spec)
        } else {
            TableScan::new(spec)
        },
        filter: if exact_authoritative {
            None
        } else {
            compiled_filter
        },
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
    while let Some(scanned) = input.scan.next_batch(pager)? {
        let batch = match &input.filter {
            Some(filter) => {
                let filtered = filter.apply(&scanned, &input.layout)?;
                drop(scanned);
                filtered
            }
            None => scanned,
        };
        let projected = project.apply_owned(batch, &input.layout)?;
        projected.into_rows_into(&mut rows);
    }
    Ok(Some(QueryResult { columns, rows }))
}

pub(in crate::exec) fn vector_project_stream(
    pager: &mut Pager,
    select: &Select,
    info: &TableInfo,
    layout: &ColumnLayout,
    bounds: Option<(Option<i64>, Option<i64>)>,
    decode_columns: Option<&[usize]>,
    sink: &mut dyn RowSink,
) -> Result<Option<()>> {
    let Some(expressions) = vector_item_expressions(select, info, false) else {
        return Ok(None);
    };
    let columns = output_columns(&vector_source(info), select)?;
    let project = Project::new(expressions);
    let mut input = vector_input(info, layout, select.filter.as_ref(), bounds, decode_columns)?;

    sink.columns(&columns)?;
    while let Some(scanned) = input.scan.next_batch(pager)? {
        let batch = match &input.filter {
            Some(filter) => {
                let filtered = filter.apply(&scanned, &input.layout)?;
                drop(scanned);
                filtered
            }
            None => scanned,
        };
        let projected = project.apply_owned(batch, &input.layout)?;
        if projected.width() == 1 && projected.len() == projected.physical_len() {
            sink.column(projected.physical_column(0).unwrap_or(&[]))?;
        } else {
            projected.for_each_row(|row| sink.row(row))?;
        }
    }
    Ok(Some(()))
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
    metas: &[ColumnMeta],
    encoding: TextEncoding,
    rows: &mut [Vec<Value>],
) -> bool {
    if select.order_by.is_empty() {
        return true;
    }
    let mut specs = Vec::with_capacity(select.order_by.len());
    for term in &select.order_by {
        // Only simple output-column references/collate-free terms are handled.
        if matches!(&term.expr, Expr::Collate { .. }) || term.nulls.is_some() {
            return false;
        }
        let Some(index) = vector_order_column(select, columns, &term.expr) else {
            return false;
        };
        let collation = metas
            .get(index)
            .and_then(|meta| meta.collation)
            .unwrap_or_default();
        specs.push((index, collation, term.descending));
    }
    rows.sort_by(|a, b| {
        for (index, collation, desc) in &specs {
            let av = a.get(*index).unwrap_or(&Value::Null);
            let bv = b.get(*index).unwrap_or(&Value::Null);
            let mut ord = av.sort_cmp_with_encoding(bv, *collation, encoding);
            if *desc {
                ord = ord.reverse();
            }
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
        std::cmp::Ordering::Equal
    });
    true
}

/// Whether `expr` is exactly `count(*)`.
fn is_count_star_call(expr: &Expr) -> bool {
    matches!(
        expr,
        Expr::Function {
            name,
            args,
            distinct: false,
            order_by,
        } if name.eq_ignore_ascii_case("count")
            && order_by.is_empty()
            && args.len() == 1
            && matches!(&args[0], Expr::Column { table: None, name } if name == "*")
    )
}

/// Whether `expr` is a plain aggregate call whose raw argument the fused
/// keyless aggregate scan can fold.
fn is_simple_raw_aggregate_call(expr: &Expr) -> bool {
    let Expr::Function {
        name,
        args,
        distinct,
        order_by,
    } = expr
    else {
        return false;
    };
    if *distinct || !order_by.is_empty() || args.len() != 1 {
        return false;
    }
    let is_count = name.eq_ignore_ascii_case("count");
    if !is_count
        && !name.eq_ignore_ascii_case("sum")
        && !name.eq_ignore_ascii_case("avg")
        && !name.eq_ignore_ascii_case("total")
    {
        return false;
    }
    match &args[0] {
        Expr::Column { table, name } if name == "*" => is_count && table.is_none(),
        Expr::Column { .. } => true,
        _ => false,
    }
}

/// Builds the fused keyless raw aggregate plan when the whole query shape is
/// supported: no GROUP BY/HAVING/ORDER BY/DISTINCT/window, a SELECT list of
/// plain count/sum/avg/total calls, and either no WHERE or an exact prefilter
/// over direct stored columns.
fn keyless_raw_aggregate_plan(
    select: &Select,
    info: &TableInfo,
    layout: &ColumnLayout,
    input: &VectorInput,
    aggregate: &HashAggregate,
) -> Option<KeylessRawPlan> {
    if !select.group_by.is_empty()
        || select.having.is_some()
        || !select.order_by.is_empty()
        || select.distinct
        || !select.window_defs.is_empty()
        || input.filter.is_some()
        || !input.scan.has_only_exact_prefilter()
    {
        return None;
    }
    if !select.items.iter().all(|item| match item {
        SelectItem::Expr { expr, .. } => is_simple_raw_aggregate_call(expr),
        SelectItem::Wildcard(_) => false,
    }) {
        return None;
    }
    let plan = aggregate.keyless_raw_plan()?;
    if let Some(column) = plan.column()
        && (column >= info.columns.len()
            || info.alias_indices.contains(&column)
            || info.defaults.iter().any(|(index, _)| *index == column)
            || layout.affinities.get(column) == Some(&Affinity::Real))
    {
        return None;
    }
    Some(plan)
}

#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn vector_aggregate(
    pager: &mut Pager,
    select: &Select,
    info: &TableInfo,
    layout: &ColumnLayout,
    bounds: Option<(Option<i64>, Option<i64>)>,
    decode_columns: Option<&[usize]>,
    exact_prefilter: Option<&RecordPrefilter>,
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

    // A keyless `SELECT count(*)` needs no aggregate machinery beyond the
    // direct count scan, so answer it before building accumulator layouts.
    // Every count condition that does not depend on the built input is
    // checked up front; when they all hold, the scan can skip building the
    // decode fields `count_rows` never reads. The remaining conditions
    // (`input.filter`, exact prefilter) are still checked below, and batch
    // scans materialize the decode fields on demand if the count path is
    // not taken.
    let count_candidate = pager.header().text_encoding == TextEncoding::Utf8
        && select.group_by.is_empty()
        && having.is_none()
        && select.order_by.is_empty()
        && !select.distinct
        && select.window_defs.is_empty()
        && select.items.len() == 1
        && matches!(&select.items[0], SelectItem::Expr { expr, .. } if is_count_star_call(expr));
    let mut input = vector_input_with_exact_inner(
        info,
        layout,
        select.filter.as_ref(),
        bounds,
        decode_columns,
        exact_prefilter,
        count_candidate,
    )?;
    if pager.header().text_encoding == TextEncoding::Utf8
        && select.group_by.is_empty()
        && having.is_none()
        && select.order_by.is_empty()
        && !select.distinct
        && select.window_defs.is_empty()
        && select.items.len() == 1
        && matches!(&select.items[0], SelectItem::Expr { expr, .. } if is_count_star_call(expr))
        && input.filter.is_none()
        && input.scan.has_only_exact_prefilter()
    {
        let count = input.scan.count_rows(pager)?;
        return Ok(Some(QueryResult {
            columns,
            rows: vec![vec![Value::Integer(count)]],
        }));
    }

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

    let mut aggregate = HashAggregate::new(
        group_by,
        aggregates,
        layout.clone(),
        group_collations,
        pager.header().text_encoding,
    );
    let raw_plan = if pager.header().text_encoding == TextEncoding::Utf8 {
        keyless_raw_aggregate_plan(select, info, layout, &input, &aggregate)
    } else {
        None
    };
    if let Some(plan) = raw_plan {
        input.scan.fold_keyless_raw(pager, &mut aggregate, plan)?;
    } else {
        while let Some(batch) = input.scan.next_batch(pager)? {
            let batch = match &input.filter {
                Some(filter) => filter.apply(&batch, &input.layout)?,
                None => batch,
            };
            aggregate.push(&batch)?;
        }
    }
    let grouped = aggregate.finish()?;
    let grouped = match &having {
        Some(having) => Filter::general(having).apply(&grouped, &synthetic)?,
        None => grouped,
    };
    let mut rows = Vec::new();
    Project::new(projected)
        .apply_owned(grouped, &synthetic)?
        .into_rows_into(&mut rows);
    if !select.order_by.is_empty() {
        let metas = output_column_metas(&vector_source(info), select, None);
        if !sort_vector_aggregate_rows(
            select,
            &columns,
            &metas,
            pager.header().text_encoding,
            &mut rows,
        ) {
            return Ok(None);
        }
    }
    Ok(Some(QueryResult { columns, rows }))
}

/// Which table a synthetic join column comes from.
#[derive(Clone, Copy)]
enum JoinFlatSource {
    Left(usize),
    Right(usize),
}

/// Synthetic column name for a compact joined layout.
fn join_flat_column_name(index: usize) -> String {
    format!("__join_flat_{index}")
}

/// Resolves a column reference across the two joined tables, returning its
/// side and declared column index.
///
/// Returns `None` for ambiguity, unknown names and rowid pseudo-columns, so
/// the scalar path keeps handling those.
fn resolve_join_column(
    table: Option<&str>,
    name: &str,
    left: &TableInfo,
    right: &TableInfo,
) -> Option<(usize, usize)> {
    if name == "*" {
        return None;
    }
    if let Some(qualifier) = table {
        let is_left = qualifier.eq_ignore_ascii_case(&left.name);
        let is_right = qualifier.eq_ignore_ascii_case(&right.name);
        if is_left == is_right {
            return None;
        }
        if is_left {
            return left
                .columns
                .iter()
                .position(|column| column.eq_ignore_ascii_case(name))
                .map(|index| (0, index));
        }
        return right
            .columns
            .iter()
            .position(|column| column.eq_ignore_ascii_case(name))
            .map(|index| (1, index));
    }
    let left_index = left
        .columns
        .iter()
        .position(|column| column.eq_ignore_ascii_case(name));
    let right_index = right
        .columns
        .iter()
        .position(|column| column.eq_ignore_ascii_case(name));
    match (left_index, right_index) {
        (Some(_), Some(_)) | (None, None) => None,
        (Some(index), None) => Some((0, index)),
        (None, Some(index)) => Some((1, index)),
    }
}

/// Records the columns read by a join expression and rejects constructs the
/// narrow joined vector path does not handle.
fn collect_join_expr_columns(
    expr: &Expr,
    left: &TableInfo,
    right: &TableInfo,
    left_needed: &mut [bool],
    right_needed: &mut [bool],
) -> Option<()> {
    match expr {
        Expr::Column { table, name } => {
            let (side, index) = resolve_join_column(table.as_deref(), name, left, right)?;
            if side == 0 {
                *left_needed.get_mut(index)? = true;
            } else {
                *right_needed.get_mut(index)? = true;
            }
            Some(())
        }
        Expr::Literal(_) | Expr::TriggerValue { .. } | Expr::Parameter(_) => Some(()),
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => {
            collect_join_expr_columns(expr, left, right, left_needed, right_needed)
        }
        Expr::Binary {
            left: lhs,
            right: rhs,
            ..
        } => {
            collect_join_expr_columns(lhs, left, right, left_needed, right_needed)?;
            collect_join_expr_columns(rhs, left, right, left_needed, right_needed)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_join_expr_columns(expr, left, right, left_needed, right_needed)?;
            collect_join_expr_columns(low, left, right, left_needed, right_needed)?;
            collect_join_expr_columns(high, left, right, left_needed, right_needed)
        }
        Expr::InList { expr, list, .. } => {
            collect_join_expr_columns(expr, left, right, left_needed, right_needed)?;
            for item in list {
                collect_join_expr_columns(item, left, right, left_needed, right_needed)?;
            }
            Some(())
        }
        Expr::Function {
            args, order_by, ..
        } => {
            if !order_by.is_empty() {
                return None;
            }
            for arg in args {
                if matches!(arg, Expr::Column { table: None, name } if name == "*") {
                    continue;
                }
                collect_join_expr_columns(arg, left, right, left_needed, right_needed)?;
            }
            Some(())
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            collect_join_expr_columns(expr, left, right, left_needed, right_needed)?;
            collect_join_expr_columns(pattern, left, right, left_needed, right_needed)?;
            if let Some(escape) = escape {
                collect_join_expr_columns(escape, left, right, left_needed, right_needed)?;
            }
            Some(())
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            if let Some(base) = base {
                collect_join_expr_columns(base, left, right, left_needed, right_needed)?;
            }
            for (when, then) in whens {
                collect_join_expr_columns(when, left, right, left_needed, right_needed)?;
                collect_join_expr_columns(then, left, right, left_needed, right_needed)?;
            }
            if let Some(else_expr) = else_expr {
                collect_join_expr_columns(else_expr, left, right, left_needed, right_needed)?;
            }
            Some(())
        }
        Expr::Raise { message, .. } => {
            if let Some(message) = message {
                collect_join_expr_columns(message, left, right, left_needed, right_needed)?;
            }
            Some(())
        }
        Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::InSubquery { .. }
        | Expr::InTable { .. }
        | Expr::Row(_)
        | Expr::Filter { .. }
        | Expr::Window { .. } => None,
    }
}

/// Records and validates the columns read by a left-only WHERE clause.
fn collect_join_filter_columns(
    expr: &Expr,
    left: &TableInfo,
    left_needed: &mut [bool],
) -> Option<()> {
    match expr {
        Expr::Column { table, name } => {
            if name == "*" {
                return None;
            }
            let qualifier = table.as_deref()?;
            if !qualifier.eq_ignore_ascii_case(&left.name) {
                return None;
            }
            let index = left
                .columns
                .iter()
                .position(|column| column.eq_ignore_ascii_case(name))?;
            *left_needed.get_mut(index)? = true;
            Some(())
        }
        Expr::Literal(_) | Expr::TriggerValue { .. } | Expr::Parameter(_) => Some(()),
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => collect_join_filter_columns(expr, left, left_needed),
        Expr::Binary { left: lhs, right, .. } => {
            collect_join_filter_columns(lhs, left, left_needed)?;
            collect_join_filter_columns(right, left, left_needed)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_join_filter_columns(expr, left, left_needed)?;
            collect_join_filter_columns(low, left, left_needed)?;
            collect_join_filter_columns(high, left, left_needed)
        }
        Expr::InList { expr, list, .. } => {
            collect_join_filter_columns(expr, left, left_needed)?;
            for item in list {
                collect_join_filter_columns(item, left, left_needed)?;
            }
            Some(())
        }
        Expr::Function {
            args, order_by, ..
        } => {
            if !order_by.is_empty() {
                return None;
            }
            for arg in args {
                if matches!(arg, Expr::Column { table: None, name } if name == "*") {
                    continue;
                }
                collect_join_filter_columns(arg, left, left_needed)?;
            }
            Some(())
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            collect_join_filter_columns(expr, left, left_needed)?;
            collect_join_filter_columns(pattern, left, left_needed)?;
            if let Some(escape) = escape {
                collect_join_filter_columns(escape, left, left_needed)?;
            }
            Some(())
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            if let Some(base) = base {
                collect_join_filter_columns(base, left, left_needed)?;
            }
            for (when, then) in whens {
                collect_join_filter_columns(when, left, left_needed)?;
                collect_join_filter_columns(then, left, left_needed)?;
            }
            if let Some(else_expr) = else_expr {
                collect_join_filter_columns(else_expr, left, left_needed)?;
            }
            Some(())
        }
        Expr::Raise { message, .. } => {
            if let Some(message) = message {
                collect_join_filter_columns(message, left, left_needed)?;
            }
            Some(())
        }
        Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::InSubquery { .. }
        | Expr::InTable { .. }
        | Expr::Row(_)
        | Expr::Filter { .. }
        | Expr::Window { .. } => None,
    }
}

/// Rewrites an expression to use the compact joined layout's synthetic
/// columns.
fn rewrite_join_expr(
    expr: &Expr,
    left: &TableInfo,
    right: &TableInfo,
    left_slots: &[Option<usize>],
    right_slots: &[Option<usize>],
) -> Option<Expr> {
    let ctx = JoinRewriteCtx { left, right, left_slots, right_slots };
    Some(match expr {
        Expr::Column { table, name } => rewrite_join_column(
            table.as_deref(), name, left, right, left_slots, right_slots,
        )?,
        Expr::Literal(literal) => Expr::Literal(literal.clone()),
        Expr::TriggerValue {
            literal,
            collation,
            affinity,
        } => Expr::TriggerValue {
            literal: literal.clone(),
            collation: collation.clone(),
            affinity: affinity.clone(),
        },
        Expr::Parameter(parameter) => Expr::Parameter(parameter.clone()),
        Expr::Unary { op, expr } => Expr::Unary {
            op: *op,
            expr: Box::new(rewrite_join_expr(expr, left, right, left_slots, right_slots)?),
        },
        Expr::Parenthesized(expr) => Expr::Parenthesized(Box::new(rewrite_join_expr(
            expr, left, right, left_slots, right_slots,
        )?)),
        Expr::Collate { expr, collation } => Expr::Collate {
            expr: Box::new(rewrite_join_expr(expr, left, right, left_slots, right_slots)?),
            collation: collation.clone(),
        },
        Expr::Cast { expr, type_name } => Expr::Cast {
            expr: Box::new(rewrite_join_expr(expr, left, right, left_slots, right_slots)?),
            type_name: type_name.clone(),
        },
        Expr::Binary { left: lhs, op, right: rhs } => Expr::Binary {
            left: Box::new(rewrite_join_expr(lhs, left, right, left_slots, right_slots)?),
            op: *op,
            right: Box::new(rewrite_join_expr(rhs, left, right, left_slots, right_slots)?),
        },
        Expr::Between {
            expr,
            low,
            high,
            not,
        } => Expr::Between {
            expr: Box::new(rewrite_join_expr(expr, left, right, left_slots, right_slots)?),
            low: Box::new(rewrite_join_expr(low, left, right, left_slots, right_slots)?),
            high: Box::new(rewrite_join_expr(high, left, right, left_slots, right_slots)?),
            not: *not,
        },
        Expr::InList { expr, list, not } => Expr::InList {
            expr: Box::new(rewrite_join_expr(expr, left, right, left_slots, right_slots)?),
            list: list
                .iter()
                .map(|item| rewrite_join_expr(item, left, right, left_slots, right_slots))
                .collect::<Option<Vec<_>>>()?,
            not: *not,
        },
        Expr::Function {
            name,
            args,
            distinct,
            order_by,
        } => {
            if !order_by.is_empty() {
                return None;
            }
            rewrite_join_function(ctx, name, args, *distinct)?
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => rewrite_join_like(ctx, expr, pattern, escape.as_deref())?,
        Expr::Case {
            base,
            whens,
            else_expr,
        } => rewrite_join_case(ctx, base.as_deref(), whens, else_expr.as_deref())?,
        Expr::Raise { action, message } => {
            let message = match message {
                Some(message) => Some(Box::new(rewrite_join_expr(
                    message, left, right, left_slots, right_slots,
                )?)),
                None => None,
            };
            Expr::Raise {
                action: *action,
                message,
            }
        }
        Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::InSubquery { .. }
        | Expr::InTable { .. }
        | Expr::Row(_)
        | Expr::Filter { .. }
        | Expr::Window { .. } => return None,
    })
}

/// Converts one left-hand probe value the way the join equality would, then
/// applies the right rowid alias's INTEGER affinity.
fn join_rowid_probe_key(value: &Value, conversion: Option<Affinity>) -> Option<i64> {
    if value.is_null() || value.is_nan() {
        return None;
    }
    if let Value::Integer(rowid) = value
        && !matches!(conversion, Some(Affinity::Text | Affinity::Real))
    {
        return Some(*rowid);
    }
    let value = eval::apply_optional_affinity(value.clone(), conversion);
    if value.is_null() || value.is_nan() {
        return None;
    }
    match value.apply_affinity(Affinity::Integer) {
        Value::Integer(rowid) => Some(rowid),
        _ => None,
    }
}

/// Like [`join_rowid_probe_key`] for an INTEGER rowid key, skipping the
/// temporary `Value` when no affinity conversion can change the result.
#[inline]
fn join_rowid_probe_key_int(rowid: i64, conversion: Option<Affinity>) -> Option<i64> {
    if !matches!(conversion, Some(Affinity::Text | Affinity::Real)) {
        return Some(rowid);
    }
    join_rowid_probe_key(&Value::Integer(rowid), conversion)
}

/// Projected decode state for right-hand rows fetched during a rowid probe.
struct JoinProbeDecode {
    encoding: TextEncoding,
    mask: Vec<bool>,
    decode_any: bool,
    scratch: Option<crate::exec::executor::ProjectedDecodeScratch>,
}

impl JoinProbeDecode {
    fn new(info: &TableInfo, mut mask: Vec<bool>) -> Option<Self> {
        for &index in &info.alias_indices {
            if let Some(slot) = mask.get_mut(index) {
                *slot = false;
            }
        }
        let decode_any = mask.iter().any(|&needed| needed);
        let scratch = if decode_any {
            Some(crate::exec::executor::ProjectedDecodeScratch::new(
                info.def.as_ref()?,
                &mask,
            ))
        } else {
            None
        };
        Some(Self {
            encoding: TextEncoding::Utf8,
            mask,
            decode_any,
            scratch,
        })
    }

    fn with_encoding(mut self, encoding: TextEncoding) -> Self {
        self.encoding = encoding;
        self
    }

    fn decode_into(
        &self,
        info: &TableInfo,
        payload: &[u8],
        rowid: i64,
        out: &mut [Value],
    ) -> Result<()> {
        if self.decode_any {
            let def = info
                .def
                .as_ref()
                .expect("projected decode requires a table definition");
            let scratch = self
                .scratch
                .as_ref()
                .expect("projected decode scratch initialized");
            scratch.decode_row_projected_into(
                def,
                payload,
                self.encoding,
                Some(rowid),
                &self.mask,
                out,
            )?;
        }
        for &index in &info.alias_indices {
            if let Some(slot) = out.get_mut(index) {
                *slot = Value::Integer(rowid);
            }
        }
        Ok(())
    }
}

/// Direct decode of the single right-hand column read by the fused join
/// grouping fast path.
#[derive(Clone, Copy)]
enum DirectJoinGroupDecode {
    Rowid { column: usize },
    Stored {
        column: usize,
        field: usize,
        real_affinity: bool,
    },
}

/// Outcome of advancing the monotonic right rowid probe cursor.
enum RightProbeStep {
    Matched,
    Ahead,
    Exhausted,
}

fn decode_right_probe_row(
    bytes: &[u8],
    rowid: i64,
    direct: Option<DirectJoinGroupDecode>,
    decode: &JoinProbeDecode,
    right_info: &TableInfo,
    encoding: TextEncoding,
    right_values: &mut [Value],
) -> Result<()> {
    match direct {
        Some(DirectJoinGroupDecode::Rowid { column }) => {
            if let Some(slot) = right_values.get_mut(column) {
                *slot = Value::Integer(rowid);
            }
            Ok(())
        }
        Some(DirectJoinGroupDecode::Stored {
            column,
            field,
            real_affinity,
        }) => {
            let mut value = match record::raw_field(bytes, field)? {
                Some(raw) => raw.decode(encoding)?,
                None => Value::Null,
            };
            if real_affinity
                && let Value::Integer(integer) = value
            {
                value = Value::Real(integer as f64);
            }
            if let Some(slot) = right_values.get_mut(column) {
                *slot = value;
            }
            Ok(())
        }
        None => decode.decode_into(right_info, bytes, rowid, right_values),
    }
}

/// Advances the right rowid probe to `wanted`, returning whether it matched.
#[allow(clippy::too_many_arguments)]
fn step_right_rowid_probe(
    cursor: &mut crate::storage::btree::TableCursor<'_>,
    pending: &mut Option<(i64, Vec<u8>)>,
    wanted: i64,
    right_has_flat: bool,
    direct_right: Option<DirectJoinGroupDecode>,
    decode: &JoinProbeDecode,
    right_info: &TableInfo,
    encoding: TextEncoding,
    right_values: &mut [Value],
) -> Result<RightProbeStep> {
    loop {
        if let Some((found, bytes)) = pending.take() {
            if found < wanted {
                continue;
            }
            if found == wanted {
                if right_has_flat {
                    decode_right_probe_row(
                        &bytes,
                        found,
                        direct_right,
                        decode,
                        right_info,
                        encoding,
                        right_values,
                    )?;
                }
                return Ok(RightProbeStep::Matched);
            }
            *pending = Some((found, bytes));
            return Ok(RightProbeStep::Ahead);
        }
        let next = cursor.next_row_ref();
        match next {
            Some(Ok((found, bytes))) => {
                if found < wanted {
                    continue;
                }
                if found == wanted {
                    if right_has_flat {
                        decode_right_probe_row(
                            &bytes,
                            found,
                            direct_right,
                            decode,
                            right_info,
                            encoding,
                            right_values,
                        )?;
                    }
                    return Ok(RightProbeStep::Matched);
                }
                *pending = Some((found, bytes.into_owned()));
                return Ok(RightProbeStep::Ahead);
            }
            Some(Err(err)) => return Err(err),
            None => return Ok(RightProbeStep::Exhausted),
        }
    }
}

/// Whether a strict rowid comparison does not saturate its bound.
///
/// `rowid_bounds` uses `saturating_add(1)` for `>` and `saturating_sub(1)` for
/// `<`, which leaves the extreme rowid inside the scan range even though the
/// comparison rejects it. Such a predicate must stay as a residual filter.
fn rowid_comparison_bounds_are_exact(op: BinaryOp, rowid_on_left: bool, value: i64) -> bool {
    let exclusive_lower = matches!(
        (rowid_on_left, op),
        (true, BinaryOp::Gt) | (false, BinaryOp::Lt)
    );
    let exclusive_upper = matches!(
        (rowid_on_left, op),
        (true, BinaryOp::Lt) | (false, BinaryOp::Gt)
    );
    if exclusive_lower {
        value < i64::MAX
    } else if exclusive_upper {
        value > i64::MIN
    } else {
        true
    }
}

/// Whether a WHERE clause is a conjunction of integer rowid comparisons, so
/// the rowid scan bounds already enforce it exactly.
fn rowid_bounds_cover_filter(expr: &Expr, info: &TableInfo) -> bool {
    match expr {
        Expr::Binary {
            left,
            op: BinaryOp::And,
            right,
        } => rowid_bounds_cover_filter(left, info) && rowid_bounds_cover_filter(right, info),
        Expr::Between {
            expr,
            low,
            high,
            not: false,
        } => {
            is_rowid_column(expr, info)
                && integer_constant(low).is_some()
                && integer_constant(high).is_some()
        }
        Expr::Binary { left, op, right } => {
            if !matches!(
                op,
                BinaryOp::Eq | BinaryOp::Gt | BinaryOp::GtEq | BinaryOp::Lt | BinaryOp::LtEq
            ) {
                return false;
            }
            if is_rowid_column(left, info) {
                integer_constant(right).is_some_and(|value| {
                    rowid_comparison_bounds_are_exact(*op, true, value)
                })
            } else { is_rowid_column(right, info) && integer_constant(left).is_some_and(|value| {
                    rowid_comparison_bounds_are_exact(*op, false, value)
                }) }
        }
        _ => false,
    }
}

/// Number of entries in the direct-mapped integer group cache.
const JOIN_GROUP_INT_CACHE_LEN: usize = 256;

/// Group counters for the fused join shape `GROUP BY column % divisor` with a
/// single `count(*)` aggregate.
///
/// Integer keys (including integral REALs, which SQLite groups with the equal
/// INTEGER) are indexed through a small direct-mapped cache in front of a hash
/// map. Any other key is looked up with the same comparison rules the general
/// aggregate uses.
struct JoinModCountGroups {
    keys: Vec<Value>,
    counts: Vec<i64>,
    int_groups: HashMap<i64, usize>,
    real_groups: HashMap<u64, usize>,
    other_groups: Vec<usize>,
    int_cache_keys: [i64; JOIN_GROUP_INT_CACHE_LEN],
    int_cache_groups: [u32; JOIN_GROUP_INT_CACHE_LEN],
    null_group: Option<usize>,
    encoding: TextEncoding,
}

impl JoinModCountGroups {
    fn new(encoding: TextEncoding) -> Self {
        Self {
            keys: Vec::new(),
            counts: Vec::new(),
            int_groups: HashMap::new(),
            real_groups: HashMap::new(),
            other_groups: Vec::new(),
            int_cache_keys: [0; JOIN_GROUP_INT_CACHE_LEN],
            int_cache_groups: [u32::MAX; JOIN_GROUP_INT_CACHE_LEN],
            null_group: None,
            encoding,
        }
    }

    #[inline]
    fn add(&mut self, raw: &Value, divisor: i64) {
        let key = eval_mod(raw, divisor);
        self.add_key(key);
    }

    #[inline]
    fn cached_int_group(&self, key: i64) -> Option<usize> {
        let slot = (key as u64 as usize) & (JOIN_GROUP_INT_CACHE_LEN - 1);
        let group = self.int_cache_groups[slot];
        if group != u32::MAX && self.int_cache_keys[slot] == key {
            Some(group as usize)
        } else {
            None
        }
    }

    #[inline]
    fn cache_int_group(&mut self, key: i64, group: usize) {
        let slot = (key as u64 as usize) & (JOIN_GROUP_INT_CACHE_LEN - 1);
        self.int_cache_keys[slot] = key;
        self.int_cache_groups[slot] = group as u32;
    }

    #[inline]
    fn add_integer(&mut self, integer: i64, original: Value) {
        if let Some(group) = self.cached_int_group(integer) {
            self.counts[group] += 1;
            return;
        }
        let group = if let Some(&group) = self.int_groups.get(&integer) { group } else {
            let group = self.keys.len();
            self.keys.push(original);
            self.counts.push(0);
            self.int_groups.insert(integer, group);
            group
        };
        self.cache_int_group(integer, group);
        self.counts[group] += 1;
    }

    #[inline]
    fn add_null(&mut self) {
        let group = if let Some(group) = self.null_group { group } else {
            let group = self.keys.len();
            self.keys.push(Value::Null);
            self.counts.push(0);
            self.null_group = Some(group);
            group
        };
        self.counts[group] += 1;
    }

    #[inline]
    fn add_real(&mut self, real: f64) {
        let bits = if real == 0.0 {
            0.0_f64.to_bits()
        } else {
            real.to_bits()
        };
        let group = if let Some(&group) = self.real_groups.get(&bits) { group } else {
            let group = self.keys.len();
            self.keys.push(Value::Real(real));
            self.counts.push(0);
            self.real_groups.insert(bits, group);
            group
        };
        self.counts[group] += 1;
    }

    fn add_key(&mut self, key: Value) {
        match key {
            Value::Null => self.add_null(),
            Value::Integer(integer) => {
                self.add_integer(integer, Value::Integer(integer));
            }
            Value::Real(real) => {
                if real.is_nan() {
                    self.add_null();
                } else if real.is_finite()
                    && (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&real)
                    && real.fract() == 0.0
                {
                    let integer = real as i64;
                    // Keep the first-seen REAL representation for output while
                    // grouping it with equal INTEGER keys, like HashAggregate.
                    self.add_integer(integer, Value::Real(real));
                } else {
                    self.add_real(real);
                }
            }
            key => {
                if let Some(group) = self.other_groups.iter().copied().find(|&group| {
                    self.keys[group].sort_cmp_with_encoding(&key, Collation::Binary, self.encoding)
                        == Ordering::Equal
                }) {
                    self.counts[group] += 1;
                    return;
                }
                let group = self.keys.len();
                self.keys.push(key);
                self.counts.push(1);
                self.other_groups.push(group);
            }
        }
    }

    fn into_batch(mut self, collation: Collation) -> Batch {
        let mut order: Vec<usize> = (0..self.keys.len()).collect();
        order.sort_by(
            |&left, &right| match (&self.keys[left], &self.keys[right]) {
                (Value::Integer(left), Value::Integer(right)) => left.cmp(right),
                _ => self.keys[left].sort_cmp_with_encoding(
                    &self.keys[right],
                    collation,
                    self.encoding,
                ),
            },
        );
        let mut key_column = Vec::with_capacity(order.len());
        let mut count_column = Vec::with_capacity(order.len());
        for index in order {
            key_column.push(std::mem::replace(&mut self.keys[index], Value::Null));
            count_column.push(Value::Integer(self.counts[index]));
        }
        Batch::from_columns(vec![key_column, count_column])
    }
}

/// Fused rowid-join into the vector aggregate for plain inner joins whose
/// right table is probed by rowid or an INTEGER PRIMARY KEY alias.
///
/// Returns `None` for any shape outside the narrow supported subset so the
/// scalar join path keeps handling it.
#[allow(clippy::too_many_lines)]
fn try_vector_join_aggregate(
    pager: &mut Pager,
    select: &Select,
) -> Result<Option<QueryResult>> {
    if select.with.is_some()
        || select.values.is_some()
        || select.distinct
        || !select.window_defs.is_empty()
        || select.from.len() != 2
        || select.having.is_some()
        || select.limit.is_some()
        || select.offset.is_some()
        || !is_aggregate_query(select)
    {
        return Ok(None);
    }
    if select
        .items
        .iter()
        .any(|item| !matches!(item, SelectItem::Expr { .. }))
    {
        return Ok(None);
    }
    let first = &select.from[0];
    let second = &select.from[1];
    if !matches!(first.source, TableSource::Table(_))
        || !matches!(second.source, TableSource::Table(_))
        || first.join != JoinKind::Plain
        || !matches!(first.constraint, JoinConstraint::None)
        || first.natural
        || !first.column_aliases.is_empty()
        || first.indexed_by.is_some()
        || !matches!(second.join, JoinKind::Plain | JoinKind::Inner)
        || second.natural
        || !matches!(second.constraint, JoinConstraint::On(_))
        || !second.column_aliases.is_empty()
        || second.indexed_by.is_some()
    {
        return Ok(None);
    }
    for table_ref in &select.from {
        if table_ref
            .schema
            .as_deref()
            .is_some_and(|schema| !schema.eq_ignore_ascii_case("main"))
        {
            return Ok(None);
        }
        if table_ref.schema.is_none() {
            let name = table_ref.table_name().unwrap_or_default();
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
    }
    let Ok(left_info) = table_info(pager, first) else {
        return Ok(None);
    };
    let Ok(right_info) = table_info(pager, second) else {
        return Ok(None);
    };
    if left_info.name.eq_ignore_ascii_case(&right_info.name) {
        return Ok(None);
    }
    for info in [&left_info, &right_info] {
        if info.without_rowid || info.vtab.is_some() || info.def.is_none() {
            return Ok(None);
        }
        if info
            .def
            .as_ref()
            .is_some_and(|def| def.columns.iter().any(|column| column.generated.is_some()))
        {
            return Ok(None);
        }
    }

    let Some(on) = join_on(second) else {
        return Ok(None);
    };
    if split_conjuncts(on).len() != 1 {
        return Ok(None);
    }
    let equalities = join_equalities(Some(on), &right_info);
    let [(left_key_expr, right_column)] = equalities.as_slice() else {
        return Ok(None);
    };
    if !right_info.alias_indices.contains(right_column) {
        return Ok(None);
    }
    let Expr::Column {
        table: left_key_table,
        name: left_key_name,
    } = left_key_expr
    else {
        return Ok(None);
    };
    let Some((left_key_side, left_probe_column)) = resolve_join_column(
        left_key_table.as_deref(),
        left_key_name,
        &left_info,
        &right_info,
    ) else {
        return Ok(None);
    };
    // The join key must be a column of the left table.
    if left_key_side != 0
        || left_info
            .columns
            .get(left_probe_column)
            .is_none_or(|column| !column.eq_ignore_ascii_case(left_key_name))
    {
        return Ok(None);
    }
    if select
        .filter
        .as_ref()
        .is_some_and(|filter| !only_references(filter, &left_info.name))
    {
        return Ok(None);
    }

    let mut group_by = Vec::with_capacity(select.group_by.len());
    for expr in &select.group_by {
        let Ok(resolved) = resolve_order_expr(expr, select) else {
            return Ok(None);
        };
        if contains_aggregate(&resolved) {
            return Ok(None);
        }
        group_by.push(resolved);
    }
    if select
        .filter
        .as_ref()
        .is_some_and(contains_aggregate)
    {
        return Ok(None);
    }

    let mut left_scan_needed = vec![false; left_info.columns.len()];
    left_scan_needed[left_probe_column] = true;
    if let Some(filter) = &select.filter
        && collect_join_filter_columns(filter, &left_info, &mut left_scan_needed).is_none()
    {
        return Ok(None);
    }

    let mut flat_left = vec![false; left_info.columns.len()];
    let mut flat_right = vec![false; right_info.columns.len()];
    for expr in &group_by {
        if collect_join_expr_columns(expr, &left_info, &right_info, &mut flat_left, &mut flat_right)
            .is_none()
        {
            return Ok(None);
        }
    }
    let mut item_expressions = Vec::with_capacity(select.items.len());
    for item in &select.items {
        let SelectItem::Expr { expr, .. } = item else {
            return Ok(None);
        };
        if collect_join_expr_columns(expr, &left_info, &right_info, &mut flat_left, &mut flat_right)
            .is_none()
        {
            return Ok(None);
        }
        item_expressions.push(expr.clone());
    }

    let mut flat_sources = Vec::new();
    let mut flat_columns = Vec::new();
    let mut flat_collations = Vec::new();
    let mut flat_affinities = Vec::new();
    let mut left_slots = vec![None; left_info.columns.len()];
    let mut right_slots = vec![None; right_info.columns.len()];
    for (index, &needed) in flat_left.iter().enumerate() {
        if needed {
            let slot = flat_columns.len();
            left_slots[index] = Some(slot);
            flat_columns.push(join_flat_column_name(slot));
            flat_collations.push(
                left_info
                    .collations
                    .get(index)
                    .copied()
                    .unwrap_or_default(),
            );
            flat_affinities.push(
                left_info
                    .affinities
                    .get(index)
                    .copied()
                    .unwrap_or(Affinity::Blob),
            );
            flat_sources.push(JoinFlatSource::Left(index));
            left_scan_needed[index] = true;
        }
    }
    for (index, &needed) in flat_right.iter().enumerate() {
        if needed {
            let slot = flat_columns.len();
            right_slots[index] = Some(slot);
            flat_columns.push(join_flat_column_name(slot));
            flat_collations.push(
                right_info
                    .collations
                    .get(index)
                    .copied()
                    .unwrap_or_default(),
            );
            flat_affinities.push(
                right_info
                    .affinities
                    .get(index)
                    .copied()
                    .unwrap_or(Affinity::Blob),
            );
            flat_sources.push(JoinFlatSource::Right(index));
        }
    }
    let flat_layout = ColumnLayout {
        table: "__rs_join".to_owned(),
        columns: flat_columns,
        collations: flat_collations,
        affinities: flat_affinities,
        has_rowid: false,
    };

    let mut rewritten_group_by = Vec::with_capacity(group_by.len());
    for expr in &group_by {
        let Some(rewritten) =
            rewrite_join_expr(expr, &left_info, &right_info, &left_slots, &right_slots)
        else {
            return Ok(None);
        };
        rewritten_group_by.push(rewritten);
    }
    let mut rewritten_items = Vec::with_capacity(item_expressions.len());
    for expr in &item_expressions {
        let Some(rewritten) =
            rewrite_join_expr(expr, &left_info, &right_info, &left_slots, &right_slots)
        else {
            return Ok(None);
        };
        rewritten_items.push(rewritten);
    }

    let mut aggregates: Vec<AggregateSpec> = Vec::new();
    for expression in &rewritten_items {
        if collect_aggregates(expression, &mut aggregates).is_err() {
            return Ok(None);
        }
    }
    if aggregates.iter().any(|spec| spec.check_arity().is_err()) {
        return Ok(None);
    }

    let flat_table = flat_layout.table_row(&[]);
    let flat_context = RowContext::new(std::slice::from_ref(&flat_table));
    let group_collations: Vec<Collation> = rewritten_group_by
        .iter()
        .map(|expr| eval::sort_collation(expr, &flat_context))
        .collect();
    let mut synthetic = ColumnLayout {
        table: flat_layout.table.clone(),
        columns: Vec::new(),
        collations: Vec::new(),
        affinities: Vec::new(),
        has_rowid: false,
    };
    for (index, expression) in rewritten_group_by.iter().enumerate() {
        synthetic.columns.push(group_column_name(index));
        synthetic.collations.push(group_collations[index]);
        synthetic.affinities.push(
            eval::expression_affinity(expression, &flat_context).unwrap_or(Affinity::Blob),
        );
    }
    for index in 0..aggregates.len() {
        synthetic.columns.push(aggregate_column_name(index));
        synthetic.collations.push(Collation::Binary);
        synthetic.affinities.push(Affinity::Blob);
    }

    let mut projected = Vec::with_capacity(rewritten_items.len());
    for expression in &rewritten_items {
        match substitute_vector_expr(expression, &rewritten_group_by, &aggregates) {
            Ok(expression) => projected.push(expression),
            Err(_) => return Ok(None),
        }
    }

    let count_star_only = aggregates.len() == 1
        && aggregates[0].name.eq_ignore_ascii_case("count")
        && crate::exec::vector::aggregate::is_star_argument(&aggregates[0].arg)
        && aggregates[0].separator.is_none();
    let direct_count = count_star_only
        && rewritten_group_by.is_empty()
        && projected.len() == 1
        && matches!(
            &projected[0],
            Expr::Column { table: None, name } if name == &aggregate_column_name(0)
        )
        && select.order_by.is_empty();
    let direct_group = if count_star_only
        && rewritten_group_by.len() == 1
        && group_collations.first().copied() == Some(Collation::Binary)
    {
        match &rewritten_group_by[0] {
            Expr::Binary {
                left,
                op: BinaryOp::Rem,
                right,
            } => match (left.as_ref(), right.as_ref()) {
                (Expr::Column { table: None, name }, Expr::Literal(Literal::Integer(divisor))) => {
                    flat_layout
                        .columns
                        .iter()
                        .position(|column| column.eq_ignore_ascii_case(name))
                        .map(|slot| (slot, *divisor))
                }
                _ => None,
            },
            _ => None,
        }
    } else {
        None
    };

    let mut source_meta = vector_source(&left_info);
    source_meta.tables.push(SourceTable::new(
        right_info.name.clone(),
        right_info.columns.clone(),
        right_info.collations.clone(),
        right_info.affinities.clone(),
    ));
    let columns = output_columns(&source_meta, select)?;
    let output_metas = output_column_metas(&source_meta, select, None);
    if !select.order_by.is_empty()
        && !sort_vector_aggregate_rows(
            select,
            &columns,
            &output_metas,
            pager.header().text_encoding,
            &mut Vec::new(),
        ) {
        return Ok(None);
    }

    let left_layout = ColumnLayout {
        table: left_info.name.clone(),
        columns: left_info.columns.clone(),
        collations: left_info.collations.clone(),
        affinities: left_info.affinities.clone(),
        has_rowid: true,
    };
    let bounds = select
        .filter
        .as_ref()
        .and_then(|filter| rowid_bounds(filter, &left_info));
    let left_decode_columns: Vec<usize> = left_scan_needed
        .iter()
        .enumerate()
        .filter_map(|(index, &needed)| needed.then_some(index))
        .collect();
    let left_source = vector_source(&left_info);
    let left_conversion = eval::affinity_pair(
        expression_affinity(left_key_expr, &left_source.tables),
        Some(Affinity::Integer),
    )
    .0;
    let encoding = pager.header().text_encoding;
    let decode = match JoinProbeDecode::new(&right_info, flat_right.clone()) {
        Some(decode) => decode.with_encoding(encoding),
        None => return Ok(None),
    };
    let direct_group_collation = group_collations.first().copied().unwrap_or_default();
    let mut aggregate = if direct_count || direct_group.is_some() {
        None
    } else {
        Some(HashAggregate::new(
            rewritten_group_by,
            aggregates,
            flat_layout,
            group_collations,
            encoding,
        ))
    };
    let mut direct_count_rows: i64 = 0;
    let mut group_counts = direct_group.map(|_| JoinModCountGroups::new(encoding));
    let right_has_flat = flat_right.iter().any(|&needed| needed);
    let flat_width = flat_sources.len();
    let batch_width = flat_width.max(1);
    let right_width = right_info.columns.len();
    let mut right_values = vec![Value::Null; right_width];
    let mut root_checked = false;
    let mut last_key: Option<i64> = None;
    let mut exhausted = false;

    let direct_group_decode = if right_info.defaults.is_empty() {
        direct_group.and_then(|(slot, _)| {
            let JoinFlatSource::Right(column) = *flat_sources.get(slot)? else {
                return None;
            };
            if flat_right
                .iter()
                .enumerate()
                .any(|(index, &needed)| needed && index != column)
            {
                return None;
            }
            if right_info.alias_indices.contains(&column) {
                Some(DirectJoinGroupDecode::Rowid { column })
            } else {
                let def = right_info.def.as_ref()?;
                let layout = crate::exec::executor::stored_layout(def);
                let field = layout.iter().position(|&stored| stored == column)?;
                Some(DirectJoinGroupDecode::Stored {
                    column,
                    field,
                    real_affinity: right_info.affinities.get(column) == Some(&Affinity::Real),
                })
            }
        })
    } else {
        None
    };

    let direct_left_rowid = (direct_count || direct_group.is_some())
        && left_info.alias_indices.contains(&left_probe_column)
        && flat_left.iter().all(|&needed| !needed)
        && left_info.defaults.is_empty()
        && match &select.filter {
            None => true,
            Some(filter) => bounds.is_some() && rowid_bounds_cover_filter(filter, &left_info),
        };
    // When both sides are the same table and both join keys are rowids, every
    // left row has exactly one matching right row, so a bare count never needs
    // to probe the right b-tree.
    let count_same_table = direct_count
        && left_info.root == right_info.root
        && !matches!(left_conversion, Some(Affinity::Text | Affinity::Real));

    if direct_left_rowid {
        let start = bounds.and_then(|bounds| bounds.0);
        let end = bounds.and_then(|bounds| bounds.1);
        let validation_targets: Vec<record::FieldTarget> = left_decode_columns
            .iter()
            .map(|&field| record::FieldTarget { field, out: field })
            .collect();
        let mut rowids: Vec<i64> = Vec::with_capacity(1024);
        let mut next_rowid = start;
        let mut done = false;
        while !done {
            rowids.clear();
            let mut visited = 0usize;
            {
                let mut cursor = match next_rowid {
                    Some(rowid) => {
                        crate::storage::btree::TableCursor::seek(pager, left_info.root, rowid)?
                    }
                    None => crate::storage::btree::TableCursor::new(pager, left_info.root)?,
                };
                while rowids.len() < 1024 {
                    let Some(row) = cursor.next_row_ref() else {
                        done = true;
                        break;
                    };
                    let (rowid, payload) = row?;
                    if let Some(end) = end
                        && rowid > end
                    {
                        done = true;
                        break;
                    }
                    let payload = payload.as_ref();
                    record::visit_fields(payload, &validation_targets, |_, raw| {
                        if raw.is_text() {
                            std::str::from_utf8(raw.bytes)
                                .map_err(|_| Error::Unsupported("non-UTF-8 text"))?;
                        }
                        Ok(())
                    })?;
                    rowids.push(rowid);
                    visited += 1;
                }
                if !left_info.name.is_empty() {
                    pager.record_scan(
                        &left_info.name,
                        None,
                        i64::try_from(visited).unwrap_or(i64::MAX),
                    );
                }
            }
            if rowids.is_empty() {
                if done {
                    break;
                }
                continue;
            }
            if !done {
                next_rowid = rowids.last().and_then(|rowid| rowid.checked_add(1));
                if next_rowid.is_none() {
                    done = true;
                }
            }
            if count_same_table {
                direct_count_rows += i64::try_from(rowids.len()).unwrap_or(i64::MAX);
                continue;
            }
            {
                let mut cursor: Option<crate::storage::btree::TableCursor<'_>> = None;
                let mut pending: Option<(i64, Vec<u8>)> = None;
                for &rowid in &rowids {
                    let Some(wanted) = join_rowid_probe_key_int(rowid, left_conversion) else {
                        continue;
                    };
                    if last_key.is_some_and(|last| wanted <= last) {
                        cursor = None;
                        pending = None;
                        exhausted = false;
                    }
                    last_key = Some(wanted);
                    let mut matched = false;
                    if !exhausted {
                        if cursor.is_none() {
                            if !root_checked {
                                crate::storage::table::check_root_page(pager, right_info.root)?;
                                root_checked = true;
                            }
                            cursor = Some(crate::storage::btree::TableCursor::seek(
                                pager,
                                right_info.root,
                                wanted,
                            )?);
                        }
                        match step_right_rowid_probe(
                            cursor.as_mut().expect("cursor is open"),
                            &mut pending,
                            wanted,
                            right_has_flat,
                            direct_group_decode,
                            &decode,
                            &right_info,
                            encoding,
                            &mut right_values,
                        )? {
                            RightProbeStep::Matched => matched = true,
                            RightProbeStep::Ahead => {}
                            RightProbeStep::Exhausted => {
                                cursor = None;
                                exhausted = true;
                            }
                        }
                    }
                    if !matched {
                        continue;
                    }
                    if direct_count {
                        direct_count_rows += 1;
                        continue;
                    }
                    if let Some((slot, divisor)) = direct_group {
                        let JoinFlatSource::Right(column) = flat_sources[slot] else {
                            unreachable!("direct left scan only groups by right columns");
                        };
                        let raw = right_values.get(column).unwrap_or(&VALUE_NONE);
                        group_counts
                            .as_mut()
                            .expect("direct group accumulator initialized")
                            .add(raw, divisor);
                    }
                }
            }
        }
    } else {
        let mut input = vector_input(
            &left_info,
            &left_layout,
            select.filter.as_ref(),
            bounds,
            Some(&left_decode_columns),
        )?;
        while let Some(batch) = input.scan.next_batch(pager)? {
            let batch = match &input.filter {
                Some(filter) => filter.apply(&batch, &input.layout)?,
                None => batch,
            };
            if batch.is_empty() {
                continue;
            }
            let mut columns: Vec<Vec<Value>> = if direct_count || direct_group.is_some() {
                Vec::new()
            } else {
                (0..batch_width)
                    .map(|_| Vec::with_capacity(batch.len()))
                    .collect()
            };
            {
                let mut cursor: Option<crate::storage::btree::TableCursor<'_>> = None;
                let mut pending: Option<(i64, Vec<u8>)> = None;
                for logical in 0..batch.len() {
                    let key_value = batch
                        .value(left_probe_column, logical)
                        .unwrap_or(&VALUE_NONE);
                    let Some(wanted) = join_rowid_probe_key(key_value, left_conversion) else {
                        continue;
                    };
                    if last_key.is_some_and(|last| wanted <= last) {
                        cursor = None;
                        pending = None;
                        exhausted = false;
                    }
                    last_key = Some(wanted);
                    let mut matched = false;
                    if !exhausted {
                        if cursor.is_none() {
                            if !root_checked {
                                crate::storage::table::check_root_page(pager, right_info.root)?;
                                root_checked = true;
                            }
                            cursor = Some(crate::storage::btree::TableCursor::seek(
                                pager,
                                right_info.root,
                                wanted,
                            )?);
                        }
                        match step_right_rowid_probe(
                            cursor.as_mut().expect("cursor is open"),
                            &mut pending,
                            wanted,
                            right_has_flat,
                            direct_group_decode,
                            &decode,
                            &right_info,
                            encoding,
                            &mut right_values,
                        )? {
                            RightProbeStep::Matched => matched = true,
                            RightProbeStep::Ahead => {}
                            RightProbeStep::Exhausted => {
                                cursor = None;
                                exhausted = true;
                            }
                        }
                    }
                    if !matched {
                        continue;
                    }
                    if direct_count {
                        direct_count_rows += 1;
                        continue;
                    }
                    if let Some((slot, divisor)) = direct_group {
                        let raw = match flat_sources[slot] {
                            JoinFlatSource::Left(column) => {
                                batch.value(column, logical).unwrap_or(&VALUE_NONE)
                            }
                            JoinFlatSource::Right(column) => {
                                right_values.get(column).unwrap_or(&VALUE_NONE)
                            }
                        };
                        group_counts
                            .as_mut()
                            .expect("direct group accumulator initialized")
                            .add(raw, divisor);
                        continue;
                    }
                    if flat_width == 0 {
                        columns[0].push(Value::Null);
                    } else {
                        for (slot, source) in flat_sources.iter().enumerate() {
                            let value = match source {
                                JoinFlatSource::Left(column) => batch
                                    .value(*column, logical)
                                    .cloned()
                                    .unwrap_or(Value::Null),
                                JoinFlatSource::Right(column) => right_values
                                    .get(*column)
                                    .cloned()
                                    .unwrap_or(Value::Null),
                            };
                            columns[slot].push(value);
                        }
                    }
                }
            }
            if direct_count || direct_group.is_some() {
                continue;
            }
            let joined = Batch::from_columns(columns);
            if !joined.is_empty() {
                aggregate
                    .as_mut()
                    .expect("general join aggregate initialized")
                    .push(&joined)?;
            }
        }
    }

    if direct_count {
        return Ok(Some(QueryResult {
            columns,
            rows: vec![vec![Value::Integer(direct_count_rows)]],
        }));
    }
    let grouped = match (group_counts, aggregate) {
        (Some(groups), _) => groups.into_batch(direct_group_collation),
        (None, Some(aggregate)) => aggregate.finish()?,
        (None, None) => unreachable!("either direct grouping or HashAggregate is configured"),
    };
    let mut rows = Vec::new();
    Project::new(projected)
        .apply_owned(grouped, &synthetic)?
        .into_rows_into(&mut rows);
    if !select.order_by.is_empty()
        && !sort_vector_aggregate_rows(
            select,
            &columns,
            &output_metas,
            pager.header().text_encoding,
            &mut rows,
        ) {
        return Ok(None);
    }
    Ok(Some(QueryResult { columns, rows }))
}

static VALUE_NONE: Value = Value::Null;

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
) -> Option<(Vec<VectorOrderSpec>, bool)> {
    let source = vector_source(info);
    let mut specs = Vec::with_capacity(select.order_by.len());
    let mut order: Vec<(Expr, bool)> = Vec::with_capacity(select.order_by.len());
    for term in &select.order_by {
        let resolved = resolve_order_term(&term.expr, select, &source).ok()?;
        if validate_explicit_order_collation(&resolved, pager).is_err() {
            return None;
        }
        let column = vector_order_physical_column(&resolved, info)?;
        let collation = scope_collation(&resolved, &source.tables, None);
        order.push((resolved, term.descending));
        specs.push(VectorOrderSpec {
            column,
            collation,
            descending: term.descending,
            nulls: term.nulls,
        });
    }
    let (tie_specs, reverse_ties) = vector_order_tie_break(select, info, &order, &specs);
    specs.extend(tie_specs);
    Some((specs, reverse_ties))
}

/// Extra ORDER BY keys that reproduce SQLite's scan order for ties.
///
/// An index that supplies the ORDER BY order is walked forwards or backwards,
/// so equal keys come out in that index's order: remaining index columns in
/// the scan direction, then rowid in the same direction as the index walk.
/// Table scans keep rowid order. The returned flag says whether ties should
/// be reversed relative to the table scan.
fn vector_order_tie_break(
    select: &Select,
    info: &TableInfo,
    order: &[(Expr, bool)],
    user_specs: &[VectorOrderSpec],
) -> (Vec<VectorOrderSpec>, bool) {
    if info.indexes.is_empty() {
        return (Vec::new(), false);
    }
    let needed = NeededColumns::collect(select);
    let filter = select.filter.as_ref();
    let range = filter.and_then(|filter| best_index_range(filter, info, Some(&needed), Some(order)));
    let ordered = order_index(
        order,
        info,
        range.as_ref().map(|(index, plan)| (*index, plan)),
        filter,
        Some(&needed),
    );
    let covering_lookup = if let Some((index, _)) = &range {
        let reverse = ordered
            .is_some_and(|(ordered, reverse)| reverse && ordered.root == index.root);
        Some((*index, reverse))
    } else if let Some((index, reverse)) = ordered {
        Some((index, reverse))
    } else {
        preferred_covering_index(info, &needed, filter).map(|index| (index, false))
    };
    if let Some((index, reverse)) = covering_lookup
        && needed.covered_by(info, index)
    {
        return (index_tie_specs(index, reverse, user_specs), reverse);
    }
    // A rowid-bounded scan walks the table in rowid order: ties keep scan order.
    if filter
        .and_then(|filter| rowid_bounds(filter, info))
        .is_some()
    {
        return (Vec::new(), false);
    }
    if let Some((index, _)) = &range {
        let index = *index;
        let reverse = ordered
            .is_some_and(|(ordered, reverse)| reverse && ordered.root == index.root);
        return (index_tie_specs(index, reverse, user_specs), reverse);
    }
    if let Some((index, reverse)) = ordered {
        return (index_tie_specs(index, reverse, user_specs), reverse);
    }
    (Vec::new(), false)
}

/// The remaining columns of an index in scan order, skipping keys already
/// present in the query's ORDER BY.
fn index_tie_specs(
    index: &IndexInfo,
    reverse: bool,
    user_specs: &[VectorOrderSpec],
) -> Vec<VectorOrderSpec> {
    let mut specs = Vec::new();
    for (position, &column) in index.column_indices.iter().enumerate() {
        if user_specs.iter().any(|spec| spec.column == column) {
            continue;
        }
        let field = index.key_info.field(position);
        specs.push(VectorOrderSpec {
            column,
            collation: field.collation,
            descending: field.descending != reverse,
            nulls: None,
        });
    }
    specs
}

/// The physical column read by an ORDER BY expression that is a plain column
/// reference, possibly wrapped in parentheses or an explicit COLLATE.
fn vector_order_physical_column(expr: &Expr, info: &TableInfo) -> Option<usize> {
    let mut inner = expr;
    while let Expr::Collate { expr, .. } | Expr::Parenthesized(expr) = inner {
        inner = expr;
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

static VECTOR_NULL_VALUE: Value = Value::Null;

/// Compares two full decoded rows by the ORDER BY column specs.
#[inline]
fn compare_vector_values(
    left: &[Value],
    right: &[Value],
    specs: &[VectorOrderSpec],
    encoding: TextEncoding,
) -> Ordering {
    for spec in specs {
        let left_value = left.get(spec.column).unwrap_or(&VECTOR_NULL_VALUE);
        let right_value = right.get(spec.column).unwrap_or(&VECTOR_NULL_VALUE);
        let ordering = compare_vector_order_values(
            left_value,
            right_value,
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

fn compare_batch_row_to_values(
    batch: &Batch,
    logical: usize,
    specs: &[VectorOrderSpec],
    values: &[Value],
    encoding: TextEncoding,
) -> Ordering {
    for spec in specs {
        let value = batch
            .value(spec.column, logical)
            .unwrap_or(&VECTOR_NULL_VALUE);
        let heap_value = values.get(spec.column).unwrap_or(&VECTOR_NULL_VALUE);
        let ordering = compare_vector_order_values(
            value,
            heap_value,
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

/// Whether a borrowed raw field decodes to SQL NULL (including stored NaN).
#[inline]
fn raw_decodes_to_null(raw: &record::RawField<'_>) -> bool {
    if raw.is_null() {
        return true;
    }
    if raw.serial_type == 7
        && let Ok(bytes) = <[u8; 8]>::try_from(raw.bytes)
    {
        return f64::from_be_bytes(bytes).is_nan();
    }
    false
}

/// Integer value of a raw field, without decoding non-integer storage classes.
#[inline]
fn raw_integer_value(raw: &record::RawField<'_>) -> Option<i64> {
    if !matches!(raw.serial_type, 1..=6 | 8 | 9) {
        return None;
    }
    match raw.decode(TextEncoding::Utf8) {
        Ok(Value::Integer(value)) => Some(value),
        _ => None,
    }
}

/// Compares a borrowed raw ORDER BY field against a kept heap key.
///
/// Mirrors [`compare_vector_order_values`] for the guarded BINARY/UTF-8 cases.
/// `raw == None` is an absent trailing field, which is NULL. Returns `None`
/// when the exact comparison needs a decoded row value.
#[inline]
fn compare_raw_to_order_key(
    raw: Option<record::RawField<'_>>,
    key: &Value,
    collation: Collation,
    encoding: TextEncoding,
    descending: bool,
    nulls: Option<NullsOrder>,
) -> Option<Ordering> {
    let left_null = raw.as_ref().is_none_or(raw_decodes_to_null);
    let right_null = key.is_null();
    if left_null || right_null {
        if left_null && right_null {
            return Some(Ordering::Equal);
        }
        let ordering = if left_null {
            Ordering::Less
        } else {
            Ordering::Greater
        };
        return Some(match nulls {
            Some(NullsOrder::First) => ordering,
            Some(NullsOrder::Last) => ordering.reverse(),
            None => {
                if descending {
                    ordering.reverse()
                } else {
                    ordering
                }
            }
        });
    }
    let raw = raw.expect("non-null raw comparison has a field");
    let ordering = match key {
        Value::Integer(right) => raw_integer_value(&raw)?.cmp(right),
        Value::Text(right)
            if raw.is_text()
                && collation == Collation::Binary
                && encoding == TextEncoding::Utf8 =>
        {
            raw.bytes.cmp(right.as_bytes())
        }
        Value::Blob(right) if raw.is_blob() => raw.bytes.cmp(right),
        _ => return None,
    };
    Some(if descending {
        ordering.reverse()
    } else {
        ordering
    })
}

/// One row held by the bounded top-N heap.
struct VectorTopRow {
    seq: usize,
    values: Vec<Value>,
    /// Source rowid when `values` only holds the ORDER BY key and the rest of
    /// the row is decoded from the table when it survives.
    rowid: i64,
    loaded: bool,
}

#[inline]
fn vector_tie_seq_cmp(left: usize, right: usize, reverse_ties: bool) -> Ordering {
    if reverse_ties {
        right.cmp(&left)
    } else {
        left.cmp(&right)
    }
}

#[inline]
fn vector_order_accepts(
    ordering: Ordering,
    current_seq: usize,
    root_seq: usize,
    reverse_ties: bool,
) -> bool {
    ordering == Ordering::Less
        || (ordering == Ordering::Equal
            && vector_tie_seq_cmp(current_seq, root_seq, reverse_ties) == Ordering::Less)
}

fn vector_top_row_cmp(
    left: &VectorTopRow,
    right: &VectorTopRow,
    specs: &[VectorOrderSpec],
    encoding: TextEncoding,
    reverse_ties: bool,
) -> Ordering {
    match compare_vector_values(&left.values, &right.values, specs, encoding) {
        Ordering::Equal => vector_tie_seq_cmp(left.seq, right.seq, reverse_ties),
        other => other,
    }
}

fn vector_heap_sift_up(
    heap: &mut [VectorTopRow],
    mut index: usize,
    specs: &[VectorOrderSpec],
    encoding: TextEncoding,
    reverse_ties: bool,
) {
    while index > 0 {
        let parent = (index - 1) / 2;
        if vector_top_row_cmp(&heap[index], &heap[parent], specs, encoding, reverse_ties)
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
    reverse_ties: bool,
) {
    loop {
        let left = index * 2 + 1;
        if left >= heap.len() {
            break;
        }
        let mut largest = left;
        let right = left + 1;
        if right < heap.len()
            && vector_top_row_cmp(&heap[right], &heap[left], specs, encoding, reverse_ties)
                == Ordering::Greater
        {
            largest = right;
        }
        if vector_top_row_cmp(&heap[largest], &heap[index], specs, encoding, reverse_ties)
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
    reverse_ties: bool,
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

    // The borrowed raw-key heap path is taken only when every assumption it
    // makes is proven: no filter, UTF-8 text, BINARY collations, direct column
    // output, no defaults or REAL-affinity conversion, and no decoded rowid
    // alias columns. Anything else keeps the existing batch path.
    let borrowed_order_keys = borrowed_order_keys_eligible(
        boundary,
        input.filter.is_none(),
        select.filter.is_none(),
        encoding,
        specs,
        &expressions,
        info,
        layout,
        decode_columns,
    );
    if borrowed_order_keys {
        return Ok(Some(vector_order_limit_borrowed(
            pager,
            info,
            layout,
            bounds,
            &expressions,
            decode_columns,
            specs,
            reverse_ties,
            limit,
            offset,
            boundary,
            columns,
        )?));
    }

    if boundary <= MAX_HEAP_WINDOW {
        let mut heap: Vec<VectorTopRow> = Vec::with_capacity(boundary);
        let mut seq = 0usize;
        while let Some(batch) = input.scan.next_batch(pager)? {
            let batch = match &input.filter {
                Some(filter) => filter.apply(&batch, &input.layout)?,
                None => batch,
            };
            seq = insert_batch_top_rows(
                &batch, &mut heap, seq, boundary, specs, encoding, reverse_ties,
            );
        }
        let rows = project_top_heap(
            &mut heap, specs, encoding, reverse_ties, offset, limit,
            &expressions, layout, pager,
        )?;
        return Ok(Some(QueryResult { columns, rows }));
    }

    // Larger windows: keep only the referenced columns column-wise, then
    // partition/select the requested sorted window.
    let needed_columns: Vec<usize> = decode_columns.map_or_else(
        || (0..layout.columns.len()).collect(),
        <[usize]>::to_vec,
    );
    let (collected, row_count) =
        collect_column_window(&mut input, pager, &needed_columns)?;
    let spec_slots = order_spec_slots(specs, &needed_columns);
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
        vector_tie_seq_cmp(left, right, reverse_ties)
    };
    let selected = select_vector_positions(row_count, offset, limit, &mut compare);
    let rows = project_window_rows(
        &selected,
        &collected,
        &needed_columns,
        layout,
        &expressions,
        pager,
    )?;
    Ok(Some(QueryResult { columns, rows }))
}



/// Sorts the bounded top-N heap and projects the requested offset/limit window.
#[allow(clippy::too_many_arguments)]
fn project_top_heap(
    heap: &mut [VectorTopRow],
    specs: &[VectorOrderSpec],
    encoding: TextEncoding,
    reverse_ties: bool,
    offset: usize,
    limit: usize,
    expressions: &[Expr],
    layout: &ColumnLayout,
    pager: &mut Pager,
) -> Result<Vec<Vec<Value>>> {
    heap.sort_by(|left, right| vector_top_row_cmp(left, right, specs, encoding, reverse_ties));
    let mut rows = Vec::new();
    for entry in heap.iter().skip(offset).take(limit) {
        rows.push(project_vector_values(expressions, &entry.values, layout, pager)?);
    }
    Ok(rows)
}

/// Scans the large ORDER BY window, collecting only the needed columns.
fn collect_column_window(
    input: &mut VectorInput,
    pager: &mut Pager,
    needed_columns: &[usize],
) -> Result<(Vec<Vec<Value>>, usize)> {
    let mut collected: Vec<Vec<Value>> =
        needed_columns.iter().map(|_| Vec::new()).collect();
    let mut row_count = 0usize;
    while let Some(batch) = input.scan.next_batch(pager)? {
        let batch = match &input.filter {
            Some(filter) => filter.apply(&batch, &input.layout)?,
            None => batch,
        };
        for (&column, output) in needed_columns.iter().zip(&mut collected) {
            if let Some(values) = batch.physical_column(column) {
                if batch.len() == batch.physical_len() {
                    output.extend_from_slice(values);
                } else {
                    output.extend(
                        batch
                            .selection()
                            .iter()
                            .map(|&index| values[index as usize].clone()),
                    );
                }
            } else {
                output.resize(output.len() + batch.len(), Value::Null);
            }
        }
        row_count += batch.len();
    }
    Ok((collected, row_count))
}

/// Maps each ORDER BY spec to its slot in the collected column window.
fn order_spec_slots(specs: &[VectorOrderSpec], needed_columns: &[usize]) -> Vec<usize> {
    specs
        .iter()
        .map(|spec| {
            needed_columns
                .iter()
                .position(|&column| column == spec.column)
                .expect("order key column is decoded")
        })
        .collect()
}

/// Reconstructs full rows from the selected window positions and projects them.
fn project_window_rows(
    selected: &[usize],
    collected: &[Vec<Value>],
    needed_columns: &[usize],
    layout: &ColumnLayout,
    expressions: &[Expr],
    pager: &mut Pager,
) -> Result<Vec<Vec<Value>>> {
    let mut rows = Vec::with_capacity(selected.len());
    for &index in selected {
        let mut values = vec![Value::Null; layout.columns.len()];
        for (slot, &column) in needed_columns.iter().enumerate() {
            values[column] = collected[slot][index].clone();
        }
        rows.push(project_vector_values(
            expressions,
            &values,
            layout,
            pager,
        )?);
    }
    Ok(rows)
}

/// One single-key update for the deferred borrowed ORDER BY heap.
enum SingleKeyUpdate<'a> {
    Null,
    Text(&'a str),
    Value(Value),
}

#[inline]
fn apply_single_key_update(slot: &mut Value, update: SingleKeyUpdate<'_>) {
    match update {
        SingleKeyUpdate::Null => *slot = Value::Null,
        SingleKeyUpdate::Text(text) => {
            if let Value::Text(existing) = slot {
                existing.clear();
                existing.push_str(text);
            } else {
                *slot = Value::Text(text.to_owned());
            }
        }
        SingleKeyUpdate::Value(value) => *slot = value,
    }
}

/// A raw order comparison: not computed yet, or computed (possibly
/// yielding no ordering when the raw value cannot be compared directly).
#[derive(Clone, Copy, PartialEq)]
enum RawComparison {
    NotComputed,
    Computed(Option<Ordering>),
}

/// Single ORDER BY key specialization of [`decide_borrowed_order_row`].
#[allow(clippy::too_many_arguments)]
fn decide_single_key_order_row(
    payload: &[u8],
    decode_targets: &[record::FieldTarget],
    heap: &[VectorTopRow],
    heap_full: bool,
    spec: &VectorOrderSpec,
    key_field: usize,
    encoding: TextEncoding,
    reverse_ties: bool,
) -> Result<(bool, bool)> {
    let mut must_decode = !heap_full;
    let mut needs_value_compare = false;
    let mut raw_ordering = RawComparison::NotComputed;
    record::visit_fields(payload, decode_targets, |_, raw| {
        if raw.is_text() && !raw.bytes.is_ascii() {
            std::str::from_utf8(raw.bytes)
                .map_err(|_| Error::Unsupported("non-UTF-8 text"))?;
        }
        if heap_full && raw.field == key_field {
            raw_ordering = RawComparison::Computed(compare_raw_to_order_key(
                Some(raw),
                &heap[0].values[spec.column],
                spec.collation,
                encoding,
                spec.descending,
                spec.nulls,
            ));
        }
        Ok(())
    })?;
    if heap_full {
        let ordering = match raw_ordering {
            RawComparison::Computed(ordering) => ordering,
            RawComparison::NotComputed => compare_raw_to_order_key(
                None,
                &heap[0].values[spec.column],
                spec.collation,
                encoding,
                spec.descending,
                spec.nulls,
            ),
        };
        match ordering {
            Some(Ordering::Greater) => {}
            Some(Ordering::Less) => must_decode = true,
            Some(Ordering::Equal) => {
                if reverse_ties {
                    must_decode = true;
                }
            }
            None => {
                must_decode = true;
                needs_value_compare = true;
            }
        }
    }
    Ok((must_decode, needs_value_compare))
}


/// Decides whether one borrowed raw order row must be decoded and whether it
/// still needs an exact decoded comparison against the heap root.
///
/// The single-key specialization avoids the per-row comparison scratch and
/// column lookup used by multi-key ORDER BY terms.
#[allow(clippy::too_many_arguments)]
fn decide_borrowed_order_row(
    payload: &[u8],
    decode_targets: &[record::FieldTarget],
    heap: &[VectorTopRow],
    heap_full: bool,
    specs: &[VectorOrderSpec],
    single_spec: Option<(VectorOrderSpec, usize)>,
    specs_for_column: &[Vec<usize>],
    raw_comparisons: &mut [RawComparison],
    encoding: TextEncoding,
    reverse_ties: bool,
) -> Result<(bool, bool)> {
    let mut must_decode = !heap_full;
    let mut needs_value_compare = false;
    if let Some((spec, key_field)) = single_spec {
        return decide_single_key_order_row(
            payload,
            decode_targets,
            heap,
            heap_full,
            &spec,
            key_field,
            encoding,
            reverse_ties,
        );
    }
    if heap_full {
        raw_comparisons.fill(RawComparison::NotComputed);
    }
    record::visit_fields(payload, decode_targets, |_, raw| {
        if raw.is_text() && !raw.bytes.is_ascii() {
            std::str::from_utf8(raw.bytes)
                .map_err(|_| Error::Unsupported("non-UTF-8 text"))?;
        }
        if heap_full {
            let Some(spec_indices) = specs_for_column.get(raw.field) else {
                return Err(Error::InvalidDatabase("record field out of range"));
            };
            for &spec_index in spec_indices {
                let spec = &specs[spec_index];
                raw_comparisons[spec_index] =
                    RawComparison::Computed(compare_raw_to_order_key(
                    Some(raw),
                    &heap[0].values[spec.column],
                    spec.collation,
                    encoding,
                    spec.descending,
                    spec.nulls,
                ));
            }
        }
        Ok(())
    })?;
    if heap_full {
        let mut all_equal = true;
        for spec_index in 0..specs.len() {
            let spec = &specs[spec_index];
            let ordering = match raw_comparisons[spec_index] {
                RawComparison::Computed(ordering) => ordering,
                RawComparison::NotComputed => compare_raw_to_order_key(
                    None,
                    &heap[0].values[spec.column],
                    spec.collation,
                    encoding,
                    spec.descending,
                    spec.nulls,
                ),
            };
            match ordering {
                Some(Ordering::Equal) => {}
                Some(Ordering::Less) => {
                    all_equal = false;
                    must_decode = true;
                    break;
                }
                Some(Ordering::Greater) => {
                    all_equal = false;
                    break;
                }
                None => {
                    all_equal = false;
                    must_decode = true;
                    needs_value_compare = true;
                    break;
                }
            }
        }
        if all_equal && reverse_ties {
            must_decode = true;
        }
    }
    Ok((must_decode, needs_value_compare))
}

/// Bounded top-N heap fed directly from borrowed raw record bytes.
///
/// Every visited record is structurally validated and its decoded TEXT targets
/// are checked for valid UTF-8, so decode errors keep the same timing as the
/// eager batch scan. Only rows accepted into the heap are decoded and
/// allocated.
#[allow(clippy::too_many_arguments)]
fn vector_order_limit_borrowed(
    pager: &mut Pager,
    info: &TableInfo,
    layout: &ColumnLayout,
    bounds: Option<(Option<i64>, Option<i64>)>,
    expressions: &[Expr],
    decode_columns: Option<&[usize]>,
    specs: &[VectorOrderSpec],
    reverse_ties: bool,
    limit: usize,
    offset: usize,
    boundary: usize,
    columns: Vec<String>,
) -> Result<QueryResult> {
    let encoding = pager.header().text_encoding;
    let start = bounds.and_then(|bounds| bounds.0);
    let end = bounds.and_then(|bounds| bounds.1);
    if let (Some(start), Some(end)) = (start, end)
        && start > end
    {
        return Ok(QueryResult {
            columns,
            rows: Vec::new(),
        });
    }

    let decode_indices: Vec<usize> = match decode_columns {
        Some(columns) => columns.to_vec(),
        None => (0..layout.columns.len()).collect(),
    };
    let decode_targets: Vec<record::FieldTarget> = decode_indices
        .iter()
        .map(|&field| record::FieldTarget { field, out: field })
        .collect();
    let single_spec = if specs.len() == 1 {
        let spec = specs[0];
        decode_targets
            .iter()
            .find(|target| target.out == spec.column)
            .map(|target| (spec, target.field))
    } else {
        None
    };
    let specs_for_column: Vec<Vec<usize>> = if single_spec.is_some() {
        Vec::new()
    } else {
        let mut map = vec![Vec::new(); layout.columns.len()];
        for (index, spec) in specs.iter().enumerate() {
            map[spec.column].push(index);
        }
        map
    };

    let mut values = vec![Value::Null; layout.columns.len()];
    let mut heap: Vec<VectorTopRow> = Vec::with_capacity(boundary);
    let mut raw_comparisons: Vec<RawComparison> = if single_spec.is_some() {
        Vec::new()
    } else {
        vec![RawComparison::NotComputed; specs.len()]
    };
    // When the single ORDER BY key is the only selected column, rows that
    // enter the heap through a raw comparison only need their key stored;
    // the full row is decoded when it survives the top-N.
    let deferred_single_key = if specs.len() == 1
        && decode_targets.len() == 1
        && decode_targets[0].out == specs[0].column
        && single_spec.is_some_and(|(spec, key_field)| {
            spec.column == specs[0].column && key_field == decode_targets[0].field
        }) {
        Some((specs[0], decode_targets[0].field))
    } else {
        None
    };
    let seq = 0usize;

        let mut scan = BorrowedHeapScan {
            heap: &mut heap,
            values: &mut values,
            raw_comparisons: &mut raw_comparisons,
            seq,
            boundary,
            deferred_single_key,
            single_spec,
            specs,
            encoding,
            reverse_ties,
            decode_targets: &decode_targets,
            specs_for_column: &specs_for_column,
            layout,
        };
    {
        let mut cursor = match start {
            Some(rowid) => crate::storage::btree::TableCursor::seek(pager, info.root, rowid)?,
            None => crate::storage::btree::TableCursor::new(pager, info.root)?,
        };
        scan.scan_rows(&mut cursor, end)?;
    }
    let scanned = scan.seq;
    if scanned > 0 && !info.name.is_empty() {
        pager.record_scan(&info.name, None, i64::try_from(scanned).unwrap_or(i64::MAX));
    }
    heap.sort_by(|left, right| {
        vector_top_row_cmp(left, right, specs, encoding, reverse_ties)
    });
    let rows = project_borrowed_top_rows(
        &heap, offset, limit, expressions, layout, pager, info, encoding,
        &decode_targets, &mut values,
    )?;
    Ok(QueryResult { columns, rows })
}

/// Projects the selected borrowed top-N rows, loading deferred raw-key rows.
#[allow(clippy::too_many_arguments)]
fn project_borrowed_top_rows(
    heap: &[VectorTopRow],
    offset: usize,
    limit: usize,
    expressions: &[Expr],
    layout: &ColumnLayout,
    pager: &mut Pager,
    info: &TableInfo,
    encoding: TextEncoding,
    decode_targets: &[record::FieldTarget],
    values: &mut [Value],
) -> Result<Vec<Vec<Value>>> {
    let mut rows = Vec::new();
    for entry in heap.iter().skip(offset).take(limit) {
        if entry.loaded {
            rows.push(project_vector_values(expressions, &entry.values, layout, pager)?);
        } else {
            let mut cursor =
                crate::storage::btree::TableCursor::seek(pager, info.root, entry.rowid)?;
            let Some(row) = cursor.next_row_ref() else {
                return Err(Error::InvalidDatabase("missing deferred ORDER BY row"));
            };
            let (found, payload) = row?;
            if found != entry.rowid {
                return Err(Error::InvalidDatabase("missing deferred ORDER BY row"));
            }
            values.fill(Value::Null);
            record::project_fields(payload.as_ref(), encoding, decode_targets, values)?;
            rows.push(project_vector_values(expressions, values, layout, pager)?);
        }
    }
    Ok(rows)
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

/// Resolves a joined column to its flattened output slot.
fn rewrite_join_column(
    table: Option<&str>,
    name: &str,
    left: &TableInfo,
    right: &TableInfo,
    left_slots: &[Option<usize>],
    right_slots: &[Option<usize>],
) -> Option<Expr> {
    let (side, index) = resolve_join_column(table, name, left, right)?;
    let slot = if side == 0 {
        left_slots.get(index).copied().flatten()?
    } else {
        right_slots.get(index).copied().flatten()?
    };
    Some(Expr::Column {
        table: None,
        name: join_flat_column_name(slot),
    })
}

/// Shared context for recursive join-expression rewriting.
#[derive(Clone, Copy)]
struct JoinRewriteCtx<'a> {
    left: &'a TableInfo,
    right: &'a TableInfo,
    left_slots: &'a [Option<usize>],
    right_slots: &'a [Option<usize>],
}

impl JoinRewriteCtx<'_> {
    fn rw(self, expr: &Expr) -> Option<Expr> {
        rewrite_join_expr(
            expr,
            self.left,
            self.right,
            self.left_slots,
            self.right_slots,
        )
    }
}

/// Rewrites a function call's arguments for the flattened join schema.
fn rewrite_join_function(
    ctx: JoinRewriteCtx<'_>,
    name: &str,
    args: &[Expr],
    distinct: bool,
) -> Option<Expr> {
    let mut rewritten_args = Vec::with_capacity(args.len());
    for arg in args {
        if matches!(arg, Expr::Column { table: None, name } if name == "*") {
            rewritten_args.push(arg.clone());
        } else {
            rewritten_args.push(ctx.rw(arg)?);
        }
    }
    Some(Expr::Function {
        name: name.to_owned(),
        args: rewritten_args,
        distinct,
        order_by: Vec::new(),
    })
}

/// Rewrites a LIKE expression and its optional ESCAPE.
fn rewrite_join_like(
    ctx: JoinRewriteCtx<'_>,
    expr: &Expr,
    pattern: &Expr,
    escape: Option<&Expr>,
) -> Option<Expr> {
    let escape = match escape {
        Some(escape) => Some(Box::new(ctx.rw(escape)?)),
        None => None,
    };
    Some(Expr::Like {
        expr: Box::new(ctx.rw(expr)?),
        pattern: Box::new(ctx.rw(pattern)?),
        escape,
    })
}

/// Rewrites a CASE expression's base, arms and ELSE.
fn rewrite_join_case(
    ctx: JoinRewriteCtx<'_>,
    base: Option<&Expr>,
    whens: &[(Expr, Expr)],
    else_expr: Option<&Expr>,
) -> Option<Expr> {
    let base = match base {
        Some(base) => Some(Box::new(ctx.rw(base)?)),
        None => None,
    };
    let mut rewritten_whens = Vec::with_capacity(whens.len());
    for (when, then) in whens {
        rewritten_whens.push((ctx.rw(when)?, ctx.rw(then)?));
    }
    let else_expr = match else_expr {
        Some(else_expr) => Some(Box::new(ctx.rw(else_expr)?)),
        None => None,
    };
    Some(Expr::Case {
        base,
        whens: rewritten_whens,
        else_expr,
    })
}




/// Checks every assumption required by the borrowed raw-key ORDER BY heap.
#[allow(clippy::too_many_arguments)]
fn borrowed_order_keys_eligible(
    boundary: usize,
    no_input_filter: bool,
    no_select_filter: bool,
    encoding: TextEncoding,
    specs: &[VectorOrderSpec],
    expressions: &[Expr],
    info: &TableInfo,
    layout: &ColumnLayout,
    decode_columns: Option<&[usize]>,
) -> bool {
    boundary > 0
        && boundary <= 1024
        && no_input_filter
        && no_select_filter
        && encoding == TextEncoding::Utf8
        && specs.iter().all(|spec| spec.collation == Collation::Binary)
        && expressions
            .iter()
            .all(|expr| vector_direct_column(expr, layout).is_some())
        && info.defaults.is_empty()
        && !info.without_rowid
        && layout
            .affinities
            .iter()
            .all(|affinity| *affinity != Affinity::Real)
        && specs.iter().all(|spec| {
            spec.column < layout.columns.len()
                && decode_columns.is_none_or(|columns| columns.contains(&spec.column))
        })
        && match decode_columns {
            Some(columns) => columns.iter().all(|&column| {
                column < layout.columns.len() && !info.alias_indices.contains(&column)
            }),
            None => info.alias_indices.is_empty(),
        }
}

/// Inserts every accepted row of one batch into the bounded top-N heap,
/// returning the advanced sequence counter.
#[allow(clippy::too_many_arguments)]
fn insert_batch_top_rows(
    batch: &Batch,
    heap: &mut Vec<VectorTopRow>,
    mut seq: usize,
    boundary: usize,
    specs: &[VectorOrderSpec],
    encoding: TextEncoding,
    reverse_ties: bool,
) -> usize {
    for logical in 0..batch.len() {
        let current_seq = seq;
        seq += 1;
        let accepted = if boundary == 0 {
            false
        } else if heap.len() < boundary {
            true
        } else {
            vector_order_accepts(
                compare_batch_row_to_values(
                    batch,
                    logical,
                    specs,
                    &heap[0].values,
                    encoding,
                ),
                current_seq,
                heap[0].seq,
                reverse_ties,
            )
        };
        if !accepted {
            continue;
        }
        let values = crate::exec::vector::batch_row_values(batch, logical);
        let entry = VectorTopRow {
            seq: current_seq,
            values,
            rowid: 0,
            loaded: true,
        };
        if heap.len() < boundary {
            heap.push(entry);
            let last = heap.len() - 1;
            vector_heap_sift_up(heap, last, specs, encoding, reverse_ties);
        } else {
            heap[0] = entry;
            vector_heap_sift_down(heap, 0, specs, encoding, reverse_ties);
        }
    }
    seq
}

/// Mutable heap/key state for the borrowed ORDER BY cursor scan.
struct BorrowedHeapScan<'a> {
    heap: &'a mut Vec<VectorTopRow>,
    values: &'a mut Vec<Value>,
    raw_comparisons: &'a mut Vec<RawComparison>,
    seq: usize,
    boundary: usize,
    deferred_single_key: Option<(VectorOrderSpec, usize)>,
    single_spec: Option<(VectorOrderSpec, usize)>,
    specs: &'a [VectorOrderSpec],
    encoding: TextEncoding,
    reverse_ties: bool,
    decode_targets: &'a [record::FieldTarget],
    specs_for_column: &'a [Vec<usize>],
    layout: &'a ColumnLayout,
}

impl BorrowedHeapScan<'_> {
    /// Advances the borrowed-key heap scan over every cursor row.
    /// Handles one row for the deferred single-key heap path.
    fn deferred_key_row(
        &mut self,
        rowid: i64,
        payload: &[u8],
        current_seq: usize,
        heap_full: bool,
    ) -> Result<()> {
        if let Some((spec, key_field)) = self.deferred_single_key {
            let raw = record::raw_field(payload, key_field)?;
            if let Some(raw) = &raw
                && raw.is_text()
                && !raw.bytes.is_ascii()
                && std::str::from_utf8(raw.bytes).is_err()
            {
                return Err(Error::Unsupported("non-UTF-8 text"));
            }
            let mut needs_value_compare = false;
            if heap_full {
                let root_key = &self.heap[0].values[spec.column];
                match compare_raw_to_order_key(
                    raw,
                    root_key,
                    spec.collation,
                    self.encoding,
                    spec.descending,
                    spec.nulls,
                ) {
                    Some(Ordering::Greater) => return Ok(()),
                    Some(Ordering::Equal) if !self.reverse_ties => return Ok(()),
                    Some(Ordering::Less | Ordering::Equal) => {}
                    None => needs_value_compare = true,
                }
            }
            if needs_value_compare {
                record::project_fields(payload, self.encoding, self.decode_targets, &mut *self.values)?;
                let ordering = compare_vector_values(&*self.values, &self.heap[0].values, self.specs, self.encoding);
                if !vector_order_accepts(
                    ordering,
                    current_seq,
                    self.heap[0].seq,
                    self.reverse_ties,
                ) {
                    self.values.fill(Value::Null);
                    return Ok(());
                }
                if self.heap.len() < self.boundary {
                    let row_values = std::mem::replace(
                        &mut *self.values,
                        vec![Value::Null; self.layout.columns.len()],
                    );
                    self.heap.push(VectorTopRow {
                        seq: current_seq,
                        values: row_values,
                        rowid,
                        loaded: true,
                    });
                    let last = self.heap.len() - 1;
                    vector_heap_sift_up(&mut *self.heap, last, self.specs, self.encoding, self.reverse_ties);
                } else {
                    std::mem::swap(&mut self.heap[0].values, &mut *self.values);
                    self.heap[0].seq = current_seq;
                    self.heap[0].rowid = rowid;
                    self.heap[0].loaded = true;
                    self.values.fill(Value::Null);
                    vector_heap_sift_down(&mut *self.heap, 0, self.specs, self.encoding, self.reverse_ties);
                }
                return Ok(());
            }
            let update = match &raw {
                Some(raw) if !raw_decodes_to_null(raw) => {
                    if raw.is_text() {
                        SingleKeyUpdate::Text(
                            std::str::from_utf8(raw.bytes)
                                .map_err(|_| Error::Unsupported("non-UTF-8 text"))?,
                        )
                    } else {
                        SingleKeyUpdate::Value(raw.decode(self.encoding)?)
                    }
                }
                _ => SingleKeyUpdate::Null,
            };
            if self.heap.len() < self.boundary {
                let mut row_values = std::mem::replace(
                    &mut *self.values,
                    vec![Value::Null; self.layout.columns.len()],
                );
                apply_single_key_update(&mut row_values[spec.column], update);
                self.heap.push(VectorTopRow {
                    seq: current_seq,
                    values: row_values,
                    rowid,
                    loaded: false,
                });
                let last = self.heap.len() - 1;
                vector_heap_sift_up(&mut *self.heap, last, self.specs, self.encoding, self.reverse_ties);
            } else {
                apply_single_key_update(&mut self.heap[0].values[spec.column], update);
                self.heap[0].seq = current_seq;
                self.heap[0].rowid = rowid;
                self.heap[0].loaded = false;
                vector_heap_sift_down(&mut *self.heap, 0, self.specs, self.encoding, self.reverse_ties);
            }
            return Ok(());
        }
        Ok(())
    }


    fn scan_rows(
        &mut self,
        cursor: &mut crate::storage::btree::TableCursor<'_>,
        end: Option<i64>,
    ) -> Result<()> {
        while let Some(row) = cursor.next_row_ref() {
            let (rowid, payload) = row?;
            if let Some(end) = end
                && rowid > end
            {
                break;
            }
            let current_seq = self.seq;
            self.seq += 1;
            let payload = payload.as_ref();
            let heap_full = self.heap.len() == self.boundary;
            if self.deferred_single_key.is_some() {
                self.deferred_key_row(rowid, payload, current_seq, heap_full)?;
                continue;
            }
            let (must_decode, needs_value_compare) = decide_borrowed_order_row(
                payload,
                self.decode_targets,
                self.heap,
                heap_full,
                self.specs,
                self.single_spec,
                self.specs_for_column,
                &mut *self.raw_comparisons,
                self.encoding,
                self.reverse_ties,
            )?;
            if !must_decode {
                continue;
            }
            record::project_fields(payload, self.encoding, self.decode_targets, &mut *self.values)?;
            if needs_value_compare {
                let ordering = compare_vector_values(&*self.values, &self.heap[0].values, self.specs, self.encoding);
                if !vector_order_accepts(ordering, current_seq, self.heap[0].seq, self.reverse_ties) {
                    self.values.fill(Value::Null);
                    continue;
                }
            }
            if self.heap.len() < self.boundary {
                let row_values =
                    std::mem::replace(&mut *self.values, vec![Value::Null; self.layout.columns.len()]);
                self.heap.push(VectorTopRow {
                    seq: current_seq,
                    values: row_values,
                    rowid: 0,
                    loaded: true,
                });
                let last = self.heap.len() - 1;
                vector_heap_sift_up(&mut *self.heap, last, self.specs, self.encoding, self.reverse_ties);
            } else {
                std::mem::swap(&mut self.heap[0].values, &mut *self.values);
                self.heap[0].seq = current_seq;
                self.heap[0].loaded = true;
                self.values.fill(Value::Null);
                vector_heap_sift_down(&mut *self.heap, 0, self.specs, self.encoding, self.reverse_ties);
            }
        }
        Ok(())
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::vector::prefilter::RawTerm;
    use crate::sql::ast::ColumnDef;

    #[test]
    fn join_mod_value_matches_sqlite_semantics() {
        assert_eq!(eval_mod(&Value::Null, 10), Value::Null);
        assert_eq!(eval_mod(&Value::Integer(17), 5), Value::Integer(2));
        assert_eq!(eval_mod(&Value::Integer(-7), 5), Value::Integer(-2));
        assert_eq!(eval_mod(&Value::Integer(17), 0), Value::Null);
        assert_eq!(eval_mod(&Value::Real(17.9), 5), Value::Real(2.0));
        assert_eq!(
            eval_mod(&Value::Text("17x".to_owned()), 5),
            Value::Integer(2)
        );
        assert_eq!(eval_mod(&Value::Text("x".to_owned()), 5), Value::Integer(0));
    }

    #[test]
    fn join_mod_groups_merge_equal_numeric_keys_and_nulls() {
        let mut groups = JoinModCountGroups::new(TextEncoding::Utf8);
        groups.add(&Value::Integer(15), 10);
        groups.add(&Value::Real(25.0), 10);
        groups.add(&Value::Null, 10);
        groups.add(&Value::Integer(-5), 10);
        groups.add(&Value::Real(-15.9), 10);
        groups.add(&Value::Real(36.0), 10);
        groups.add(&Value::Integer(26), 10);
        groups.add_key(Value::Real(7.5));
        groups.add_key(Value::Real(7.5));
        groups.add_key(Value::Real(f64::NAN));
        let batch = groups.into_batch(Collation::Binary);
        assert_eq!(
            batch.rows(),
            vec![
                vec![Value::Null, Value::Integer(2)],
                vec![Value::Integer(-5), Value::Integer(2)],
                vec![Value::Integer(5), Value::Integer(2)],
                vec![Value::Real(6.0), Value::Integer(2)],
                vec![Value::Real(7.5), Value::Integer(2)],
            ]
        );
    }

    fn prefilter_for(column: usize) -> RecordPrefilter {
        let mut prefilter = RecordPrefilter::new();
        assert!(prefilter.add_term(
            column,
            RawTerm::BetweenInt {
                low: 0,
                high: 10,
                not: false,
            }
        ));
        prefilter
    }

    fn column_def(name: &str) -> ColumnDef {
        ColumnDef {
            name: name.to_owned(),
            rowid_alias: false,
            collation: None,
            type_name: None,
            generated: None,
        }
    }

    fn direct_table_info(
        columns: Vec<ColumnDef>,
        alias_indices: Vec<usize>,
        defaults: Vec<(usize, Expr)>,
    ) -> TableInfo {
        let width = columns.len();
        TableInfo {
            name: "t".to_owned(),
            source_name: "t".to_owned(),
            root: 2,
            columns: columns.iter().map(|column| column.name.clone()).collect(),
            collations: vec![Collation::Binary; width],
            affinities: vec![Affinity::Blob; width],
            types: vec![None; width],
            alias_indices,
            indexes: Vec::new(),
            index_names: Vec::new(),
            stats: Statistics::default(),
            index_choice: None,
            without_rowid: false,
            defaults,
            def: Some(std::rc::Rc::new(TableDef {
                columns,
                without_rowid: false,
                strict: false,
                primary_key: Vec::new(),
                not_null: Vec::new(),
                defaults: Vec::new(),
                checks: Vec::new(),
                auto_indexes: Vec::new(),
                autoincrement: false,
                foreign_keys: Vec::new(),
            })),
            vtab: None,
        }
    }

    fn layout_for(info: &TableInfo) -> ColumnLayout {
        ColumnLayout {
            table: info.name.clone(),
            columns: info.columns.clone(),
            collations: info.collations.clone(),
            affinities: info.affinities.clone(),
            has_rowid: true,
        }
    }

    #[test]
    fn prefilter_is_safe_requires_direct_decoded_columns() {
        let plain_info =
            direct_table_info(vec![column_def("a"), column_def("b")], Vec::new(), Vec::new());
        let plain_layout = layout_for(&plain_info);
        let on_a = prefilter_for(0);
        assert!(prefilter_is_safe(&plain_info, &plain_layout, None, &on_a));
        assert!(prefilter_is_safe(
            &plain_info,
            &plain_layout,
            Some(&[0, 1]),
            &on_a
        ));
        assert!(!prefilter_is_safe(
            &plain_info,
            &plain_layout,
            Some(&[1]),
            &on_a
        ));
        assert!(!prefilter_is_safe(
            &plain_info,
            &plain_layout,
            None,
            &RecordPrefilter::new()
        ));
        let mut mismatched_layout = plain_layout.clone();
        mismatched_layout.columns[0] = "other".to_owned();
        assert!(!prefilter_is_safe(
            &plain_info,
            &mismatched_layout,
            None,
            &on_a
        ));

        let alias_info =
            direct_table_info(vec![column_def("a"), column_def("b")], vec![0], Vec::new());
        assert!(!prefilter_is_safe(&alias_info, &plain_layout, None, &on_a));
        assert!(prefilter_is_safe(
            &alias_info,
            &plain_layout,
            None,
            &prefilter_for(1)
        ));

        let default_info = direct_table_info(
            vec![column_def("a"), column_def("b")],
            Vec::new(),
            vec![(0, Expr::Literal(Literal::Integer(0)))],
        );
        assert!(!prefilter_is_safe(
            &default_info,
            &plain_layout,
            None,
            &on_a
        ));
        assert!(prefilter_is_safe(
            &default_info,
            &plain_layout,
            None,
            &prefilter_for(1)
        ));

        let mut generated_columns = vec![column_def("a"), column_def("b")];
        generated_columns[1].generated = Some(GeneratedColumn {
            expr: Expr::Literal(Literal::Integer(1)),
            kind: GeneratedKind::Virtual,
        });
        let generated_info = direct_table_info(generated_columns, Vec::new(), Vec::new());
        assert!(!prefilter_is_safe(
            &generated_info,
            &plain_layout,
            None,
            &on_a
        ));

        let mut no_def =
            direct_table_info(vec![column_def("a"), column_def("b")], Vec::new(), Vec::new());
        no_def.def = None;
        assert!(!prefilter_is_safe(&no_def, &plain_layout, None, &on_a));
    }

    #[test]
    fn exact_filter_only_columns_are_pruned_from_decode() {
        let info =
            direct_table_info(vec![column_def("a"), column_def("b")], Vec::new(), Vec::new());
        let layout = layout_for(&info);
        let statement = crate::sql::parser::parse_statement(
            "SELECT a FROM t WHERE b LIKE 'x%';",
        )
        .unwrap();
        let crate::sql::ast::Statement::Select(select) = statement else {
            panic!("expected a select");
        };
        let filter_expr = select.filter.as_ref().expect("where clause");
        let exact = compile_exact_prefilter(filter_expr, &info, &layout)
            .expect("exact prefilter for direct columns");
        assert!(exact.is_exact());
        assert!(prefilter_is_safe_exact(&info, &layout, &exact));
        assert_eq!(
            vector_decode_columns(&select, &info, !exact.is_exact()).unwrap(),
            vec![0]
        );
        // The conservative decode set still materializes the WHERE column.
        assert_eq!(
            vector_decode_columns(&select, &info, true).unwrap(),
            vec![0, 1]
        );
    }

    #[test]
    fn exact_prefilter_prunes_bench_query_columns() {
        let mut pager = Pager::open_memory().expect("failed to open memory db");
        crate::exec::executor::execute_all(
            &mut pager,
            "CREATE TABLE bench(id INTEGER PRIMARY KEY, value INTEGER, text TEXT);\
             INSERT INTO bench VALUES (1, 7, 'row 1'), (2, 10050, 'row 10'), (3, 20001, 'row 2');",
        )
        .expect("failed to seed memory db");
        let parse = |sql: &str| {
            let statement = crate::sql::parser::parse_statement(sql).unwrap();
            let crate::sql::ast::Statement::Select(select) = statement else {
                panic!("expected a select");
            };
            select
        };

        let count = parse("SELECT count(*) FROM bench WHERE value BETWEEN 10000 AND 20000;");
        let plan = prepare_vector_select(&mut pager, &count)
            .unwrap()
            .expect("vector plan");
        assert_eq!(plan.decode_columns, Some(Vec::new()));
        let input = vector_input(
            &plan.info,
            &plan.layout,
            count.filter.as_ref(),
            plan.bounds,
            plan.decode_columns.as_deref(),
        )
        .unwrap();
        assert!(input.filter.is_none());

        let wide = parse(
            "SELECT count(*), sum(value) FROM bench \
             WHERE text LIKE 'row 1%' AND value > 500;",
        );
        let plan = prepare_vector_select(&mut pager, &wide)
            .unwrap()
            .expect("vector plan");
        assert_eq!(plan.decode_columns, Some(vec![1]));
        let input = vector_input(
            &plan.info,
            &plan.layout,
            wide.filter.as_ref(),
            plan.bounds,
            plan.decode_columns.as_deref(),
        )
        .unwrap();
        assert!(input.filter.is_none());

        let result = crate::exec::executor::execute(
            &mut pager,
            "SELECT count(*) FROM bench WHERE value BETWEEN 10000 AND 20000;",
        )
        .unwrap();
        assert_eq!(result.rows, vec![vec![Value::Integer(1)]]);
        let result = crate::exec::executor::execute(
            &mut pager,
            "SELECT count(*), sum(value) FROM bench \
             WHERE text LIKE 'row 1%' AND value > 500;",
        )
        .unwrap();
        assert_eq!(
            result.rows,
            vec![vec![Value::Integer(1), Value::Integer(10050)]]
        );
    }

    #[test]
    fn fused_join_direct_paths_and_fallbacks() {
        let mut pager = Pager::open_memory().expect("failed to open memory db");
        let setup = "CREATE TABLE a(id INTEGER PRIMARY KEY, k INTEGER);\
            CREATE TABLE b(id INTEGER PRIMARY KEY, v);\
            INSERT INTO a VALUES (1, 1), (2, 2), (3, 3), (4, 4);\
            INSERT INTO b VALUES (1, 25.0), (2, 15), (3, NULL), (4, -5);";
        crate::exec::executor::execute_all(&mut pager, setup).expect("failed to seed memory db");

        let run = |pager: &mut Pager, sql: &str| -> Vec<Vec<Value>> {
            crate::exec::executor::execute(pager, sql)
                .expect("query failed")
                .rows
        };
        assert_eq!(
            run(
                &mut pager,
                "SELECT count(*) FROM a JOIN b ON a.id = b.id WHERE a.id < 4;"
            ),
            vec![vec![Value::Integer(3)]]
        );
        assert_eq!(
            run(
                &mut pager,
                "SELECT count(*) FROM a JOIN b ON a.id = b.id WHERE a.id < 0;"
            ),
            vec![vec![Value::Integer(0)]]
        );
        assert_eq!(
            run(
                &mut pager,
                "SELECT b.v % 10 AS g, count(*) FROM a JOIN b ON a.id = b.id \
                 GROUP BY g ORDER BY g;"
            ),
            vec![
                vec![Value::Null, Value::Integer(1)],
                vec![Value::Integer(-5), Value::Integer(1)],
                vec![Value::Real(5.0), Value::Integer(2)],
            ]
        );
        // Unsupported shapes fall back to the general join aggregate path.
        assert_eq!(
            run(
                &mut pager,
                "SELECT count(*) FROM a LEFT JOIN b ON a.id = b.id;"
            ),
            vec![vec![Value::Integer(4)]]
        );
        assert_eq!(
            run(
                &mut pager,
                "SELECT count(*) FROM a JOIN b ON a.id = b.id WHERE b.v IS NOT NULL;"
            ),
            vec![vec![Value::Integer(3)]]
        );
        assert_eq!(
            run(
                &mut pager,
                "SELECT count(*) + 1 FROM a JOIN b ON a.id = b.id WHERE a.id < 4;"
            ),
            vec![vec![Value::Integer(4)]]
        );
        assert_eq!(
            run(
                &mut pager,
                "SELECT b.v % 10 AS g, count(*), count(b.v) FROM a JOIN b \
                 ON a.id = b.id GROUP BY g ORDER BY g;"
            ),
            vec![
                vec![Value::Null, Value::Integer(1), Value::Integer(0)],
                vec![Value::Integer(-5), Value::Integer(1), Value::Integer(1)],
                vec![Value::Real(5.0), Value::Integer(2), Value::Integer(2)],
            ]
        );
    }

    #[test]
    fn borrowed_order_limit_single_key_orders_ties_nulls_and_unicode() {
        let mut pager = Pager::open_memory().expect("failed to open memory db");
        let setup = "CREATE TABLE items(id INTEGER PRIMARY KEY, value INTEGER, text TEXT);\
            INSERT INTO items(value, text) VALUES\
                (1, 'beta'), (2, 'alpha'), (3, NULL), (4, 'alpha'), (5, 'é'),\
                (6, 'A'), (7, 'beta'), (8, 'a'), (9, 'z'), (10, 'A');";
        crate::exec::executor::execute_all(&mut pager, setup)
            .expect("failed to seed memory db");
        let run = |pager: &mut Pager, sql: &str| -> Vec<Vec<Value>> {
            crate::exec::executor::execute(pager, sql)
                .expect("query failed")
                .rows
        };

        assert_eq!(
            run(
                &mut pager,
                "SELECT value, text FROM items ORDER BY text LIMIT 5;"
            ),
            vec![
                vec![Value::Integer(3), Value::Null],
                vec![Value::Integer(6), Value::Text("A".to_owned())],
                vec![Value::Integer(10), Value::Text("A".to_owned())],
                vec![Value::Integer(8), Value::Text("a".to_owned())],
                vec![Value::Integer(2), Value::Text("alpha".to_owned())],
            ]
        );
        assert_eq!(
            run(
                &mut pager,
                "SELECT value, text FROM items ORDER BY text DESC LIMIT 4;"
            ),
            vec![
                vec![Value::Integer(5), Value::Text("é".to_owned())],
                vec![Value::Integer(9), Value::Text("z".to_owned())],
                vec![Value::Integer(1), Value::Text("beta".to_owned())],
                vec![Value::Integer(7), Value::Text("beta".to_owned())],
            ]
        );
        assert_eq!(
            run(
                &mut pager,
                "SELECT value, text FROM items ORDER BY text LIMIT 2 OFFSET 2;"
            ),
            vec![
                vec![Value::Integer(10), Value::Text("A".to_owned())],
                vec![Value::Integer(8), Value::Text("a".to_owned())],
            ]
        );
        assert_eq!(
            run(
                &mut pager,
                "SELECT value, text FROM items ORDER BY text DESC NULLS FIRST LIMIT 2;"
            ),
            vec![
                vec![Value::Integer(3), Value::Null],
                vec![Value::Integer(5), Value::Text("é".to_owned())],
            ]
        );
        assert_eq!(
            run(
                &mut pager,
                "SELECT value, text FROM items ORDER BY text, value DESC LIMIT 3;"
            ),
            vec![
                vec![Value::Integer(3), Value::Null],
                vec![Value::Integer(10), Value::Text("A".to_owned())],
                vec![Value::Integer(6), Value::Text("A".to_owned())],
            ]
        );
    }

    #[test]
    fn borrowed_order_limit_single_column_defers_row_decode() {
        let mut pager = Pager::open_memory().expect("failed to open memory db");
        let setup = "CREATE TABLE items(id INTEGER PRIMARY KEY, text TEXT);\
            INSERT INTO items(text) VALUES\
                ('beta'), (NULL), ('alpha'), ('alpha'), ('z'), ('é'), ('A');";
        crate::exec::executor::execute_all(&mut pager, setup).expect("failed to seed memory db");
        let run = |pager: &mut Pager, sql: &str| -> Vec<Vec<Value>> {
            crate::exec::executor::execute(pager, sql)
                .expect("query failed")
                .rows
        };

        assert_eq!(
            run(&mut pager, "SELECT text FROM items ORDER BY text LIMIT 3;"),
            vec![
                vec![Value::Null],
                vec![Value::Text("A".to_owned())],
                vec![Value::Text("alpha".to_owned())],
            ]
        );
        assert_eq!(
            run(
                &mut pager,
                "SELECT text FROM items ORDER BY text DESC LIMIT 3 OFFSET 1;"
            ),
            vec![
                vec![Value::Text("z".to_owned())],
                vec![Value::Text("beta".to_owned())],
                vec![Value::Text("alpha".to_owned())],
            ]
        );
        assert_eq!(
            run(
                &mut pager,
                "SELECT text FROM items ORDER BY text LIMIT 3 OFFSET 2;"
            ),
            vec![
                vec![Value::Text("alpha".to_owned())],
                vec![Value::Text("alpha".to_owned())],
                vec![Value::Text("beta".to_owned())],
            ]
        );
    }

    #[test]
    fn borrowed_order_limit_single_column_missing_trailing_field() {
        let mut pager = Pager::open_memory().expect("failed to open memory db");
        let setup = "CREATE TABLE items(id INTEGER PRIMARY KEY, text TEXT);\
            INSERT INTO items(text) VALUES ('beta'), ('alpha'), ('gamma');\
            ALTER TABLE items ADD COLUMN extra TEXT;";
        crate::exec::executor::execute_all(&mut pager, setup)
            .expect("failed to seed memory db");
        let run = |pager: &mut Pager, sql: &str| -> Vec<Vec<Value>> {
            crate::exec::executor::execute(pager, sql)
                .expect("query failed")
                .rows
        };

        assert_eq!(
            run(&mut pager, "SELECT extra FROM items ORDER BY extra LIMIT 2;"),
            vec![vec![Value::Null], vec![Value::Null]]
        );
        assert_eq!(
            run(
                &mut pager,
                "SELECT extra FROM items ORDER BY extra DESC LIMIT 2 OFFSET 1;"
            ),
            vec![vec![Value::Null], vec![Value::Null]]
        );

        // A declared default disables the borrowed path; missing trailing
        // fields still come back with their default value.
        let with_default = "CREATE TABLE defaults(id INTEGER PRIMARY KEY, v INTEGER);\
            INSERT INTO defaults(v) VALUES (2), (1);\
            ALTER TABLE defaults ADD COLUMN note TEXT DEFAULT 'fallback';";
        crate::exec::executor::execute_all(&mut pager, with_default)
            .expect("failed to seed defaults");
        assert_eq!(
            run(
                &mut pager,
                "SELECT note FROM defaults ORDER BY note LIMIT 2;"
            ),
            vec![
                vec![Value::Text("fallback".to_owned())],
                vec![Value::Text("fallback".to_owned())],
            ]
        );
    }

    #[test]
    fn fused_join_aliased_self_join_count_fast_path() {
        let mut pager = Pager::open_memory().expect("failed to open memory db");
        let setup = "CREATE TABLE bench(id INTEGER PRIMARY KEY, value INTEGER, text TEXT);\
            INSERT INTO bench VALUES (1, 10, 'a'), (2, 20, 'b'), (3, 30, 'c'),\
                (5, 50, 'e'), (8, 80, 'h');";
        crate::exec::executor::execute_all(&mut pager, setup)
            .expect("failed to seed memory db");
        let run = |pager: &mut Pager, sql: &str| -> Vec<Vec<Value>> {
            crate::exec::executor::execute(pager, sql)
                .expect("query failed")
                .rows
        };

        assert_eq!(
            run(
                &mut pager,
                "SELECT count(*) FROM bench a JOIN bench b ON a.id = b.id;"
            ),
            vec![vec![Value::Integer(5)]]
        );
        assert_eq!(
            run(
                &mut pager,
                "SELECT count(*) FROM bench a JOIN bench b ON a.id = b.id WHERE a.id < 5;"
            ),
            vec![vec![Value::Integer(3)]]
        );
        assert_eq!(
            run(
                &mut pager,
                "SELECT count(*) FROM bench a JOIN bench b ON a.id = b.id \
                 WHERE a.id BETWEEN 2 AND 5;"
            ),
            vec![vec![Value::Integer(3)]]
        );
        assert_eq!(
            run(
                &mut pager,
                "SELECT count(*) FROM bench a JOIN bench b ON a.id = b.id WHERE a.id > 100;"
            ),
            vec![vec![Value::Integer(0)]]
        );
    }

    #[test]
    fn fused_join_direct_left_scan_and_direct_group_decode() {
        let mut pager = Pager::open_memory().expect("failed to open memory db");
        let setup = "CREATE TABLE a(id INTEGER PRIMARY KEY, k INTEGER);\
            CREATE TABLE b(id INTEGER PRIMARY KEY, v);\
            INSERT INTO a VALUES (1, 10), (2, 20), (3, 30), (5, 50), (6, 60), (7, 70);\
            INSERT INTO b VALUES (1, 25.0), (2, 15), (3, NULL), (4, 105), (5, -5), (7, 7.5);";
        crate::exec::executor::execute_all(&mut pager, setup)
            .expect("failed to seed memory db");
        let run = |pager: &mut Pager, sql: &str| -> Vec<Vec<Value>> {
            crate::exec::executor::execute(pager, sql)
                .expect("query failed")
                .rows
        };

        assert_eq!(
            run(&mut pager, "SELECT count(*) FROM a JOIN b ON a.id = b.id;"),
            vec![vec![Value::Integer(5)]]
        );
        assert_eq!(
            run(
                &mut pager,
                "SELECT count(*) FROM a JOIN b ON a.id = b.id WHERE a.id < 7;"
            ),
            vec![vec![Value::Integer(4)]]
        );
        assert_eq!(
            run(
                &mut pager,
                "SELECT count(*) FROM a JOIN b ON a.id = b.id WHERE a.id BETWEEN 2 AND 5;"
            ),
            vec![vec![Value::Integer(3)]]
        );
        // A filter with a non-rowid conjunct cannot be replaced by scan bounds.
        assert_eq!(
            run(
                &mut pager,
                "SELECT count(*) FROM a JOIN b ON a.id = b.id WHERE a.id < 7 AND a.k > 20;"
            ),
            vec![vec![Value::Integer(2)]]
        );
        assert_eq!(
            run(
                &mut pager,
                "SELECT b.v % 10 AS g, count(*) FROM a JOIN b ON a.id = b.id \
                 WHERE a.id < 8 GROUP BY g ORDER BY g;"
            ),
            vec![
                vec![Value::Null, Value::Integer(1)],
                vec![Value::Integer(-5), Value::Integer(1)],
                vec![Value::Real(5.0), Value::Integer(2)],
                vec![Value::Real(7.0), Value::Integer(1)],
            ]
        );
        assert_eq!(
            run(
                &mut pager,
                "SELECT b.id % 10 AS g, count(*) FROM a JOIN b ON a.id = b.id \
                 WHERE a.id < 6 GROUP BY g ORDER BY g;"
            ),
            vec![
                vec![Value::Integer(1), Value::Integer(1)],
                vec![Value::Integer(2), Value::Integer(1)],
                vec![Value::Integer(3), Value::Integer(1)],
                vec![Value::Integer(5), Value::Integer(1)],
            ]
        );
        // Grouping by a left column keeps the left batch scan but still uses
        // the fused grouping accumulator.
        assert_eq!(
            run(
                &mut pager,
                "SELECT a.k % 10 AS g, count(*) FROM a JOIN b ON a.id = b.id \
                 WHERE a.id < 8 GROUP BY g ORDER BY g;"
            ),
            vec![vec![Value::Integer(0), Value::Integer(5)]]
        );
    }

    fn keyless_raw_plan_for(sql: &str) -> Option<KeylessRawPlan> {
        let mut pager = Pager::open_memory().expect("failed to open memory db");
        crate::exec::executor::execute_all(
            &mut pager,
            "CREATE TABLE bench(id INTEGER PRIMARY KEY, value INTEGER, text TEXT, \
             real_col REAL, defaulted INTEGER DEFAULT 3);",
        )
        .expect("failed to seed memory db");
        let statement = crate::sql::parser::parse_statement(sql).unwrap();
        let crate::sql::ast::Statement::Select(select) = statement else {
            panic!("expected a select");
        };
        let plan = prepare_vector_select(&mut pager, &select).unwrap()?;
        let input = vector_input(
            &plan.info,
            &plan.layout,
            select.filter.as_ref(),
            plan.bounds,
            plan.decode_columns.as_deref(),
        )
        .ok()?;
        let item_expressions = vector_item_expressions(&select, &plan.info, true)?;
        let mut aggregates = Vec::new();
        for expression in &item_expressions {
            collect_aggregates(expression, &mut aggregates).ok()?;
        }
        let aggregate = HashAggregate::new(
            Vec::new(),
            aggregates,
            plan.layout.clone(),
            Vec::new(),
            pager.header().text_encoding,
        );
        keyless_raw_aggregate_plan(&select, &plan.info, &plan.layout, &input, &aggregate)
    }

    #[test]
    fn keyless_raw_aggregate_plan_covers_target_queries_and_rejects_fallbacks() {
        assert!(
            keyless_raw_plan_for("SELECT count(*), sum(value), avg(value) FROM bench;").is_some()
        );
        assert!(
            keyless_raw_plan_for(
                "SELECT count(*) FROM bench WHERE value BETWEEN 10000 AND 20000;"
            )
            .is_some()
        );
        assert!(
            keyless_raw_plan_for(
                "SELECT count(*), sum(value) FROM bench \
                 WHERE text LIKE 'row 1%' AND value > 500;"
            )
            .is_some()
        );
        assert!(keyless_raw_plan_for("SELECT count(value), total(value) FROM bench;").is_some());
        // A rowid BETWEEN is fully enforced by the scan bounds (see
        // `vector_input_with_exact`), so no residual filter remains and the
        // keyless raw plan is valid over the bounded scan.
        assert!(
            keyless_raw_plan_for("SELECT count(*) FROM bench WHERE id BETWEEN 1000 AND 2000;")
                .is_some()
        );
        for sql in [
            "SELECT count(*) FROM bench GROUP BY value;",
            "SELECT count(*) FROM bench HAVING count(*) > 0;",
            "SELECT count(*) FROM bench ORDER BY count(*);",
            "SELECT count(*) FROM bench WHERE value > 500 OR value < 0;",
            "SELECT count(*) + 1 FROM bench;",
            "SELECT min(value) FROM bench;",
            "SELECT sum(value), sum(text) FROM bench;",
            "SELECT sum(real_col) FROM bench;",
            "SELECT sum(defaulted) FROM bench;",
            "SELECT count(*) FROM bench WHERE value IS NOT NULL;",
        ] {
            assert!(keyless_raw_plan_for(sql).is_none(), "{sql}");
        }
    }

    fn parsed_filter(sql: &str) -> Expr {
        let statement = crate::sql::parser::parse_statement(sql).unwrap();
        let crate::sql::ast::Statement::Select(select) = statement else {
            panic!("expected a select");
        };
        select.filter.expect("where clause")
    }

    fn vector_plan_and_input(
        pager: &mut Pager,
        sql: &str,
    ) -> (Select, VectorSelectPlan, VectorInput) {
        let statement = crate::sql::parser::parse_statement(sql).unwrap();
        let crate::sql::ast::Statement::Select(select) = statement else {
            panic!("expected a select");
        };
        let plan = prepare_vector_select(pager, &select)
            .unwrap()
            .expect("vector plan");
        let input = vector_input(
            &plan.info,
            &plan.layout,
            select.filter.as_ref(),
            plan.bounds,
            plan.decode_columns.as_deref(),
        )
        .unwrap();
        (select, plan, input)
    }

    #[test]
    fn rowid_bounds_cover_filter_rejects_saturation_and_non_rowid_terms() {
        let alias_info = direct_table_info(
            vec![column_def("id"), column_def("v")],
            vec![0],
            Vec::new(),
        );
        for sql in [
            "SELECT * FROM t WHERE id BETWEEN 1000 AND 2000;",
            "SELECT * FROM t WHERE id BETWEEN 2000 AND 1000;",
            "SELECT * FROM t WHERE id = 9223372036854775807;",
            "SELECT * FROM t WHERE id = -9223372036854775808;",
            "SELECT * FROM t WHERE id > 9223372036854775806;",
            "SELECT * FROM t WHERE id < -9223372036854775807;",
            "SELECT * FROM t WHERE id >= 1 AND id <= 5;",
            "SELECT * FROM t WHERE 1 <= id AND 5 >= id;",
            "SELECT * FROM t WHERE rowid > 0;",
            "SELECT * FROM t WHERE oid = 3;",
            "SELECT * FROM t WHERE _rowid_ BETWEEN 1 AND 2;",
        ] {
            let filter = parsed_filter(sql);
            assert!(rowid_bounds_cover_filter(&filter, &alias_info), "{sql}");
        }
        for sql in [
            "SELECT * FROM t WHERE id > 9223372036854775807;",
            "SELECT * FROM t WHERE id < -9223372036854775808;",
            "SELECT * FROM t WHERE 9223372036854775807 < id;",
            "SELECT * FROM t WHERE -9223372036854775808 > id;",
            "SELECT * FROM t WHERE id BETWEEN 1 AND 2 AND v = 1;",
            "SELECT * FROM t WHERE v BETWEEN 1 AND 2;",
            "SELECT * FROM t WHERE id IS NULL;",
            "SELECT * FROM t WHERE id NOT BETWEEN 1 AND 2;",
            "SELECT * FROM t WHERE id BETWEEN NULL AND 5;",
            "SELECT * FROM t WHERE id = '5';",
            "SELECT * FROM t WHERE missing = 5;",
            "SELECT * FROM t WHERE id > ?;",
        ] {
            let filter = parsed_filter(sql);
            assert!(!rowid_bounds_cover_filter(&filter, &alias_info), "{sql}");
        }
        // Without an INTEGER PRIMARY KEY alias, `id` is an ordinary column,
        // while the pseudo-columns still alias the rowid.
        let plain_info = direct_table_info(
            vec![column_def("id"), column_def("v")],
            Vec::new(),
            Vec::new(),
        );
        assert!(!rowid_bounds_cover_filter(
            &parsed_filter("SELECT * FROM t WHERE id BETWEEN 1 AND 2;"),
            &plain_info
        ));
        assert!(rowid_bounds_cover_filter(
            &parsed_filter("SELECT * FROM t WHERE rowid BETWEEN 1 AND 2;"),
            &plain_info
        ));
    }

    #[test]
    fn rowid_range_filter_elision_matches_scalar_and_scan_stats() {
        let mut pager = Pager::open_memory().expect("failed to open memory db");
        crate::exec::executor::execute_all(
            &mut pager,
            "CREATE TABLE bench(id INTEGER PRIMARY KEY, value INTEGER, text TEXT); \
             INSERT INTO bench VALUES (1, 10, 'row 1'), (2, 20, 'row 2'), \
             (3, 30, 'row 3'), (4, 40, 'row 4');",
        )
        .expect("failed to seed memory db");

        // Pure rowid range: no filter and no decoded alias column.
        let (_, plan, input) = vector_plan_and_input(
            &mut pager,
            "SELECT count(*) FROM bench WHERE id BETWEEN 1000 AND 2000;",
        );
        assert_eq!(plan.bounds, Some((Some(1000), Some(2000))));
        assert_eq!(plan.decode_columns, Some(Vec::new()));
        assert!(input.filter.is_none());

        // Projecting the alias still decodes it, but the residual filter is gone.
        let (_, plan, input) = vector_plan_and_input(
            &mut pager,
            "SELECT id FROM bench WHERE id BETWEEN 1 AND 2;",
        );
        assert_eq!(plan.decode_columns, Some(vec![0]));
        assert!(input.filter.is_none());

        // Inverted BETWEEN yields an empty scan, so eliding is exact.
        let (_, plan, input) = vector_plan_and_input(
            &mut pager,
            "SELECT count(*) FROM bench WHERE id BETWEEN 2000 AND 1000;",
        );
        assert_eq!(plan.bounds, Some((Some(2000), Some(1000))));
        assert_eq!(plan.decode_columns, Some(Vec::new()));
        assert!(input.filter.is_none());

        // Saturating bounds widen the scan, so the filter must be kept.
        for sql in [
            "SELECT count(*) FROM bench WHERE id > 9223372036854775807;",
            "SELECT count(*) FROM bench WHERE id < -9223372036854775808;",
        ] {
            let (_, plan, input) = vector_plan_and_input(&mut pager, sql);
            assert_eq!(plan.decode_columns, Some(vec![0]), "{sql}");
            assert!(input.filter.is_some(), "{sql}");
        }

        // Mixed or non-rowid predicates keep the residual filter.
        let (_, plan, input) = vector_plan_and_input(
            &mut pager,
            "SELECT count(*) FROM bench WHERE id BETWEEN 1 AND 2 AND value IS NOT NULL;",
        );
        assert_eq!(plan.decode_columns, Some(vec![0, 1]));
        assert!(input.filter.is_some());
        let (_, plan, input) = vector_plan_and_input(
            &mut pager,
            "SELECT count(*) FROM bench WHERE value IS NOT NULL;",
        );
        assert_eq!(plan.decode_columns, Some(vec![1]));
        assert!(input.filter.is_some());

        for sql in [
            "SELECT count(*) FROM bench WHERE id BETWEEN 1 AND 3;",
            "SELECT count(*) FROM bench WHERE id BETWEEN 3 AND 1;",
            "SELECT count(*) FROM bench WHERE id > 9223372036854775807;",
            "SELECT count(*) FROM bench WHERE id < -9223372036854775808;",
            "SELECT count(*) FROM bench WHERE id = 9223372036854775807;",
            "SELECT count(*) FROM bench WHERE id = -9223372036854775808;",
            "SELECT id FROM bench WHERE id BETWEEN 1 AND 2;",
            "SELECT count(*) FROM bench WHERE id BETWEEN 1 AND 2 AND value IS NOT NULL;",
        ] {
            let (select, _, _) = vector_plan_and_input(&mut pager, sql);
            assert_eq!(
                crate::exec::executor::execute(&mut pager, sql).unwrap(),
                execute_select_scalar(&mut pager, &select, None)
                    .unwrap()
                    .result,
                "{sql}"
            );
        }

        pager.reset_scan_stats();
        let result = crate::exec::executor::execute(
            &mut pager,
            "SELECT count(*) FROM bench WHERE id BETWEEN 2 AND 3;",
        )
        .unwrap();
        assert_eq!(result.rows, vec![vec![Value::Integer(2)]]);
        let stats: Vec<_> = pager
            .scan_stats()
            .iter()
            .filter(|stat| stat.name == "bench")
            .collect();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].n_visit, 2);

        pager.reset_scan_stats();
        let result = crate::exec::executor::execute(
            &mut pager,
            "SELECT count(*) FROM bench WHERE id BETWEEN 3 AND 1;",
        )
        .unwrap();
        assert_eq!(result.rows, vec![vec![Value::Integer(0)]]);
        let stats: Vec<_> = pager
            .scan_stats()
            .iter()
            .filter(|stat| stat.name == "bench")
            .collect();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].n_visit, 0);
    }

    #[test]
    fn count_only_fast_path_preserves_results_and_empty_tables() {
        let mut pager = Pager::open_memory().expect("failed to open memory db");
        crate::exec::executor::execute_all(
            &mut pager,
            "CREATE TABLE bench(id INTEGER PRIMARY KEY, value INTEGER, text TEXT);",
        )
        .expect("failed to create memory db");
        assert_eq!(
            crate::exec::executor::execute(&mut pager, "SELECT count(*) FROM bench;")
                .unwrap()
                .rows,
            vec![vec![Value::Integer(0)]]
        );
        assert_eq!(
            crate::exec::executor::execute(
                &mut pager,
                "SELECT count(*) FROM bench WHERE id BETWEEN 10 AND 1;"
            )
            .unwrap()
            .rows,
            vec![vec![Value::Integer(0)]]
        );
        crate::exec::executor::execute_all(
            &mut pager,
            "INSERT INTO bench VALUES (1, 10, 'row 1'), (2, 20, 'row 2');",
        )
        .unwrap();
        let result = crate::exec::executor::execute(
            &mut pager,
            "SELECT count(*) AS c FROM bench WHERE id BETWEEN 1 AND 2;",
        )
        .unwrap();
        assert_eq!(result.columns, vec!["c".to_owned()]);
        assert_eq!(result.rows, vec![vec![Value::Integer(2)]]);
        assert_eq!(
            crate::exec::executor::execute(&mut pager, "SELECT count(*) + 1 FROM bench;")
                .unwrap()
                .rows,
            vec![vec![Value::Integer(3)]]
        );
    }

    #[test]
    fn vector_order_limit_ties_follow_index_scan_direction() {
        let mut pager = Pager::open_memory().expect("failed to open memory db");
        crate::exec::executor::execute_all(
            &mut pager,
            "CREATE TABLE indexed(a TEXT, b INTEGER);\
             CREATE INDEX ia ON indexed(a);\
             INSERT INTO indexed VALUES ('x',1),('x',2),('y',3),('x',4),('y',5),('x',6);\
             CREATE TABLE composite(a TEXT, b INTEGER);\
             CREATE INDEX iab ON composite(a, b);\
             INSERT INTO composite VALUES ('x',50),('x',10),('y',40),('x',30),('y',5),('x',20);\
             CREATE TABLE plain(a TEXT, b INTEGER);\
             INSERT INTO plain VALUES ('x',1),('x',2),('y',3),('x',4),('y',5),('x',6);",
        )
        .expect("failed to seed memory db");
        let run = |pager: &mut Pager, sql: &str| -> Vec<String> {
            crate::exec::executor::execute(pager, sql)
                .expect("query failed")
                .rows
                .into_iter()
                .map(|row| {
                    row.iter()
                        .map(Value::to_cli_string)
                        .collect::<Vec<_>>()
                        .join("|")
                })
                .collect()
        };

        // Forward index scan: ties follow rowid ascending.
        assert_eq!(
            run(
                &mut pager,
                "SELECT a, b FROM indexed ORDER BY a ASC LIMIT 6;"
            ),
            ["x|1", "x|2", "x|4", "x|6", "y|3", "y|5"]
        );
        // Backward index scan: ties follow rowid descending, including the
        // offset window.
        assert_eq!(
            run(
                &mut pager,
                "SELECT a, b FROM indexed ORDER BY a DESC LIMIT 3 OFFSET 1;"
            ),
            ["y|3", "x|6", "x|4"]
        );
        // Composite indexes order ties by their remaining key columns.
        assert_eq!(
            run(
                &mut pager,
                "SELECT a, b FROM composite ORDER BY a ASC LIMIT 6;"
            ),
            ["x|10", "x|20", "x|30", "x|50", "y|5", "y|40"]
        );
        assert_eq!(
            run(
                &mut pager,
                "SELECT a, b FROM composite ORDER BY a DESC LIMIT 6;"
            ),
            ["y|40", "y|5", "x|50", "x|30", "x|20", "x|10"]
        );
        // A table scan keeps rowid order for ties in both directions.
        assert_eq!(
            run(
                &mut pager,
                "SELECT a, b FROM plain ORDER BY a DESC LIMIT 6;"
            ),
            ["y|3", "y|5", "x|1", "x|2", "x|4", "x|6"]
        );
    }

    #[test]
    fn keyless_raw_aggregate_scan_matches_scalar_results() {
        let mut pager = Pager::open_memory().expect("failed to open memory db");
        crate::exec::executor::execute_all(
            &mut pager,
            "CREATE TABLE bench(id INTEGER PRIMARY KEY, value INTEGER, text TEXT); \
             INSERT INTO bench VALUES (1, 5, '5'), (2, NULL, NULL), \
             (3, -2, '2.5'), (4, 10, 'x');",
        )
        .expect("failed to seed memory db");
        for sql in [
            "SELECT count(*), count(value), sum(value), avg(value), total(value) FROM bench;",
            "SELECT count(*), sum(value) FROM bench WHERE value > 0 AND text LIKE '5%';",
            "SELECT count(*) FROM bench WHERE value BETWEEN 0 AND 10;",
            "SELECT count(*), sum(value) FROM bench WHERE value > 100;",
            "SELECT sum(value) FROM bench WHERE value IS NOT NULL;",
            "SELECT count(*) FROM bench WHERE id BETWEEN 1 AND 2;",
        ] {
            let crate::sql::ast::Statement::Select(select) =
                crate::sql::parser::parse_statement(sql).unwrap()
            else {
                panic!("expected a select");
            };
            let vector = crate::exec::executor::execute(&mut pager, sql).unwrap();
            let scalar = execute_select_scalar(&mut pager, &select, None)
                .unwrap()
                .result;
            assert_eq!(vector, scalar, "{sql}");
        }
    }
}