#[allow(clippy::wildcard_imports)]
use super::*;
use crate::sql::ast::NullsOrder;

/// One ORDER BY key: the resolved expression, its direction and an explicit
/// NULLS FIRST/LAST.
pub(in crate::exec) type OrderTermKey = (Expr, bool, Option<NullsOrder>);

/// Row-window pagination applied after sorting.
#[derive(Clone, Copy)]
pub(in crate::exec) struct Pagination {
    pub offset: usize,
    pub limit: usize,
}

/// Comparison settings for one direct column ORDER BY key.
#[derive(Clone, Copy)]
pub(in crate::exec) struct ColumnOrdering {
    pub collation: Collation,
    pub encoding: TextEncoding,
    pub descending: bool,
    pub nulls: Option<NullsOrder>,
}

fn compare_order_values(
    left: &Value,
    right: &Value,
    collation: Collation,
    encoding: TextEncoding,
    descending: bool,
    nulls: Option<NullsOrder>,
) -> Ordering {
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

/// Compares two direct ORDER BY values, fast-pathing the common storage
/// classes before falling back to the general comparison.
fn compare_direct_order_values(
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
    compare_order_values(left, right, collation, encoding, descending, nulls)
}

pub(in crate::exec) fn compare_order_keys(
    left: &[SortKey],
    right: &[SortKey],
    terms: &[OrderTermKey],
) -> Ordering {
    for (index, (_, descending, nulls)) in terms.iter().enumerate() {
        let (left_value, collation, encoding) = &left[index];
        let right_value = &right[index].0;
        let ordering = compare_direct_order_values(
            left_value,
            right_value,
            *collation,
            *encoding,
            *descending,
            *nulls,
        );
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
                                collation: collation.name().into_owned(),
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

fn is_rowid_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("rowid")
        || name.eq_ignore_ascii_case("_rowid_")
        || name.eq_ignore_ascii_case("oid")
}

#[derive(Clone, Copy)]
pub(in crate::exec) enum DirectOrderKey {
    /// Flat column in the flattened source row.
    Column {
        table: usize,
        col: usize,
        offset: usize,
        merged: bool,
    },
    /// Rowid of a source table.
    Rowid { table: usize },
}

fn table_offset(tables: &[SourceTable], table: usize) -> usize {
    tables
        .iter()
        .take(table)
        .map(|table| table.columns.len())
        .sum()
}

fn strip_value_wrappers(mut expr: &Expr) -> &Expr {
    loop {
        match expr {
            Expr::Collate { expr: inner, .. } | Expr::Parenthesized(inner) => {
                expr = inner.as_ref();
            }
            _ => return expr,
        }
    }
}

/// Resolves a simple ORDER BY column reference to a direct row read.
///
/// Returns `None` for expressions that are not plain column references, or
/// when resolution is ambiguous / would require outer-scope fallback.
pub(in crate::exec) fn resolve_direct_order_key(
    expr: &Expr,
    tables: &[SourceTable],
) -> Option<DirectOrderKey> {
    let Expr::Column { table, name } = strip_value_wrappers(expr) else {
        return None;
    };
    if let Some(qualifier) = table {
        let mut found: Option<DirectOrderKey> = None;
        for (ti, t) in tables.iter().enumerate() {
            if !t.name.eq_ignore_ascii_case(qualifier) {
                continue;
            }
            let candidate =
                if let Some(ci) = t.columns.iter().position(|c| c.eq_ignore_ascii_case(name)) {
                    Some(DirectOrderKey::Column {
                        table: ti,
                        col: ci,
                        offset: table_offset(tables, ti),
                        merged: false, // qualified lookup uses raw column value
                    })
                } else if is_rowid_name(name) && t.has_rowid {
                    Some(DirectOrderKey::Rowid { table: ti })
                } else {
                    None
                };
            if let Some(candidate) = candidate {
                if found.is_some() {
                    return None;
                }
                found = Some(candidate);
            }
        }
        return found;
    }

    let mut found: Option<DirectOrderKey> = None;
    for (ti, t) in tables.iter().enumerate() {
        if let Some(ci) = t.columns.iter().enumerate().position(|(ci, c)| {
            !t.hidden.get(ci).copied().unwrap_or(false) && c.eq_ignore_ascii_case(name)
        }) {
            if found.is_some() {
                return None;
            }
            let merged = t.merged.get(ci).and_then(Option::as_ref).is_some();
            found = Some(DirectOrderKey::Column {
                table: ti,
                col: ci,
                offset: table_offset(tables, ti),
                merged,
            });
        }
    }
    // Unqualified pseudo-rowid lookups fall back to expression evaluation: its
    // resolution differs for NULL-extended outer-join rows and outer scopes.
    found
}

static NULL_VALUE: Value = Value::Null;

enum DirectKeyValue<'a> {
    Borrowed(&'a Value),
    Owned(Value),
}

impl DirectKeyValue<'_> {
    fn value(&self) -> &Value {
        match self {
            Self::Borrowed(value) => value,
            Self::Owned(value) => value,
        }
    }
}

fn direct_key_value<'a>(
    key: DirectOrderKey,
    tables: &[SourceTable],
    row: &'a SourceRow,
) -> DirectKeyValue<'a> {
    match key {
        DirectOrderKey::Column {
            table,
            col,
            offset,
            merged,
        } => {
            if merged
                && let Some(merge) = tables
                    .get(table)
                    .and_then(|table| table.merged.get(col))
                    .and_then(Option::as_ref)
            {
                return DirectKeyValue::Owned(merge.eval(&row.values));
            }
            row.values.get(offset + col).map_or(DirectKeyValue::Owned(Value::Null), DirectKeyValue::Borrowed)
        }
        DirectOrderKey::Rowid { table } => DirectKeyValue::Owned(
            row.rowids
                .get(table)
                .copied()
                .flatten()
                .map_or(Value::Null, Value::Integer),
        ),
    }
}

