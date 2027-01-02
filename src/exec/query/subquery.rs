#[allow(clippy::wildcard_imports)]
use super::*;

/// Hard safety bound on recursive-CTE expansion work (rows popped from the
/// recursion queue), independent of LIMIT, so an unbounded `UNION ALL`
/// recursion cannot grow memory without limit when no interrupt/progress
/// handler is installed.
const MAX_RECURSIVE_EXPANSIONS: usize = 10_000_000;

struct RecursiveSelectPlan {
    select: Select,
    table: SourceTable,
    filter: Option<Expr>,
}

pub(in crate::exec) fn push_binding(binding: RecursiveBinding) -> BindingGuard {
    RECURSIVE_BINDINGS.with(|bindings| bindings.borrow_mut().push(binding));
    BindingGuard
}

/// Rewrites an expression, running any subquery it contains. Correlated
/// subqueries are not supported: they fail when their outer columns are
/// resolved against the subquery alone.
///
/// Statement paths evaluate expressions lazily with [`eval::eval_with`]
/// instead; this eager resolver remains for a trigger's `WHEN` clause, which
/// has a fixed scope (only `NEW`/`OLD` values are substituted, with no row
/// context for subqueries to correlate against).
#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn resolve_subqueries(expr: &Expr, pager: &mut Pager) -> Result<Expr> {
    Ok(match expr {
        Expr::Subquery(query) => {
            let result = execute_query(pager, query)?;
            if result.columns.len() != 1 {
                return Err(Error::Message(format!(
                    "sub-select returns {} columns - expected 1",
                    result.columns.len()
                )));
            }
            let value = result
                .rows
                .into_iter()
                .next()
                .and_then(|row| row.into_iter().next())
                .unwrap_or(Value::Null);
            Expr::Literal(subquery_literal(value, &ColumnMeta::default()))
        }
        Expr::Exists { subquery, not } => {
            let exists = !execute_query(pager, subquery)?.rows.is_empty();
            let value = i64::from(if *not { !exists } else { exists });
            Expr::Literal(Literal::Integer(value))
        }
        Expr::InSubquery {
            expr,
            subquery,
            not,
        } => {
            // The eager resolver rewrites the subquery into a flat IN list,
            // which only models a single-column left operand.
            if matches!(expr.as_ref(), Expr::Row(_)) {
                return Err(Error::Unsupported("row-value IN subqueries"));
            }
            let expr = resolve_subqueries(expr, pager)?;
            let result = execute_query(pager, subquery)?;
            if result.columns.len() != 1 {
                return Err(Error::Message(format!(
                    "sub-select returns {} columns - expected 1",
                    result.columns.len()
                )));
            }
            let mut list = Vec::with_capacity(result.rows.len());
            for row in result.rows {
                if let Some(value) = row.into_iter().next() {
                    list.push(Expr::Literal(subquery_literal(
                        value,
                        &ColumnMeta::default(),
                    )));
                }
            }
            Expr::InList {
                expr: Box::new(expr),
                list,
                not: *not,
            }
        }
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
        Expr::Column { table, name } => Expr::Column {
            table: table.clone(),
            name: name.clone(),
        },
        Expr::Unary { op, expr } => Expr::Unary {
            op: *op,
            expr: Box::new(resolve_subqueries(expr, pager)?),
        },
        Expr::Binary { left, op, right } => Expr::Binary {
            left: Box::new(resolve_subqueries(left, pager)?),
            op: *op,
            right: Box::new(resolve_subqueries(right, pager)?),
        },
        Expr::Between {
            expr,
            low,
            high,
            not,
        } => Expr::Between {
            expr: Box::new(resolve_subqueries(expr, pager)?),
            low: Box::new(resolve_subqueries(low, pager)?),
            high: Box::new(resolve_subqueries(high, pager)?),
            not: *not,
        },
        Expr::InList { expr, list, not } => Expr::InList {
            expr: Box::new(resolve_subqueries(expr, pager)?),
            list: list
                .iter()
                .map(|item| resolve_subqueries(item, pager))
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
                .map(|arg| resolve_subqueries(arg, pager))
                .collect::<Result<_>>()?,
            distinct: *distinct,
            order_by: order_by.clone(),
        },
        Expr::Like {
            expr,
            pattern,
            escape,
        } => Expr::Like {
            expr: Box::new(resolve_subqueries(expr, pager)?),
            pattern: Box::new(resolve_subqueries(pattern, pager)?),
            escape: escape
                .as_ref()
                .map(|escape| resolve_subqueries(escape, pager).map(Box::new))
                .transpose()?,
        },
        Expr::Parenthesized(expr) => {
            Expr::Parenthesized(Box::new(resolve_subqueries(expr, pager)?))
        }
        Expr::Collate { expr, collation } => Expr::Collate {
            expr: Box::new(resolve_subqueries(expr, pager)?),
            collation: collation.clone(),
        },
        Expr::Cast { expr, type_name } => Expr::Cast {
            expr: Box::new(resolve_subqueries(expr, pager)?),
            type_name: type_name.clone(),
        },
        Expr::Case {
            base,
            whens,
            else_expr,
        } => Expr::Case {
            base: base
                .as_ref()
                .map(|base| resolve_subqueries(base, pager).map(Box::new))
                .transpose()?,
            whens: whens
                .iter()
                .map(|(when, then)| {
                    Ok((
                        resolve_subqueries(when, pager)?,
                        resolve_subqueries(then, pager)?,
                    ))
                })
                .collect::<Result<_>>()?,
            else_expr: else_expr
                .as_ref()
                .map(|expr| resolve_subqueries(expr, pager).map(Box::new))
                .transpose()?,
        },
        Expr::Raise { action, message } => Expr::Raise {
            action: *action,
            message: message
                .as_ref()
                .map(|message| resolve_subqueries(message, pager).map(Box::new))
                .transpose()?,
        },
        Expr::Window {
            function,
            filter,
            window,
        } => Expr::Window {
            function: Box::new(resolve_subqueries(function, pager)?),
            filter: filter
                .as_ref()
                .map(|filter| resolve_subqueries(filter, pager).map(Box::new))
                .transpose()?,
            window: resolve_window_subqueries(window, pager)?,
        },
        Expr::Filter { function, filter } => Expr::Filter {
            function: Box::new(resolve_subqueries(function, pager)?),
            filter: Box::new(resolve_subqueries(filter, pager)?),
        },
        Expr::InTable {
            expr,
            table,
            function_args,
            not,
        } => Expr::InTable {
            expr: Box::new(resolve_subqueries(expr, pager)?),
            table: table.clone(),
            function_args: function_args
                .as_ref()
                .map(|args| {
                    args.iter()
                        .map(|arg| resolve_subqueries(arg, pager))
                        .collect::<Result<Vec<_>>>()
                })
                .transpose()?,
            not: *not,
        },
        Expr::Row(items) => Expr::Row(
            items
                .iter()
                .map(|item| resolve_subqueries(item, pager))
                .collect::<Result<_>>()?,
        ),
    })
}

