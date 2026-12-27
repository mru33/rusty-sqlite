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
        let (left_value, collation, encoding) = &left[index];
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
        let ordering = left_value.sort_cmp_with_encoding(right_value, *collation, *encoding);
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
            has_rowid: table.has_rowid,
            merged: table
                .merged
                .iter()
                .map(|merge| {
                    merge.as_ref().map(|merge| eval::MergedValue {
                        value: Value::Null,
                        collation: merge.collation(),
                        affinity: merge.affinity(),
                    })
                })
                .collect(),
            aux: table.aux.as_deref(),
        })
        .collect()
}

/// Splits an explicit trailing `COLLATE name` off an ORDER BY term.
fn split_collate(expr: &Expr) -> (Option<&str>, &Expr) {
    match expr {
        Expr::Collate { expr, collation } => (Some(collation.as_str()), expr),
        other => (None, other),
    }
}

/// Puts an explicit `COLLATE name` back onto a resolved ORDER BY term.
fn with_collate(expr: Expr, collation: Option<&str>) -> Expr {
    match collation {
        Some(collation) => Expr::Collate {
            expr: Box::new(expr),
            collation: collation.to_owned(),
        },
        None => expr,
    }
}

/// The integer value of an ORDER BY / GROUP BY ordinal literal.
///
/// SQLite treats a signed integer literal as a result-column ordinal. The
/// parser may represent `-1` as a unary minus over `1`, so both forms count.
fn ordinal_literal(expr: &Expr) -> Option<i64> {
    match expr {
        Expr::Literal(Literal::Integer(value)) => Some(*value),
        Expr::Unary {
            op: crate::sql::ast::UnaryOp::Minus,
            expr,
        } => match expr.as_ref() {
            Expr::Literal(Literal::Integer(value)) => Some(value.wrapping_neg()),
            _ => None,
        },
        Expr::Unary {
            op: crate::sql::ast::UnaryOp::Plus,
            expr,
        } => match expr.as_ref() {
            Expr::Literal(Literal::Integer(value)) => Some(*value),
            _ => None,
        },
        _ => None,
    }
}