/// Selects the row indices at sorted positions `offset..offset + limit` using
/// `cmp`, which must define a total order over `0..len`.
fn select_indices_by<F>(len: usize, offset: usize, limit: usize, cmp: &mut F) -> Vec<usize>
where
    F: FnMut(usize, usize) -> Ordering,
{
    if limit == 0 || offset >= len {
        return Vec::new();
    }
    let end = offset.saturating_add(limit).min(len);
    let take = end - offset;
    if offset == 0 {
        if take.saturating_mul(4) < len {
            return top_n_indices(0..len, take, cmp);
        }
        let mut indices: Vec<usize> = (0..len).collect();
        indices.select_nth_unstable_by(take - 1, |&left, &right| cmp(left, right));
        indices.truncate(take);
        indices.sort_unstable_by(|&left, &right| cmp(left, right));
        return indices;
    }
    // Partition once at the first wanted position, then only rank the right
    // side enough to fill the rest of the window.
    let mut indices: Vec<usize> = (0..len).collect();
    indices.select_nth_unstable_by(offset, |&left, &right| cmp(left, right));
    if end == len {
        indices[offset..].sort_unstable_by(|&left, &right| cmp(left, right));
        return indices[offset..].to_vec();
    }
    let pivot = indices[offset];
    if take == 1 {
        return vec![pivot];
    }
    let need = take - 1;
    let right = &mut indices[offset + 1..];
    let rest = if need.saturating_mul(4) < right.len() {
        top_n_indices(right.iter().copied(), need, cmp)
    } else {
        right.select_nth_unstable_by(need - 1, |&left, &right| cmp(left, right));
        let mut picked = right[..need].to_vec();
        picked.sort_unstable_by(|&left, &right| cmp(left, right));
        picked
    };
    let mut out = Vec::with_capacity(take);
    out.push(pivot);
    out.extend(rest);
    out
}

fn top_n_indices<I, F>(iter: I, keep: usize, cmp: &mut F) -> Vec<usize>
where
    I: IntoIterator<Item = usize>,
    F: FnMut(usize, usize) -> Ordering,
{
    if keep == 0 {
        return Vec::new();
    }
    let mut heap: Vec<usize> = Vec::with_capacity(keep);
    for index in iter {
        if heap.len() < keep {
            heap.push(index);
            let last = heap.len() - 1;
            heap_sift_up_indices(&mut heap, last, cmp);
        } else if cmp(index, heap[0]) == Ordering::Less {
            heap[0] = index;
            heap_sift_down_indices(&mut heap, 0, cmp);
        }
    }
    heap.sort_unstable_by(|&left, &right| cmp(left, right));
    heap
}

fn heap_sift_up_indices<F>(heap: &mut [usize], mut index: usize, cmp: &mut F)
where
    F: FnMut(usize, usize) -> Ordering,
{
    while index > 0 {
        let parent = (index - 1) / 2;
        if cmp(heap[index], heap[parent]) == Ordering::Greater {
            heap.swap(index, parent);
            index = parent;
        } else {
            break;
        }
    }
}

fn heap_sift_down_indices<F>(heap: &mut [usize], mut index: usize, cmp: &mut F)
where
    F: FnMut(usize, usize) -> Ordering,
{
    loop {
        let left = index * 2 + 1;
        if left >= heap.len() {
            break;
        }
        let mut largest = left;
        let right = left + 1;
        if right < heap.len() && cmp(heap[right], heap[left]) == Ordering::Greater {
            largest = right;
        }
        if cmp(heap[largest], heap[index]) == Ordering::Greater {
            heap.swap(largest, index);
            index = largest;
        } else {
            break;
        }
    }
}