/// Wraps a subquery result so it keeps the result column's affinity and
/// collation. It is always annotated, even without metadata, so an integer
/// result is never mistaken for an ORDER BY / GROUP BY ordinal.
pub(in crate::exec) fn subquery_literal(value: Value, meta: &ColumnMeta) -> Literal {
    Literal::SubqueryValue {
        value: Box::new(value_to_literal(value)),
        affinity: meta
            .affinity
            .filter(|affinity| *affinity != Affinity::Blob)
            .map(|affinity| affinity_name(affinity).to_owned()),
        collation: meta
            .collation
            .filter(|collation| *collation != Collation::Binary)
            .map(|collation| collation_name(collation).clone()),
    }
}

pub(in crate::exec) fn cte_refs_query(query: &Query, name: &str) -> RefCount {
    match query {
        Query::Select(select) => cte_refs_select(select, name),
        Query::Compound(compound) => {
            let mut count = RefCount::default();
            if let Some(with) = &compound.with {
                for cte in &with.ctes {
                    let refs = cte_refs_query(&cte.body, name);
                    count.nested += refs.total();
                }
            }
            for part in &compound.parts {
                count.add(cte_refs_select(part, name));
            }
            for term in &compound.order_by {
                count.nested += cte_refs_expr(&term.expr, name);
            }
            for expr in [&compound.limit, &compound.offset].into_iter().flatten() {
                count.nested += cte_refs_expr(expr, name);
            }
            count
        }
    }
}

pub(in crate::exec) fn cte_refs_select(select: &Select, name: &str) -> RefCount {
    let mut count = RefCount::default();
    if let Some(with) = &select.with {
        for cte in &with.ctes {
            let refs = cte_refs_query(&cte.body, name);
            count.nested += refs.total();
        }
    }
    for table in &select.from {
        match &table.source {
            TableSource::CteRef(cte) if cte.eq_ignore_ascii_case(name) => count.direct += 1,
            TableSource::CteRef(_)
            | TableSource::Table(_)
            | TableSource::TableValuedFunction { .. } => {}
            TableSource::Subquery(query) => {
                let refs = cte_refs_query(query, name);
                count.nested += refs.total();
            }
            TableSource::RecursiveCte(cte) => {
                let refs = cte_refs_query(&cte.initial, name);
                count.nested += refs.total();
                let refs = cte_refs_query(&cte.term, name);
                count.nested += refs.total();
            }
            TableSource::Function { args, .. } => {
                for arg in args {
                    count.nested += cte_refs_expr(arg, name);
                }
            }
            TableSource::Join(tables) => {
                for table in tables {
                    if let TableSource::Subquery(query) = &table.source {
                        let refs = cte_refs_query(query, name);
                        count.nested += refs.total();
                    }
                    if let Some(on) = &table.on {
                        count.nested += cte_refs_expr(on, name);
                    }
                }
            }
        }
        if let Some(on) = &table.on {
            count.nested += cte_refs_expr(on, name);
        }
    }
    for item in &select.items {
        if let SelectItem::Expr { expr, .. } = item {
            count.nested += cte_refs_expr(expr, name);
        }
    }
    for expr in select
        .filter
        .iter()
        .chain(&select.group_by)
        .chain(select.having.iter())
    {
        count.nested += cte_refs_expr(expr, name);
    }
    for def in &select.window_defs {
        count.nested += cte_refs_window(&def.spec, name);
    }
    for term in &select.order_by {
        count.nested += cte_refs_expr(&term.expr, name);
    }
    for expr in [&select.limit, &select.offset].into_iter().flatten() {
        count.nested += cte_refs_expr(expr, name);
    }
    count
}

pub(in crate::exec) fn cte_refs_window(window: &WindowSpec, name: &str) -> usize {
    let mut count: usize = window
        .partition_by
        .iter()
        .map(|expr| cte_refs_expr(expr, name))
        .sum();
    for term in &window.order_by {
        count += cte_refs_expr(&term.expr, name);
    }
    if let Some(frame) = &window.frame {
        for bound in [&frame.start, &frame.end] {
            if let FrameBound::Preceding(expr) | FrameBound::Following(expr) = bound {
                count += cte_refs_expr(expr, name);
            }
        }
    }
    count
}

