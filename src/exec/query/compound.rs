#[allow(clippy::wildcard_imports)]
use super::*;
use crate::sql::ast::NullsOrder;

/// Combines the declared type of a compound result column across two SELECTs.
///
/// SQLite keeps the leftmost type when every branch has the same affinity
/// family (all TEXT or all numeric); a mix, or a branch without a type beside
/// a typed one, yields BLOB; all untyped branches stay empty.
fn combine_compound_type(left: &ColumnMeta, right: &ColumnMeta) -> String {
    if left.type_name.is_empty() && right.type_name.is_empty() {
        return String::new();
    }
    let left_affinity = left.affinity.unwrap_or_default();
    let right_affinity = right.affinity.unwrap_or_default();
    if left.type_name.is_empty() {
        return match right_affinity {
            Affinity::Integer => "INT".to_owned(),
            Affinity::Real => "REAL".to_owned(),
            Affinity::Numeric => "NUM".to_owned(),
            Affinity::Text | Affinity::Blob => "BLOB".to_owned(),
        };
    }
    if right.type_name.is_empty() {
        return if left_affinity == Affinity::Text {
            "BLOB".to_owned()
        } else {
            left.type_name.clone()
        };
    }
    if left_affinity == Affinity::Blob || right_affinity == Affinity::Blob {
        return "BLOB".to_owned();
    }
    let left_text = left_affinity == Affinity::Text;
    let right_text = right_affinity == Affinity::Text;
    if left_text != right_text {
        return "BLOB".to_owned();
    }
    left.type_name.clone()
}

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
    Ok(execute_compound_output(pager, compound, outer)?.0)
}