/// Selects the sorted window for a single unmerged direct column.
///
/// Integer columns are gathered into a compact buffer so the repeated random
/// accesses during selection avoid chasing per-row values. Other values are
/// compared in place to avoid materializing a per-row key array.
fn select_direct_column_indices(
    source: &Source,
    eval_rows: &[EvalRow],
    column_offset: usize,
    order: ColumnOrdering,
    page: Pagination,
) -> Vec<usize> {
    let ColumnOrdering {
        collation,
        encoding,
        descending,
        nulls,
    } = order;
    let Pagination { offset, limit } = page;
    let len = eval_rows.len();
    let value_at = |index: usize| -> &Value {
        let row = &source.rows[eval_rows[index]
            .row
            .expect("plain rows have a source row")];
        row.values.get(column_offset).unwrap_or(&NULL_VALUE)
    };
    if matches!(value_at(0), Value::Integer(_)) {
        let mut keys = Vec::with_capacity(len);
        for index in 0..len {
            if let Value::Integer(value) = value_at(index) {
                keys.push(*value);
            } else {
                break;
            }
        }
        if keys.len() == len {
            let mut cmp = |left: usize, right: usize| -> Ordering {
                if left == right {
                    return Ordering::Equal;
                }
                let ordering = keys[left].cmp(&keys[right]);
                let ordering = if descending {
                    ordering.reverse()
                } else {
                    ordering
                };
                if ordering == Ordering::Equal {
                    left.cmp(&right)
                } else {
                    ordering
                }
            };
            return select_indices_by(len, offset, limit, &mut cmp);
        }
    }
    let mut cmp = |left: usize, right: usize| -> Ordering {
        if left == right {
            return Ordering::Equal;
        }
        let ordering = compare_direct_order_values(
            value_at(left),
            value_at(right),
            collation,
            encoding,
            descending,
            nulls,
        );
        if ordering == Ordering::Equal {
            left.cmp(&right)
        } else {
            ordering
        }
    };
    select_indices_by(len, offset, limit, &mut cmp)
}

pub(in crate::exec) fn select_direct_order_indices(
    source: &Source,
    eval_rows: &[EvalRow],
    direct: &[DirectOrderKey],
    terms: &[OrderTermKey],
    collations: &[Collation],
    encoding: TextEncoding,
    page: Pagination,
) -> Vec<usize> {
    let Pagination { offset, limit } = page;
    if limit == 0 || offset >= eval_rows.len() {
        return Vec::new();
    }
    if direct.len() == 1
        && terms.len() == 1
        && let DirectOrderKey::Column {
            col,
            offset: key_offset,
            merged: false,
            ..
        } = direct[0]
    {
        let (_, descending, nulls) = &terms[0];
        return select_direct_column_indices(
            source,
            eval_rows,
            key_offset + col,
            ColumnOrdering {
                collation: collations[0],
                encoding,
                descending: *descending,
                nulls: *nulls,
            },
            Pagination { offset, limit },
        );
    }
    let mut cmp = |left_index: usize, right_index: usize| -> Ordering {
        if left_index == right_index {
            return Ordering::Equal;
        }
        let left_row = &source.rows[eval_rows[left_index]
            .row
            .expect("plain rows have a source row")];
        let right_row = &source.rows[eval_rows[right_index]
            .row
            .expect("plain rows have a source row")];
        for (index, (_, descending, nulls)) in terms.iter().enumerate() {
            let key = direct[index];
            let left_key = direct_key_value(key, &source.tables, left_row);
            let right_key = direct_key_value(key, &source.tables, right_row);
            let ordering = compare_direct_order_values(
                left_key.value(),
                right_key.value(),
                collations[index],
                encoding,
                *descending,
                *nulls,
            );
            if ordering != Ordering::Equal {
                return ordering;
            }
        }
        left_index.cmp(&right_index)
    };
    select_indices_by(eval_rows.len(), offset, limit, &mut cmp)
}

pub(in crate::exec) fn select_keyed_indices(
    keyed: &[(Vec<SortKey>, usize)],
    terms: &[OrderTermKey],
    offset: usize,
    limit: usize,
) -> Vec<usize> {
    let mut cmp = |left: usize, right: usize| match compare_order_keys(
        &keyed[left].0,
        &keyed[right].0,
        terms,
    ) {
        Ordering::Equal => keyed[left].1.cmp(&keyed[right].1),
        other => other,
    };
    select_indices_by(keyed.len(), offset, limit, &mut cmp)
}