pub(in crate::exec) fn cte_refs_expr(expr: &Expr, name: &str) -> usize {
    let recurse = |expr: &Expr| cte_refs_expr(expr, name);
    match expr {
        Expr::Subquery(query)
        | Expr::Exists {
            subquery: query, ..
        } => cte_refs_query(query, name).total(),
        Expr::InSubquery { expr, subquery, .. } => {
            recurse(expr) + cte_refs_query(subquery, name).total()
        }
        Expr::Filter { function, filter } => recurse(function) + recurse(filter),
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            recurse(expr)
                + function_args
                    .iter()
                    .flatten()
                    .map(|arg| cte_refs_expr(arg, name))
                    .sum::<usize>()
        }
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => recurse(expr),
        Expr::Binary { left, right, .. } => recurse(left) + recurse(right),
        Expr::Between {
            expr, low, high, ..
        } => recurse(expr) + recurse(low) + recurse(high),
        Expr::InList { expr, list, .. } => recurse(expr) + list.iter().map(recurse).sum::<usize>(),
        Expr::Row(items) => items.iter().map(recurse).sum(),
        Expr::Function { args, .. } => args.iter().map(recurse).sum(),
        Expr::Like {
            expr,
            pattern,
            escape,
        } => recurse(expr) + recurse(pattern) + escape.as_deref().map_or(0, recurse),
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            base.as_deref().map_or(0, recurse)
                + whens
                    .iter()
                    .map(|(when, then)| recurse(when) + recurse(then))
                    .sum::<usize>()
                + else_expr.as_deref().map_or(0, recurse)
        }
        Expr::Raise { message, .. } => message.as_deref().map_or(0, recurse),
        Expr::Window {
            function,
            filter,
            window,
        } => {
            recurse(function) + filter.as_deref().map_or(0, recurse) + cte_refs_window(window, name)
        }
        Expr::Literal(_) | Expr::TriggerValue { .. } | Expr::Parameter(_) | Expr::Column { .. } => {
            0
        }
    }
}

pub(in crate::exec) fn circular_reference(name: &str) -> Error {
    Error::Message(format!("circular reference: {name}"))
}

pub(in crate::exec) fn multiple_references(name: &str) -> Error {
    Error::Message(format!("multiple references to recursive table: {name}"))
}

pub(in crate::exec) fn multiple_recursive_references(name: &str) -> Error {
    Error::Message(format!("multiple recursive references: {name}"))
}

/// Turns a resolved CTE body into the FROM source that materializes it: a
/// plain derived table, or a recursive CTE when the body refers to itself.
pub(in crate::exec) fn build_cte_expansion(
    name: &str,
    columns: &[String],
    body: &Query,
) -> Result<TableSource> {
    let refs = cte_refs_query(body, name);
    if refs.total() == 0 {
        return Ok(TableSource::Subquery(Box::new(body.clone())));
    }
    let Query::Compound(compound) = body else {
        return Err(circular_reference(name));
    };
    let parts = &compound.parts;
    let ops = &compound.ops;
    let n = parts.len();
    if n < 2 {
        return Err(circular_reference(name));
    }
    if ops.len() != n - 1 {
        return Err(Error::Message(
            "malformed compound query: operator/part count mismatch".to_owned(),
        ));
    }
    let suffix_op = ops[n - 2];
    if !matches!(suffix_op, CompoundOp::Union | CompoundOp::UnionAll) {
        return Err(circular_reference(name));
    }
    let last = cte_refs_select(&parts[n - 1], name);
    if last.direct == 0 {
        return Err(circular_reference(name));
    }
    // The recursive part is the maximal suffix where every arm reads the
    // recursive table directly and the arm's own operator (the one joining it
    // to the arm on its left) is the rightmost arm's operator.
    let mut start = n - 1;
    while start > 0 {
        let candidate = start - 1;
        if candidate == 0 || ops[candidate - 1] != suffix_op {
            break;
        }
        if cte_refs_select(&parts[candidate], name).direct == 0 {
            break;
        }
        start = candidate;
    }
    if start == 0 {
        return Err(circular_reference(name));
    }
    for part in &parts[..start] {
        if cte_refs_select(part, name).total() > 0 {
            return Err(circular_reference(name));
        }
    }
    for part in &parts[start..] {
        let refs = cte_refs_select(part, name);
        if refs.direct > 1 {
            return Err(multiple_references(name));
        }
        if refs.nested > 0 {
            return Err(multiple_recursive_references(name));
        }
        validate_recursive_arm(part)?;
    }
    let make_query = |arms: &[Select], ops: &[CompoundOp]| -> Query {
        if arms.len() == 1 {
            Query::Select(arms[0].clone())
        } else {
            Query::Compound(Compound {
                with: None,
                parts: arms.to_vec(),
                ops: ops.to_vec(),
                order_by: Vec::new(),
                limit: None,
                offset: None,
            })
        }
    };
    let initial = make_query(&parts[..start], &ops[..start - 1]);
    let term = make_query(&parts[start..], &ops[start..n - 1]);
    Ok(TableSource::RecursiveCte(Box::new(RecursiveCte {
        name: name.to_owned(),
        columns: columns.to_vec(),
        initial: Box::new(initial),
        term: Box::new(term),
        union_all: suffix_op == CompoundOp::UnionAll,
        order_by: compound.order_by.clone(),
        limit: compound.limit.clone(),
        offset: compound.offset.clone(),
    })))
}

pub(in crate::exec) fn validate_recursive_arm(part: &Select) -> Result<()> {
    if !part.group_by.is_empty() || is_aggregate_query(part) {
        return Err(Error::Message(
            "recursive aggregate queries not supported".to_owned(),
        ));
    }
    let has_window = !part.window_defs.is_empty()
        || part
            .items
            .iter()
            .any(|item| matches!(item, SelectItem::Expr { expr, .. } if contains_window(expr)))
        || part.order_by.iter().any(|term| contains_window(&term.expr))
        || part.filter.as_ref().is_some_and(contains_window)
        || part.group_by.iter().any(contains_window)
        || part.having.as_ref().is_some_and(contains_window);
    if has_window {
        return Err(Error::Message(
            "cannot use window functions in recursive queries".to_owned(),
        ));
    }
    Ok(())
}

