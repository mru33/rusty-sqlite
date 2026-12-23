#[allow(clippy::wildcard_imports)]
use super::*;
use crate::sql::ast::NullsOrder;

/// One ORDER BY key: the resolved expression, its direction and an explicit
/// NULLS FIRST/LAST.
pub(in crate::exec) type OrderTermKey = (Expr, bool, Option<NullsOrder>);

pub(in crate::exec) fn compare_order_keys(
    left: &[SortKey],
    right: &[SortKey],
    terms: &[OrderTermKey],
) -> Ordering {
    for (index, (_, descending, nulls)) in terms.iter().enumerate() {
        let (left_value, collation) = &left[index];
        let right_value = &right[index].0;
        if let Some(nulls) = nulls {
            let left_null = left_value.is_null();
            let right_null = right_value.is_null();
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
        let ordering = left_value.sort_cmp_with(right_value, *collation);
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

pub(in crate::exec) fn sort_rows_by_keys(rows: &mut [KeyedRow], terms: &[OrderTermKey]) {
    rows.sort_by(|(left, _), (right, _)| compare_order_keys(left, right, terms));
}

/// A row scope holding table metadata but no values.
pub(in crate::exec) fn metadata_scope(tables: &[SourceTable]) -> Vec<TableRow<'_>> {
    tables
        .iter()
        .map(|table| TableRow {
            name: &table.name,
            columns: &table.columns,
            values: &[],
            collations: &table.collations,
            affinities: &table.affinities,
            rowid: None,
            hidden: &table.hidden,
            merged: Vec::new(),
        })
        .collect()
}

/// Resolves an ORDER BY term, expanding ordinals that point into a
/// wildcard to a column reference.
pub(in crate::exec) fn resolve_order_term(
    expr: &Expr,
    select: &Select,
    source: &Source,
) -> Result<Expr> {
    if let Expr::Literal(Literal::Integer(ordinal)) = expr
        && let Ok(index) = usize::try_from(*ordinal)
    {
        let mut position = 0usize;
        for item in &select.items {
            match item {
                SelectItem::Wildcard(_) => {
                    let width = visible_column_count(&source.tables);
                    if index > position && index <= position + width {
                        let target = index - 1 - position;
                        return order_column_expr(&source.tables, target);
                    }
                    position += width;
                }
                SelectItem::Expr { expr, .. } => {
                    if index == position + 1 {
                        return Ok(expr.clone());
                    }
                    position += 1;
                }
            }
        }
        return Err(Error::Constraint(format!(
            "ORDER BY term out of range: {index}"
        )));
    }
    resolve_order_expr(expr, select)
}

/// Expression reading the `target`-th column visible to `*`. Merged columns
/// are read through their merge so the ordinal sees the merged value.
pub(in crate::exec) fn order_column_expr(
    tables: &[SourceTable],
    mut target: usize,
) -> Result<Expr> {
    for table in tables {
        for index in 0..table.columns.len() {
            if !table.is_visible(index) {
                continue;
            }
            if target == 0 {
                return match table.merged.get(index).and_then(Option::as_ref) {
                    Some(merge) => Ok(merge_to_expr(tables, merge)),
                    None => Ok(Expr::Column {
                        table: Some(table.name.clone()),
                        name: table.columns[index].clone(),
                    }),
                };
            }
            target -= 1;
        }
    }
    Err(Error::Constraint("ORDER BY term out of range".to_owned()))
}

/// Turns a merge back into an expression that computes the same value.
pub(in crate::exec) fn merge_to_expr(tables: &[SourceTable], merge: &MergeExpr) -> Expr {
    match merge {
        MergeExpr::Column(global) => {
            let (table, column) = locate_column(tables, *global);
            Expr::Column {
                table: Some(tables[table].name.clone()),
                name: tables[table].columns[column].clone(),
            }
        }
        MergeExpr::Coalesce(left, right) => Expr::Function {
            name: "coalesce".to_owned(),
            args: vec![merge_to_expr(tables, left), merge_to_expr(tables, right)],
            distinct: false,
            order_by: Vec::new(),
        },
    }
}

/// Resolves ORDER BY aliases and ordinals to the underlying expressions.
pub(in crate::exec) fn resolve_order_expr(expr: &Expr, select: &Select) -> Result<Expr> {
    if let Expr::Column { table: None, name } = expr {
        for item in &select.items {
            if let SelectItem::Expr {
                expr,
                alias: Some(alias),
            } = item
                && alias.eq_ignore_ascii_case(name)
            {
                return Ok(expr.clone());
            }
        }
    }
    if let Expr::Literal(Literal::Integer(ordinal)) = expr
        && let Ok(index) = usize::try_from(*ordinal)
        && (1..=select.items.len()).contains(&index)
    {
        return match &select.items[index - 1] {
            SelectItem::Expr { expr, .. } => Ok(expr.clone()),
            SelectItem::Wildcard(_) => Err(Error::Unsupported("ORDER BY on a wildcard column")),
        };
    }
    Ok(expr.clone())
}

pub(in crate::exec) fn dedupe(rows: Vec<KeyedRow>) -> Vec<KeyedRow> {
    let mut out: Vec<KeyedRow> = Vec::new();
    'row: for entry in rows {
        for existing in &out {
            if existing.1.len() == entry.1.len()
                && existing
                    .1
                    .iter()
                    .zip(&entry.1)
                    .all(|(a, b)| a.sort_cmp(b) == Ordering::Equal)
            {
                continue 'row;
            }
        }
        out.push(entry);
    }
    out
}
