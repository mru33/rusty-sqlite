#[allow(clippy::wildcard_imports)]
use super::*;

/// `EXISTS` and scalar subqueries only need the first row: add `LIMIT 1`
/// unless the query already has a LIMIT or OFFSET of its own.
pub(in crate::exec) fn inject_first_row_limit(query: &mut Query) {
    let limit = Some(Expr::Literal(Literal::Integer(1)));
    match query {
        Query::Select(select) => {
            if select.limit.is_none() && select.offset.is_none() {
                select.limit = limit;
            }
        }
        Query::Compound(compound) => {
            if compound.limit.is_none() && compound.offset.is_none() {
                compound.limit = limit;
            }
        }
    }
}

/// Whether an outer `SELECT ... FROM c LIMIT n [OFFSET m]` is a plain scan
/// that cannot discard rows, so the recursion can stop early.
pub(in crate::exec) fn outer_cap_applies(select: &Select) -> bool {
    select.from.len() == 1
        && select.filter.is_none()
        && select.group_by.is_empty()
        && select.having.is_none()
        && select.order_by.is_empty()
        && !select.distinct
        && select.window_defs.is_empty()
        && !is_aggregate_query(select, &[])
        && !select
            .items
            .iter()
            .any(|item| matches!(item, SelectItem::Expr { expr, .. } if contains_window(expr)))
        && matches!(select.from[0].source, TableSource::RecursiveCte(_))
}

pub(in crate::exec) fn row_limits(
    pager: &mut Pager,
    select: &Select,
) -> Result<(Option<usize>, usize)> {
    let limit = match &select.limit {
        Some(expr) => limit_value(&eval_constant_query(pager, expr)?)?,
        None => None,
    };
    let offset = match &select.offset {
        Some(expr) => offset_value(&eval_constant_query(pager, expr)?)?,
        None => 0,
    };
    Ok((limit, offset))
}

pub(in crate::exec) fn eval_constant(expr: &Expr) -> Result<Value> {
    let context = RowContext::new(&[]);
    eval::eval(expr, &context)
}

/// Evaluates a constant expression that may contain an uncorrelated
/// subquery (LIMIT and OFFSET have no enclosing scope).
pub(in crate::exec) fn eval_constant_query(pager: &mut Pager, expr: &Expr) -> Result<Value> {
    let context = RowContext::new(&[]);
    let mut hooks = ExecutorHooks { pager };
    eval::eval_with(expr, &context, &mut hooks)
}

pub(in crate::exec) fn limit_value(value: &Value) -> Result<Option<usize>> {
    // SQLite's OP_MustBeInt: the value must be an integer number.
    match value.apply_affinity(Affinity::Numeric) {
        Value::Integer(value) if value >= 0 => Ok(usize::try_from(value).ok()),
        Value::Integer(_) => Ok(None),
        _ => Err(Error::Message("datatype mismatch".to_owned())),
    }
}

pub(in crate::exec) fn offset_value(value: &Value) -> Result<usize> {
    match value.apply_affinity(Affinity::Numeric) {
        Value::Integer(value) if value > 0 => Ok(usize::try_from(value).unwrap_or(usize::MAX)),
        Value::Integer(_) => Ok(0),
        _ => Err(Error::Message("datatype mismatch".to_owned())),
    }
}