pub(in crate::exec) fn compare_queue_keys(
    left: &[(Value, Collation, bool)],
    right: &[(Value, Collation, bool)],
    encoding: TextEncoding,
) -> Ordering {
    for ((left, left_collation, descending), (right, _, _)) in left.iter().zip(right) {
        let ordering = left.sort_cmp_with_encoding(right, *left_collation, encoding);
        let ordering = if *descending {
            ordering.reverse()
        } else {
            ordering
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    Ordering::Equal
}

/// Materializes a recursive CTE following SQLite's queue algorithm: the setup
/// arms seed the queue, then one row at a time is bound to the recursive table
/// and the recursive arms are appended.
#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn materialize_recursive(
    pager: &mut Pager,
    cte: &RecursiveCte,
    alias: Option<&str>,
    outer: Option<&RowContext<'_>>,
    row_cap: Option<usize>,
) -> Result<Source> {
    let (initial, metas) = run_cte_initial(pager, &cte.initial, outer)?;
    let body_columns = initial.columns;
    let mut columns = body_columns.clone();
    if !cte.columns.is_empty() {
        if cte.columns.len() != columns.len() {
            return Err(Error::Message(format!(
                "table {} has {} values for {} columns",
                cte.name,
                columns.len(),
                cte.columns.len()
            )));
        }
        columns.clone_from(&cte.columns);
    }
    let width = columns.len();
    let collations: Vec<Collation> = (0..width)
        .map(|index| {
            metas
                .get(index)
                .and_then(|meta| meta.collation)
                .unwrap_or_default()
        })
        .collect();
    let affinities: Vec<Affinity> = (0..width)
        .map(|index| {
            metas
                .get(index)
                .and_then(|meta| meta.affinity)
                .unwrap_or(Affinity::Blob)
        })
        .collect();

    let mut order_terms = Vec::new();
    for (position, term) in cte.order_by.iter().enumerate() {
        let index = order_column_index(&term.expr, &body_columns).map_err(|_| {
            Error::Message(format!(
                "{} ORDER BY term does not match any column in the result set",
                ordinal_name(position + 1)
            ))
        })?;
        order_terms.push((
            index,
            term.descending,
            collations.get(index).copied().unwrap_or_default(),
        ));
    }

    let limit = match &cte.limit {
        Some(expr) => limit_value(&eval_constant_query(pager, expr)?)?,
        None => None,
    };
    let offset = match &cte.offset {
        Some(expr) => offset_value(&eval_constant_query(pager, expr)?)?,
        None => 0,
    };

    // Fast path for the common case: UNION ALL with no ORDER BY.
    // This avoids RecQueue/RowKey overhead and uses a tight FIFO loop.
    if cte.union_all && order_terms.is_empty() {
        return materialize_recursive_union_all_fifo(
            pager,
            cte,
            alias,
            outer,
            row_cap,
            columns,
            collations,
            affinities,
            initial.rows,
            limit,
            offset,
        );
    }

    let mut queue = RecQueue::new(order_terms, pager.header().text_encoding);
    let mut seen = if cte.union_all {
        None
    } else {
        Some(BTreeSet::new())
    };
    let initial_len = initial.rows.len();
    let mut output: Vec<SourceRow> =
        Vec::with_capacity(row_cap.unwrap_or(initial_len.saturating_add(16)));
    let mut recursive_plan = None;
    let mut recursive_plan_initialized = false;
    let mut offset_remaining = offset;

    for row in initial.rows {
        if let Some(seen) = &mut seen
            && !seen.insert(RowKey::new(
                row.clone(),
                &collations,
                pager.header().text_encoding,
            ))
        {
            continue;
        }
        queue.push(row);
    }

    let mut expansions = 0usize;

    while let Some(row) = queue.pop() {
        expansions += 1;
        if expansions > MAX_RECURSIVE_EXPANSIONS {
            return Err(Error::Message(
                "recursive CTE expansion exceeded the safety limit".to_owned(),
            ));
        }
        // Honor sqlite3_interrupt / progress handlers during recursion, as
        // the row-evaluation path does for ordinary scans.
        pager.exec_check()?;
        // OFFSET rows are expanded but never output.
        if offset_remaining > 0 {
            offset_remaining -= 1;
            expand_recursive_row(
                pager,
                cte,
                &columns,
                &collations,
                &affinities,
                &row,
                outer,
                &mut queue,
                &mut seen,
                &mut recursive_plan,
                &mut recursive_plan_initialized,
            )?;
            continue;
        }
        if limit.is_some_and(|limit| output.len() >= limit)
            || row_cap.is_some_and(|cap| output.len() >= cap)
        {
            break;
        }
        let at_limit = limit.is_some_and(|limit| output.len() + 1 >= limit)
            || row_cap.is_some_and(|cap| output.len() + 1 >= cap);
        if at_limit {
            output.push(SourceRow {
                values: row,
                rowids: vec![None],
            });
            break;
        }
        expand_recursive_row(
            pager,
            cte,
            &columns,
            &collations,
            &affinities,
            &row,
            outer,
            &mut queue,
            &mut seen,
            &mut recursive_plan,
            &mut recursive_plan_initialized,
        )?;
        output.push(SourceRow {
            values: row,
            rowids: vec![None],
        });
    }

    Ok(Source {
        tables: vec![SourceTable::new(
            alias.unwrap_or(&cte.name).to_owned(),
            columns,
            collations,
            affinities,
        )],
        rows: output,
    })
}

#[derive(Clone, Copy)]
struct SimpleIntIncrementPlan {
    step: i64,
    cmp: IntCmpOp,
    bound: i64,
}

#[derive(Clone, Copy)]
enum IntCmpOp {
    Lt,
    Le,
    Gt,
    Ge,
}

impl IntCmpOp {
    fn allows(self, current: i64, bound: i64) -> bool {
        match self {
            Self::Lt => current < bound,
            Self::Le => current <= bound,
            Self::Gt => current > bound,
            Self::Ge => current >= bound,
        }
    }
}

fn expr_as_int_lit(expr: &Expr) -> Option<i64> {
    match expr {
        Expr::Literal(Literal::Integer(v)) => Some(*v),
        Expr::Parenthesized(inner) => expr_as_int_lit(inner),
        Expr::Unary {
            op: crate::sql::ast::UnaryOp::Plus,
            expr,
        } => expr_as_int_lit(expr),
        Expr::Unary {
            op: crate::sql::ast::UnaryOp::Minus,
            expr,
        } => expr_as_int_lit(expr).and_then(i64::checked_neg),
        _ => None,
    }
}

fn is_recursive_col(expr: &Expr, table_name: &str, col_name: &str) -> bool {
    match expr {
        Expr::Column { table, name } => {
            name.eq_ignore_ascii_case(col_name)
                && table
                    .as_deref()
                    .is_none_or(|t| t.eq_ignore_ascii_case(table_name))
        }
        Expr::Parenthesized(inner) => is_recursive_col(inner, table_name, col_name),
        _ => false,
    }
}

fn simple_increment_step(expr: &Expr, table_name: &str, col_name: &str) -> Option<i64> {
    match expr {
        Expr::Binary {
            left,
            op: crate::sql::ast::BinaryOp::Add,
            right,
        } => {
            if is_recursive_col(left, table_name, col_name) {
                expr_as_int_lit(right)
            } else if is_recursive_col(right, table_name, col_name) {
                expr_as_int_lit(left)
            } else {
                None
            }
        }
        Expr::Binary {
            left,
            op: crate::sql::ast::BinaryOp::Sub,
            right,
        } => {
            if is_recursive_col(left, table_name, col_name) {
                expr_as_int_lit(right).and_then(i64::checked_neg)
            } else {
                None
            }
        }
        Expr::Parenthesized(inner) => simple_increment_step(inner, table_name, col_name),
        _ => None,
    }
}

fn simple_int_cmp(filter: &Expr, table_name: &str, col_name: &str) -> Option<(IntCmpOp, i64)> {
    match filter {
        Expr::Binary { left, op, right } => {
            if is_recursive_col(left, table_name, col_name) {
                let bound = expr_as_int_lit(right)?;
                let cmp = match op {
                    crate::sql::ast::BinaryOp::Lt => IntCmpOp::Lt,
                    crate::sql::ast::BinaryOp::LtEq => IntCmpOp::Le,
                    crate::sql::ast::BinaryOp::Gt => IntCmpOp::Gt,
                    crate::sql::ast::BinaryOp::GtEq => IntCmpOp::Ge,
                    _ => return None,
                };
                Some((cmp, bound))
            } else if is_recursive_col(right, table_name, col_name) {
                let bound = expr_as_int_lit(left)?;
                let cmp = match op {
                    crate::sql::ast::BinaryOp::Lt => IntCmpOp::Gt,
                    crate::sql::ast::BinaryOp::LtEq => IntCmpOp::Ge,
                    crate::sql::ast::BinaryOp::Gt => IntCmpOp::Lt,
                    crate::sql::ast::BinaryOp::GtEq => IntCmpOp::Le,
                    _ => return None,
                };
                Some((cmp, bound))
            } else {
                None
            }
        }
        Expr::Parenthesized(inner) => simple_int_cmp(inner, table_name, col_name),
        _ => None,
    }
}

fn simple_int_increment_plan(plan: &RecursiveSelectPlan) -> Option<SimpleIntIncrementPlan> {
    if plan.table.columns.len() != 1 || plan.select.items.len() != 1 {
        return None;
    }
    let col_name = &plan.table.columns[0];
    let table_name = &plan.table.name;
    let SelectItem::Expr { expr, .. } = &plan.select.items[0] else {
        return None;
    };
    let step = simple_increment_step(expr, table_name, col_name)?;
    let filter = plan.filter.as_ref()?;
    let (cmp, bound) = simple_int_cmp(filter, table_name, col_name)?;
    Some(SimpleIntIncrementPlan { step, cmp, bound })
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn materialize_recursive_union_all_fifo(
    pager: &mut Pager,
    cte: &RecursiveCte,
    alias: Option<&str>,
    outer: Option<&RowContext<'_>>,
    row_cap: Option<usize>,
    columns: Vec<String>,
    collations: Vec<Collation>,
    affinities: Vec<Affinity>,
    initial_rows: Vec<Vec<Value>>,
    limit: Option<usize>,
    mut offset: usize,
) -> Result<Source> {
    let max_output = match (limit, row_cap) {
        (Some(l), Some(c)) => Some(l.min(c)),
        (Some(l), None) => Some(l),
        (None, Some(c)) => Some(c),
        (None, None) => None,
    };
    let mut output: Vec<SourceRow> = Vec::with_capacity(
        max_output.unwrap_or_else(|| initial_rows.len().saturating_add(16)),
    );

    // Prepare the recursive plan eagerly so we can use a tight specialized path.
    let mut recursive_plan = None;
    let mut recursive_plan_initialized = false;
    if let Query::Select(select) = cte.term.as_ref() {
        recursive_plan = prepare_recursive_select(
            pager,
            select,
            &cte.name,
            &columns,
            &collations,
            &affinities,
        )?;
        recursive_plan_initialized = true;
    }

    // Fast path for the common benchmark shape:
    // single-column integer VALUES seed, UNION ALL, simple `col + k` step,
    // simple integer comparison filter.
    if let Some(simple) = recursive_plan.as_ref().and_then(simple_int_increment_plan) {
        let overflow_safe = match simple.cmp {
            IntCmpOp::Lt | IntCmpOp::Le => {
                simple.step >= 0 && simple.bound.checked_add(simple.step).is_some()
            }
            IntCmpOp::Gt | IntCmpOp::Ge => {
                simple.step <= 0 && simple.bound.checked_add(simple.step).is_some()
            }
        };
        if overflow_safe
            && initial_rows.iter().all(|r| {
                r.len() == 1
                    && matches!(
                        r.first(),
                        Some(Value::Integer(v)) if v.checked_add(simple.step).is_some()
                    )
            })
        {
            // Reserve output up front to avoid repeated Vec growth reallocations.
            // This is an estimate (safe to over/under-estimate).
            if offset == 0 {
                let est = if initial_rows.len() == 1 {
                    let Value::Integer(cur) = initial_rows[0][0] else {
                        unreachable!("checked above");
                    };
                    match simple.cmp {
                        IntCmpOp::Lt if simple.step > 0 && cur < simple.bound => {
                            ((i128::from(simple.bound) - i128::from(cur))
                                / i128::from(simple.step)) as usize
                                + 2
                        }
                        IntCmpOp::Le if simple.step > 0 && cur <= simple.bound => {
                            ((i128::from(simple.bound) - i128::from(cur))
                                / i128::from(simple.step)) as usize
                                + 2
                        }
                        IntCmpOp::Gt if simple.step < 0 && cur > simple.bound => {
                            ((i128::from(cur) - i128::from(simple.bound))
                                / (-i128::from(simple.step))) as usize
                                + 2
                        }
                        IntCmpOp::Ge if simple.step < 0 && cur >= simple.bound => {
                            ((i128::from(cur) - i128::from(simple.bound))
                                / (-i128::from(simple.step))) as usize
                                + 2
                        }
                        _ => 1,
                    }
                } else {
                    initial_rows.len()
                };
                let cap = max_output.unwrap_or(est);
                if cap > output.capacity() {
                    output.reserve(cap - output.capacity());
                }
            }

            let mut expansions: usize = 0;

            if initial_rows.len() == 1 {
                let Value::Integer(mut cur) = initial_rows[0][0] else {
                    unreachable!("checked above");
                };

                // Tight no-OFFSET/no-LIMIT loop for the common case.
                if offset == 0 && max_output.is_none() {
                    loop {
                        expansions += 1;
                        if expansions > MAX_RECURSIVE_EXPANSIONS {
                            return Err(Error::Message(
                                "recursive CTE expansion exceeded the safety limit".to_owned(),
                            ));
                        }
                        pager.exec_check()?;

                        let next = if simple.cmp.allows(cur, simple.bound) {
                            Some(cur + simple.step)
                        } else {
                            None
                        };
                        output.push(SourceRow {
                            values: vec![Value::Integer(cur)],
                            rowids: vec![None],
                        });
                        if let Some(n) = next {
                            cur = n;
                        } else {
                            break;
                        }
                    }
                } else {
                    loop {
                        expansions += 1;
                        if expansions > MAX_RECURSIVE_EXPANSIONS {
                            return Err(Error::Message(
                                "recursive CTE expansion exceeded the safety limit".to_owned(),
                            ));
                        }
                        pager.exec_check()?;

                        let next = if simple.cmp.allows(cur, simple.bound) {
                            Some(cur + simple.step)
                        } else {
                            None
                        };

                        if offset > 0 {
                            offset -= 1;
                            if let Some(n) = next {
                                cur = n;
                                continue;
                            }
                            break;
                        }
                        if max_output.is_some_and(|cap| output.len() >= cap) {
                            break;
                        }
                        let at_limit = max_output.is_some_and(|cap| output.len() + 1 >= cap);
                        output.push(SourceRow {
                            values: vec![Value::Integer(cur)],
                            rowids: vec![None],
                        });
                        if at_limit {
                            break;
                        }
                        if let Some(n) = next {
                            cur = n;
                        } else {
                            break;
                        }
                    }
                }
            } else {
                let mut queue: std::collections::VecDeque<i64> =
                    std::collections::VecDeque::with_capacity(initial_rows.len());
                for row in &initial_rows {
                    let Value::Integer(v) = row[0] else {
                        unreachable!("checked above");
                    };
                    queue.push_back(v);
                }

                while let Some(cur) = queue.pop_front() {
                    expansions += 1;
                    if expansions > MAX_RECURSIVE_EXPANSIONS {
                        return Err(Error::Message(
                            "recursive CTE expansion exceeded the safety limit".to_owned(),
                        ));
                    }
                    pager.exec_check()?;

                    let next = if simple.cmp.allows(cur, simple.bound) {
                        Some(cur + simple.step)
                    } else {
                        None
                    };

                    if offset > 0 {
                        offset -= 1;
                        if let Some(n) = next {
                            queue.push_back(n);
                        }
                        continue;
                    }
                    if max_output.is_some_and(|cap| output.len() >= cap) {
                        break;
                    }
                    let at_limit = max_output.is_some_and(|cap| output.len() + 1 >= cap);
                    output.push(SourceRow {
                        values: vec![Value::Integer(cur)],
                        rowids: vec![None],
                    });
                    if at_limit {
                        break;
                    }
                    if let Some(n) = next {
                        queue.push_back(n);
                    }
                }
            }

            return Ok(Source {
                tables: vec![SourceTable::new(
                    alias.unwrap_or(&cte.name).to_owned(),
                    columns,
                    collations,
                    affinities,
                )],
                rows: output,
            });
        }
    }

    let mut queue: std::collections::VecDeque<Vec<Value>> = initial_rows.into();
    let mut expansions: usize = 0;

    while let Some(row) = queue.pop_front() {
        expansions += 1;
        if expansions > MAX_RECURSIVE_EXPANSIONS {
            return Err(Error::Message(
                "recursive CTE expansion exceeded the safety limit".to_owned(),
            ));
        }
        // Honor sqlite3_interrupt / progress handlers during recursion, as
        // the row-evaluation path does for ordinary scans.
        pager.exec_check()?;

        // OFFSET rows are expanded but never output.
        if offset > 0 {
            offset -= 1;
            expand_recursive_row_fifo(
                pager,
                cte,
                &columns,
                &collations,
                &affinities,
                &row,
                outer,
                &mut queue,
                &mut recursive_plan,
                &mut recursive_plan_initialized,
            )?;
            continue;
        }
        if max_output.is_some_and(|cap| output.len() >= cap) {
            break;
        }
        let at_limit = max_output.is_some_and(|cap| output.len() + 1 >= cap);
        if at_limit {
            output.push(SourceRow {
                values: row,
                rowids: vec![None],
            });
            break;
        }
        expand_recursive_row_fifo(
            pager,
            cte,
            &columns,
            &collations,
            &affinities,
            &row,
            outer,
            &mut queue,
            &mut recursive_plan,
            &mut recursive_plan_initialized,
        )?;
        output.push(SourceRow {
            values: row,
            rowids: vec![None],
        });
    }

    Ok(Source {
        tables: vec![SourceTable::new(
            alias.unwrap_or(&cte.name).to_owned(),
            columns,
            collations,
            affinities,
        )],
        rows: output,
    })
}

/// Runs one row through the recursive arms, appending their output to the
/// queue.
#[allow(clippy::too_many_arguments)]
fn expand_recursive_row(
    pager: &mut Pager,
    cte: &RecursiveCte,
    columns: &[String],
    collations: &[Collation],
    affinities: &[Affinity],
    row: &[Value],
    outer: Option<&RowContext<'_>>,
    queue: &mut RecQueue,
    seen: &mut Option<BTreeSet<RowKey>>,
    recursive_plan: &mut Option<RecursiveSelectPlan>,
    recursive_plan_initialized: &mut bool,
) -> Result<()> {
    if !*recursive_plan_initialized {
        *recursive_plan_initialized = true;
        if let Query::Select(select) = cte.term.as_ref() {
            *recursive_plan = prepare_recursive_select(
                pager, select, &cte.name, columns, collations, affinities,
            )?;
        }
    }

    if let Some(plan) = recursive_plan {
        if let Some(new_row) = evaluate_recursive_select(pager, plan, row, outer)? {
            if new_row.len() != columns.len() {
                let op_name = if cte.union_all { "UNION ALL" } else { "UNION" };
                return Err(Error::Message(format!(
                    "SELECTs to the left and right of {op_name} do not have the same number of result columns"
                )));
            }
            if let Some(seen) = seen
                && !seen.insert(RowKey::new(
                    new_row.clone(),
                    collations,
                    pager.header().text_encoding,
                ))
            {
                return Ok(());
            }
            queue.push(new_row);
        }
        return Ok(());
    }

    let guard = push_binding(RecursiveBinding {
        name: cte.name.clone(),
        columns: columns.to_vec(),
        collations: collations.to_vec(),
        affinities: affinities.to_vec(),
        values: row.to_vec(),
    });
    let term = match cte.term.as_ref() {
        Query::Select(select) => execute_select_scalar(pager, select, outer).map(|out| out.result),
        Query::Compound(compound) => execute_compound_with_outer(pager, compound, outer),
    };
    drop(guard);
    let term = term?;
    append_recursive_rows(pager, term.rows, cte, columns, collations, queue, seen)
}

/// FIFO/UNION ALL variant (no dedup, no ORDER BY queue ordering).
#[allow(clippy::too_many_arguments)]
fn expand_recursive_row_fifo(
    pager: &mut Pager,
    cte: &RecursiveCte,
    columns: &[String],
    collations: &[Collation],
    affinities: &[Affinity],
    row: &[Value],
    outer: Option<&RowContext<'_>>,
    queue: &mut std::collections::VecDeque<Vec<Value>>,
    recursive_plan: &mut Option<RecursiveSelectPlan>,
    recursive_plan_initialized: &mut bool,
) -> Result<()> {
    if !*recursive_plan_initialized {
        *recursive_plan_initialized = true;
        if let Query::Select(select) = cte.term.as_ref() {
            *recursive_plan = prepare_recursive_select(
                pager, select, &cte.name, columns, collations, affinities,
            )?;
        }
    }

    if let Some(plan) = recursive_plan {
        if let Some(new_row) = evaluate_recursive_select(pager, plan, row, outer)? {
            if new_row.len() != columns.len() {
                return Err(Error::Message(
                    "SELECTs to the left and right of UNION ALL do not have the same number of result columns"
                        .to_owned(),
                ));
            }
            queue.push_back(new_row);
        }
        return Ok(());
    }

    let guard = push_binding(RecursiveBinding {
        name: cte.name.clone(),
        columns: columns.to_vec(),
        collations: collations.to_vec(),
        affinities: affinities.to_vec(),
        values: row.to_vec(),
    });
    let term = match cte.term.as_ref() {
        Query::Select(select) => execute_select_scalar(pager, select, outer).map(|out| out.result),
        Query::Compound(compound) => execute_compound_with_outer(pager, compound, outer),
    };
    drop(guard);
    let term = term?;
    for new_row in term.rows {
        if new_row.len() != columns.len() {
            return Err(Error::Message(
                "SELECTs to the left and right of UNION ALL do not have the same number of result columns"
                    .to_owned(),
            ));
        }
        queue.push_back(new_row);
    }
    Ok(())
}

fn append_recursive_rows(
    pager: &Pager,
    rows: impl IntoIterator<Item = Vec<Value>>,
    cte: &RecursiveCte,
    columns: &[String],
    collations: &[Collation],
    queue: &mut RecQueue,
    seen: &mut Option<BTreeSet<RowKey>>,
) -> Result<()> {
    let op_name = if cte.union_all { "UNION ALL" } else { "UNION" };
    for new_row in rows {
        if new_row.len() != columns.len() {
            return Err(Error::Message(format!(
                "SELECTs to the left and right of {op_name} do not have the same number of result columns"
            )));
        }
        if let Some(seen) = seen
            && !seen.insert(RowKey::new(
                new_row.clone(),
                collations,
                pager.header().text_encoding,
            ))
        {
            continue;
        }
        queue.push(new_row);
    }
    Ok(())
}

fn prepare_recursive_select(
    pager: &mut Pager,
    select: &Select,
    recursive_name: &str,
    columns: &[String],
    collations: &[Collation],
    affinities: &[Affinity],
) -> Result<Option<RecursiveSelectPlan>> {
    let mut select = select.clone();
    normalize_select(pager, &mut select)?;
    if select.with.is_some()
        || select.values.is_some()
        || select.distinct
        || !select.group_by.is_empty()
        || select.having.is_some()
        || !select.window_defs.is_empty()
        || !select.order_by.is_empty()
        || select.limit.is_some()
        || select.offset.is_some()
        || select.items.is_empty()
        || select
            .items
            .iter()
            .any(|item| !matches!(item, SelectItem::Expr { .. }))
        || select.items.iter().any(|item| match item {
            SelectItem::Expr { expr, .. } => expr_has_unqualified_rowid(expr),
            SelectItem::Wildcard(_) => false,
        })
        || select
            .filter
            .as_ref()
            .is_some_and(expr_has_unqualified_rowid)
        || select.from.len() != 1
    {
        return Ok(None);
    }

    let table_ref = &select.from[0];
    if table_ref.schema.is_some()
        || !table_ref.column_aliases.is_empty()
        || table_ref.join != JoinKind::Plain
        || table_ref.natural
        || table_ref.constraint != JoinConstraint::None
        || table_ref.on.is_some()
        || table_ref.is_view
        || table_ref.indexed_by.is_some()
        || !matches!(
            &table_ref.source,
            TableSource::CteRef(name) if name.eq_ignore_ascii_case(recursive_name)
        )
    {
        return Ok(None);
    }

    let name = table_ref
        .alias
        .as_deref()
        .unwrap_or(recursive_name)
        .to_owned();
    let table = SourceTable::new(
        name,
        columns.to_vec(),
        collations.to_vec(),
        affinities.to_vec(),
    );
    validate_qualified_ambiguity(&select, std::slice::from_ref(&table))?;
    let filter = select
        .filter
        .as_ref()
        .map(|filter| resolve_where_aliases(pager, filter, &select, std::slice::from_ref(&table)))
        .transpose()?;
    Ok(Some(RecursiveSelectPlan {
        select,
        table,
        filter,
    }))
}

fn evaluate_recursive_select(
    pager: &mut Pager,
    plan: &RecursiveSelectPlan,
    row: &[Value],
    outer: Option<&RowContext<'_>>,
) -> Result<Option<Vec<Value>>> {
    let table = &plan.table;
    let table_row = TableRow {
        name: &table.name,
        columns: &table.columns,
        values: row,
        collations: &table.collations,
        affinities: &table.affinities,
        rowid: None,
        has_rowid: false,
        hidden: &table.hidden,
        merged: Vec::new(),
        aux: None,
    };
    let scope = [table_row];
    let context = RowContext::nested(&scope, outer);
    let mut hooks = ExecutorHooks { pager };
    if let Some(filter) = &plan.filter {
        hooks.pager.exec_check()?;
        if !eval::is_truthy(&eval::eval_with(filter, &context, &mut hooks)?) {
            let null_values = vec![Value::Null; row.len()];
            let null_table_row = TableRow {
                name: &table.name,
                columns: &table.columns,
                values: &null_values,
                collations: &table.collations,
                affinities: &table.affinities,
                rowid: None,
                has_rowid: false,
                hidden: &table.hidden,
                merged: Vec::new(),
                aux: None,
            };
            let null_scope = [null_table_row];
            let null_context = RowContext::nested(&null_scope, outer);
            for item in &plan.select.items {
                if let SelectItem::Expr { expr, .. } = item {
                    preflight_recursive_expr(expr, &null_context, &mut hooks)?;
                }
            }
            preflight_recursive_expr(filter, &null_context, &mut hooks)?;
            return Ok(None);
        }
    }
    hooks.pager.exec_check()?;
    let mut values = Vec::with_capacity(plan.select.items.len());
    for item in &plan.select.items {
        match item {
            SelectItem::Expr { expr, .. } => {
                values.push(eval::eval_with(expr, &context, &mut hooks)?);
            }
            SelectItem::Wildcard(_) => unreachable!("recursive plan excludes wildcards"),
        }
    }
    Ok(Some(values))
}

fn preflight_recursive_expr(
    expr: &Expr,
    context: &RowContext<'_>,
    hooks: &mut ExecutorHooks<'_>,
) -> Result<()> {
    match eval::eval_with(expr, context, hooks) {
        Ok(_) | Err(Error::Message(_) | Error::Raise { .. }) => Ok(()),
        Err(err) => Err(err),
    }
}

/// Runs the setup arms and returns their rows plus the output column metadata
/// of the leftmost setup arm.
pub(in crate::exec) fn run_cte_initial(
    pager: &mut Pager,
    query: &Query,
    outer: Option<&RowContext<'_>>,
) -> Result<(QueryResult, Vec<ColumnMeta>)> {
    match query {
        Query::Select(select) => {
            let output = execute_select_scalar(pager, select, outer)?;
            Ok((output.result, output.columns))
        }
        Query::Compound(compound) => {
            let result = execute_compound_with_outer(pager, compound, outer)?;
            let metas = match compound.parts.first() {
                Some(part) => execute_select_scalar(pager, part, outer)?.columns,
                None => Vec::new(),
            };
            Ok((result, metas))
        }
    }
}

pub(in crate::exec) fn ordinal_name(position: usize) -> String {
    let suffix = match position % 10 {
        1 if position % 100 != 11 => "st",
        2 if position % 100 != 12 => "nd",
        3 if position % 100 != 13 => "rd",
        _ => "th",
    };
    format!("{position}{suffix}")
}