/// Runs a compound SELECT, also returning the metadata of its result columns
/// (taken from the leftmost SELECT, as SQLite does).
#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn execute_compound_output(
    pager: &mut Pager,
    compound: &Compound,
    outer: Option<&RowContext<'_>>,
) -> Result<(QueryResult, Vec<ColumnMeta>)> {
    let mut compound = compound.clone();
    normalize_compound(pager, &mut compound)?;
    let compound = &compound;

    if compound.parts.is_empty() {
        return Err(Error::Message("compound query has no SELECT terms".to_owned()));
    }

    // SQLite rejects HAVING without GROUP BY in compound SELECTs.
    for part in &compound.parts {
        if part.having.is_some() && part.group_by.is_empty() {
            return Err(Error::Constraint("HAVING clause on a non-aggregate query".to_string()));
        }
    }

    let first = execute_select_scalar(pager, &compound.parts[0], outer)?;
    let mut result = first.result;
    let mut column_metas = first.columns;
    let mut encoding = pager.header().text_encoding;
    for (op, part) in compound.ops.iter().zip(&compound.parts[1..]) {
        let next_output = execute_select_scalar(pager, part, outer)?;
        for (meta, other) in column_metas.iter_mut().zip(&next_output.columns) {
            meta.type_name = combine_compound_type(meta, other);
            if meta.collation.is_none() {
                meta.collation = other.collation;
            }
        }
        encoding = pager.header().text_encoding;
        let next = next_output.result;
        let collations: Vec<Collation> = column_metas
            .iter()
            .map(|meta| meta.collation.unwrap_or_default())
            .collect();
        if next.columns.len() != result.columns.len() {
            return Err(Error::Constraint(format!(
                "SELECTs to the left and right of {} do not have the same number of result columns",
                compound_op_name(*op)
            )));
        }
        result.rows = match op {
            CompoundOp::UnionAll => result.rows.into_iter().chain(next.rows).collect(),
            CompoundOp::Union => {
                let mut rows = union_values(result.rows, next.rows, &collations, encoding);
                sort_values(&mut rows, &collations, encoding);
                rows
            }
            CompoundOp::Intersect => {
                let right = dedupe_values(next.rows, &collations, encoding);
                let mut rows: Vec<Vec<Value>> = dedupe_values(result.rows, &collations, encoding)
                    .into_iter()
                    .filter(|row| {
                        right
                            .iter()
                            .any(|other| values_equal_with(other, row, &collations, encoding))
                    })
                    .collect();
                sort_values(&mut rows, &collations, encoding);
                rows
            }
            CompoundOp::Except => {
                let right = dedupe_values(next.rows, &collations, encoding);
                let mut rows: Vec<Vec<Value>> = dedupe_values(result.rows, &collations, encoding)
                    .into_iter()
                    .filter(|row| {
                        !right
                            .iter()
                            .any(|other| values_equal_with(other, row, &collations, encoding))
                    })
                    .collect();
                sort_values(&mut rows, &collations, encoding);
                rows
            }
        };
    }

    let collations: Vec<Collation> = column_metas
        .iter()
        .map(|meta| meta.collation.unwrap_or_default())
        .collect();
    if !compound.order_by.is_empty() {
        let mut terms = Vec::with_capacity(compound.order_by.len());
        for (term_no, term) in compound.order_by.iter().enumerate() {
            let index = order_column_index_nth(&term.expr, &result.columns, term_no + 1)?;
            let collation = eval::explicit_collation(&term.expr)
                .or_else(|| collations.get(index).copied())
                .unwrap_or_default();
            terms.push((index, term.descending, term.nulls, collation));
        }
        result.rows.sort_by(|left, right| {
            for (index, descending, nulls, collation) in &terms {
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
                let ordering =
                    left[*index].sort_cmp_with_encoding(&right[*index], *collation, encoding);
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
    Ok((result, column_metas))
}

/// Sorts compound result rows by every column's collation.
pub(in crate::exec) fn sort_values(
    rows: &mut [Vec<Value>],
    collations: &[Collation],
    encoding: TextEncoding,
) {
    rows.sort_by(|left, right| compare_values_with(left, right, collations, encoding));
}

/// SQLite's UNION: each side keeps its first row per group of equal rows,
/// and the right side replaces the left side's representative. This is what
/// a merge of the two sorted runs produces when ties prefer the right run.
pub(in crate::exec) fn union_values(
    left: Vec<Vec<Value>>,
    right: Vec<Vec<Value>>,
    collations: &[Collation],
    encoding: TextEncoding,
) -> Vec<Vec<Value>> {
    let mut rows = dedupe_values(left, collations, encoding);
    let mut buckets: std::collections::HashMap<u64, Vec<usize>> = std::collections::HashMap::new();
    for (index, row) in rows.iter().enumerate() {
        let hash = hash_values_with(row, collations);
        buckets.entry(hash).or_default().push(index);
    }
    for row in dedupe_values(right, collations, encoding) {
        let hash = hash_values_with(&row, collations);
        let mut found = None;
        if let Some(indices) = buckets.get(&hash) {
            for &index in indices {
                if rows_equal(&rows[index], &row, collations, encoding) {
                    found = Some(index);
                    break;
                }
            }
        }
        if let Some(index) = found { rows[index] = row } else {
            let index = rows.len();
            rows.push(row);
            buckets.entry(hash).or_default().push(index);
        }
    }
    rows
}

pub(in crate::exec) fn compound_op_name(op: CompoundOp) -> &'static str {
    match op {
        CompoundOp::Union => "UNION",
        CompoundOp::UnionAll => "UNION ALL",
        CompoundOp::Intersect => "INTERSECT",
        CompoundOp::Except => "EXCEPT",
    }
}

fn ordinal_label(n: usize) -> String {
    let suffix = match n % 100 {
        11..=13 => "th",
        _ => match n % 10 {
            1 => "st",
            2 => "nd",
            3 => "rd",
            _ => "th",
        },
    };
    format!("{n}{suffix}")
}

fn integer_ordinal(expr: &Expr) -> Option<i64> {
    match expr {
        Expr::Literal(Literal::Integer(n)) => Some(*n),
        Expr::Unary {
            op: crate::sql::ast::UnaryOp::Plus,
            expr,
        } => integer_ordinal(expr),
        Expr::Unary {
            op: crate::sql::ast::UnaryOp::Minus,
            expr,
        } => integer_ordinal(expr).and_then(i64::checked_neg),
        _ => None,
    }
}

pub(in crate::exec) fn order_column_index(expr: &Expr, columns: &[String]) -> Result<usize> {
    order_column_index_nth(expr, columns, 1)
}

pub(in crate::exec) fn order_column_index_nth(
    expr: &Expr,
    columns: &[String],
    term_no: usize,
) -> Result<usize> {
    let mut expr = expr;
    while let Expr::Collate { expr: inner, .. } = expr {
        expr = inner;
    }
    if let Expr::Column { table: None, name } = expr
        && let Some(index) = columns
            .iter()
            .position(|column| column.eq_ignore_ascii_case(name))
    {
        return Ok(index);
    }
    if let Some(ordinal) = integer_ordinal(expr) {
        let index = usize::try_from(ordinal).ok();
        if let Some(index) = index
            && (1..=columns.len()).contains(&index)
        {
            return Ok(index - 1);
        }
        return Err(Error::Syntax {
            message: format!(
                "{} ORDER BY term out of range - should be between 1 and {}",
                ordinal_label(term_no),
                columns.len()
            ),
            offset: 0,
        });
    }
    Err(Error::Syntax {
        message: format!(
            "{} ORDER BY term does not match any column in the result set",
            ordinal_label(term_no)
        ),
        offset: 0,
    })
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

pub(in crate::exec) fn rows_equal(
    left: &[Value],
    right: &[Value],
    collations: &[Collation],
    encoding: TextEncoding,
) -> bool {
    values_equal_with(left, right, collations, encoding)
}

pub(in crate::exec) fn dedupe_values(
    rows: Vec<Vec<Value>>,
    collations: &[Collation],
    encoding: TextEncoding,
) -> Vec<Vec<Value>> {
    let mut out: Vec<Vec<Value>> = Vec::with_capacity(rows.len());
    let mut buckets: std::collections::HashMap<u64, Vec<usize>> = std::collections::HashMap::new();
    'row: for row in rows {
        let hash = hash_values_with(&row, collations);
        if let Some(indices) = buckets.get(&hash) {
            for &index in indices {
                if rows_equal(&out[index], &row, collations, encoding) {
                    continue 'row;
                }
            }
        }
        let index = out.len();
        out.push(row);
        buckets.entry(hash).or_default().push(index);
    }
    out
}