/// Resolves an ORDER BY term, expanding ordinals that point into a
/// wildcard to a column reference.
pub(in crate::exec) fn resolve_order_term(
    expr: &Expr,
    select: &Select,
    source: &Source,
) -> Result<Expr> {
    let (collation, inner) = split_collate(expr);
    if let Some(ordinal) = ordinal_literal(inner) {
        if let Ok(index) = usize::try_from(ordinal) {
            let mut position = 0usize;
            for item in &select.items {
                match item {
                    SelectItem::Wildcard(qualifier) => {
                        let width = wildcard_columns(&source.tables, qualifier.as_deref())?.len();
                        if index > position && index <= position + width {
                            return order_column_expr(&source.tables, index - 1 - position)
                                .map(|expr| with_collate(expr, collation));
                        }
                        position += width;
                    }
                    SelectItem::Expr { expr, .. } => {
                        if index == position + 1 {
                            return Ok(with_collate(expr.clone(), collation));
                        }
                        position += 1;
                    }
                }
            }
        }
        return Err(Error::Constraint(format!(
            "ORDER BY term out of range: {ordinal}"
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
                    Some(merge) => {
                        // The merged expression (a COALESCE) carries no
                        // collation of its own: restore the merged column's.
                        let expr = merge_to_expr(tables, merge);
                        let collation = merge.collation().unwrap_or_default();
                        Ok(if collation == Collation::Binary {
                            expr
                        } else {
                            Expr::Collate {
                                expr: Box::new(expr),
                                collation: collation.name().to_owned(),
                            }
                        })
                    }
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
        MergeExpr::Column { index: global, .. } => {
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
    let (collation, inner) = split_collate(expr);
    if let Expr::Column { table: None, name } = inner {
        for item in &select.items {
            if let SelectItem::Expr {
                expr,
                alias: Some(alias),
            } = item
                && alias.eq_ignore_ascii_case(name)
            {
                return Ok(with_collate(expr.clone(), collation));
            }
        }
    }
    if let Some(ordinal) = ordinal_literal(inner) {
        if let Ok(index) = usize::try_from(ordinal)
            && (1..=select.items.len()).contains(&index)
        {
            return match &select.items[index - 1] {
                SelectItem::Expr { expr, .. } => Ok(with_collate(expr.clone(), collation)),
                SelectItem::Wildcard(_) => Err(Error::Unsupported("ORDER BY on a wildcard column")),
            };
        }
        return Err(Error::Constraint(format!(
            "ORDER BY term out of range: {ordinal}"
        )));
    }
    Ok(expr.clone())
}

/// Removes duplicate result rows, comparing each column with its collation
/// and keeping the first row of every equal run.
pub(in crate::exec) fn dedupe(
    rows: Vec<KeyedRow>,
    collations: &[Collation],
    encoding: TextEncoding,
) -> Vec<KeyedRow> {
    let mut out: Vec<KeyedRow> = Vec::with_capacity(rows.len());
    let mut buckets: std::collections::HashMap<u64, Vec<usize>> = std::collections::HashMap::new();
    'row: for entry in rows {
        let hash = hash_values_with(&entry.1, collations);
        if let Some(indices) = buckets.get(&hash) {
            for &index in indices {
                if values_equal_with(&out[index].1, &entry.1, collations, encoding) {
                    continue 'row;
                }
            }
        }
        let index = out.len();
        out.push(entry);
        buckets.entry(hash).or_default().push(index);
    }
    out
}

/// Keeps the `keep` rows that sort first by `terms`, preserving scan order
/// for tied keys. This avoids sorting the full row set for ORDER BY ... LIMIT.
pub(in crate::exec) fn top_n_rows(
    rows: Vec<KeyedRow>,
    terms: &[OrderTermKey],
    keep: usize,
) -> Vec<KeyedRow> {
    if keep == 0 || rows.is_empty() {
        return Vec::new();
    }
    if rows.len() <= keep {
        let mut rows = rows;
        sort_rows_by_keys(&mut rows, terms);
        return rows;
    }
    // A bounded heap only pays off when the kept prefix is much smaller than
    // the full row set. For a large OFFSET (keep close to n), fall back to a
    // single sort+truncate.
    if keep > rows.len() / 2 {
        let mut rows = rows;
        sort_rows_by_keys(&mut rows, terms);
        rows.truncate(keep);
        return rows;
    }
    // Max-heap on (order key, scan sequence): root is the worst kept row.
    let mut heap: Vec<(Vec<SortKey>, u32, Vec<Value>)> = Vec::with_capacity(keep);
    for (seq, (keys, row)) in rows.into_iter().enumerate() {
        let seq = seq as u32;
        if heap.len() < keep {
            heap.push((keys, seq, row));
            let idx = heap.len() - 1;
            heap_sift_up(&mut heap, idx, terms);
        } else if heap_cmp(&keys, seq, &heap[0].0, heap[0].1, terms) == Ordering::Less {
            heap[0] = (keys, seq, row);
            heap_sift_down(&mut heap, 0, terms);
        }
        // Equal or worse: keep the existing row (stable tie = earlier scan).
    }
    heap.sort_by(|a, b| heap_cmp(&a.0, a.1, &b.0, b.1, terms));
    heap.into_iter().map(|(k, _, v)| (k, v)).collect()
}

fn heap_cmp(
    keys_a: &[SortKey],
    seq_a: u32,
    keys_b: &[SortKey],
    seq_b: u32,
    terms: &[OrderTermKey],
) -> Ordering {
    match compare_order_keys(keys_a, keys_b, terms) {
        Ordering::Equal => seq_a.cmp(&seq_b),
        other => other,
    }
}

fn heap_sift_up(
    heap: &mut [(Vec<SortKey>, u32, Vec<Value>)],
    mut idx: usize,
    terms: &[OrderTermKey],
) {
    while idx > 0 {
        let parent = (idx - 1) / 2;
        if heap_cmp(
            &heap[idx].0,
            heap[idx].1,
            &heap[parent].0,
            heap[parent].1,
            terms,
        ) == Ordering::Greater
        {
            heap.swap(idx, parent);
            idx = parent;
        } else {
            break;
        }
    }
}

fn heap_sift_down(
    heap: &mut [(Vec<SortKey>, u32, Vec<Value>)],
    mut idx: usize,
    terms: &[OrderTermKey],
) {
    loop {
        let left = idx * 2 + 1;
        if left >= heap.len() {
            break;
        }
        let mut largest = left;
        let right = left + 1;
        if right < heap.len()
            && heap_cmp(
                &heap[right].0,
                heap[right].1,
                &heap[left].0,
                heap[left].1,
                terms,
            ) == Ordering::Greater
        {
            largest = right;
        }
        if heap_cmp(
            &heap[largest].0,
            heap[largest].1,
            &heap[idx].0,
            heap[idx].1,
            terms,
        ) == Ordering::Greater
        {
            heap.swap(idx, largest);
            idx = largest;
        } else {
            break;
        }
    }
}
