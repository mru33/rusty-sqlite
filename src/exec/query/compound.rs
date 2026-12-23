#[allow(clippy::wildcard_imports)]
use super::*;
use crate::sql::ast::NullsOrder;

pub(in crate::exec) fn execute_compound(
    pager: &mut Pager,
    compound: &Compound,
) -> Result<QueryResult> {
    execute_compound_with_outer(pager, compound, None)
}

pub(in crate::exec) fn execute_compound_with_outer(
    pager: &mut Pager,
    compound: &Compound,
    outer: Option<&RowContext<'_>>,
) -> Result<QueryResult> {
    let mut compound = compound.clone();
    normalize_compound(pager, &mut compound)?;
    let compound = &compound;

    let mut result = execute_select_with_outer(pager, &compound.parts[0], outer)?;
    for (op, part) in compound.ops.iter().zip(&compound.parts[1..]) {
        let next = execute_select_with_outer(pager, part, outer)?;
        if next.columns.len() != result.columns.len() {
            return Err(Error::Constraint(format!(
                "SELECTs to the left and right of {} do not have the same number of result columns",
                compound_op_name(*op)
            )));
        }
        result.rows = match op {
            CompoundOp::UnionAll => result.rows.into_iter().chain(next.rows).collect(),
            CompoundOp::Union => dedupe_values(result.rows.into_iter().chain(next.rows).collect()),
            CompoundOp::Intersect => {
                let right = dedupe_values(next.rows);
                dedupe_values(result.rows)
                    .into_iter()
                    .filter(|row| right.iter().any(|other| rows_equal(other, row)))
                    .collect()
            }
            CompoundOp::Except => {
                let right = dedupe_values(next.rows);
                dedupe_values(result.rows)
                    .into_iter()
                    .filter(|row| !right.iter().any(|other| rows_equal(other, row)))
                    .collect()
            }
        };
    }

    if !compound.order_by.is_empty() {
        let mut terms = Vec::with_capacity(compound.order_by.len());
        for term in &compound.order_by {
            terms.push((
                order_column_index(&term.expr, &result.columns)?,
                term.descending,
                term.nulls,
            ));
        }
        result.rows.sort_by(|left, right| {
            for (index, descending, nulls) in &terms {
                if let Some(nulls) = nulls {
                    let left_null = left[*index].is_null();
                    let right_null = right[*index].is_null();
                    if left_null != right_null {
                        let ordering = if left_null {
                            Ordering::Less
                        } else {
                            Ordering::Greater
                        };
                        return if *nulls == NullsOrder::First {
                            ordering
                        } else {
                            ordering.reverse()
                        };
                    }
                }
                let ordering = left[*index].sort_cmp(&right[*index]);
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
        });
    }

    let (limit, offset) = compound_limits(pager, compound)?;
    result.rows = result
        .rows
        .into_iter()
        .skip(offset)
        .take(limit.unwrap_or(usize::MAX))
        .collect();
    Ok(result)
}

pub(in crate::exec) fn compound_op_name(op: CompoundOp) -> &'static str {
    match op {
        CompoundOp::Union => "UNION",
        CompoundOp::UnionAll => "UNION ALL",
        CompoundOp::Intersect => "INTERSECT",
        CompoundOp::Except => "EXCEPT",
    }
}

pub(in crate::exec) fn order_column_index(expr: &Expr, columns: &[String]) -> Result<usize> {
    if let Expr::Column { table: None, name } = expr
        && let Some(index) = columns
            .iter()
            .position(|column| column.eq_ignore_ascii_case(name))
    {
        return Ok(index);
    }
    if let Expr::Literal(Literal::Integer(ordinal)) = expr
        && let Ok(index) = usize::try_from(*ordinal)
        && (1..=columns.len()).contains(&index)
    {
        return Ok(index - 1);
    }
    Err(Error::Unsupported(
        "ORDER BY expression in a compound select",
    ))
}

pub(in crate::exec) fn compound_limits(
    pager: &mut Pager,
    compound: &Compound,
) -> Result<(Option<usize>, usize)> {
    let limit = match &compound.limit {
        Some(expr) => limit_value(&eval_constant_query(pager, expr)?)?,
        None => None,
    };
    let offset = match &compound.offset {
        Some(expr) => offset_value(&eval_constant_query(pager, expr)?)?,
        None => 0,
    };
    Ok((limit, offset))
}

pub(in crate::exec) fn rows_equal(left: &[Value], right: &[Value]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(a, b)| a.sort_cmp(b) == Ordering::Equal)
}

pub(in crate::exec) fn dedupe_values(rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    let mut out: Vec<Vec<Value>> = Vec::new();
    'row: for row in rows {
        for existing in &out {
            if rows_equal(existing, &row) {
                continue 'row;
            }
        }
        out.push(row);
    }
    out
}
