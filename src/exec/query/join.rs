#[allow(clippy::wildcard_imports)]
use super::*;
use std::collections::HashMap;

pub(in crate::exec) fn lookup_kind(info: &TableInfo, column_index: usize) -> Option<Lookup> {
    if info.alias_indices.contains(&column_index) {
        return Some(Lookup::Rowid);
    }
    let mut best: Option<(&IndexInfo, i64)> = None;
    for index in info
        .indexes
        .iter()
        .filter(|index| index.column_indices.first() == Some(&column_index))
    {
        let rows = index_name(info, index)
            .and_then(|name| info.stats.index_prefix_rows(name, 1))
            .unwrap_or(i64::MAX);
        // Ties go to the index created last, like the equality planner.
        if best.is_none_or(|(_, best_rows)| rows <= best_rows) {
            best = Some((index, rows));
        }
    }
    best.map(|(index, _)| Lookup::Index(index.clone()))
}

/// Every `left_expr = right.column` conjunct of an ON clause.
pub(in crate::exec) fn join_equalities<'a>(
    on: Option<&'a Expr>,
    info: &TableInfo,
) -> Vec<(&'a Expr, usize)> {
    let Some(on) = on else {
        return Vec::new();
    };
    let mut equalities = Vec::new();
    for conjunct in split_conjuncts(on) {
        let Expr::Binary {
            left,
            op: BinaryOp::Eq,
            right,
        } = conjunct
        else {
            continue;
        };
        if let Expr::Column { table, name } = &**left
            && let Some(index) = resolve_right_column(info, table.as_deref(), name)
        {
            equalities.push((&**right, index));
            continue;
        }
        if let Expr::Column { table, name } = &**right
            && let Some(index) = resolve_right_column(info, table.as_deref(), name)
        {
            equalities.push((&**left, index));
        }
    }
    equalities
}

pub(in crate::exec) fn resolve_right_column(
    info: &TableInfo,
    table: Option<&str>,
    name: &str,
) -> Option<usize> {
    if let Some(qualifier) = table
        && !qualifier.eq_ignore_ascii_case(&info.name)
    {
        return None;
    }
    info.columns
        .iter()
        .position(|column| column.eq_ignore_ascii_case(name))
}

/// Joins one table by probing an index for each left row.
///
/// Rowid lookups are handled by `join_with_rowid_lookup`; this function only
/// accepts [`Lookup::Index`].
///
/// The probe key is converted the way the join's equality would convert its
/// left operand, so the index sees the same value the comparison would use.
pub(in crate::exec) fn join_with_lookup(
    pager: &mut Pager,
    mut left: Source,
    info: &TableInfo,
    lookup: &Lookup,
    left_exprs: &[Expr],
    is_left_join: bool,
    outer: Option<&RowContext<'_>>,
) -> Result<Source> {
    let Lookup::Index(index) = lookup else {
        return Err(Error::InvalidDatabase("join lookup requires an index"));
    };
    let right_width = info.columns.len();
    let right_affinities: Vec<Option<Affinity>> = (0..left_exprs.len())
        .map(|position| {
            index
                .column_indices
                .get(position)
                .and_then(|&column| info.affinities.get(column))
                .copied()
        })
        .collect();
    let left_conversions: Vec<Option<Affinity>> = left_exprs
        .iter()
        .zip(&right_affinities)
        .map(|(expr, right)| eval::affinity_pair(expression_affinity(expr, &left.tables), *right).0)
        .collect();
    let mut rows = Vec::with_capacity(left.rows.len());
    let mut keys = Vec::with_capacity(left_exprs.len());

    for left_row in &left.rows {
        let scope = row_scope(&left.tables, left_row);
        let context = RowContext::nested(&scope, outer);
        let mut hooks = ExecutorHooks { pager: &mut *pager };
        keys.clear();
        let mut has_null = false;
        for (expr, conversion) in left_exprs.iter().zip(&left_conversions) {
            let key = eval::eval_with(expr, &context, &mut hooks)?;
            // A NULL (or NaN) key never compares equal, even to an index entry
            // that also holds NULL.
            if key.is_null() || key.is_nan() {
                has_null = true;
                break;
            }
            keys.push(eval::apply_optional_affinity(key, *conversion));
        }

        let matches = if has_null {
            Vec::new()
        } else {
            index_lookup(pager, index, &keys, info.root)?
        };

        if matches.is_empty() {
            if is_left_join {
                let mut values = Vec::with_capacity(left_row.values.len() + right_width);
                values.extend(left_row.values.iter().cloned());
                values.extend(std::iter::repeat_n(Value::Null, right_width));
                let mut rowids = Vec::with_capacity(left_row.rowids.len() + 1);
                rowids.extend_from_slice(&left_row.rowids);
                rowids.push(None);
                rows.push(SourceRow { values, rowids });
            }
            continue;
        }

        for (rowid, right_fields) in matches {
            let mut right_values = match info.def.as_ref() {
                Some(def) => decode_row(def, &right_fields, Some(rowid))?,
                None => right_fields,
            };
            right_values.resize(right_width, Value::Null);
            for &index in &info.alias_indices {
                let Some(slot) = right_values.get_mut(index) else {
                    return Err(Error::InvalidDatabase("rowid alias index out of range"));
                };
                *slot = Value::Integer(rowid);
            }
            let mut values = Vec::with_capacity(left_row.values.len() + right_values.len());
            values.extend(left_row.values.iter().cloned());
            values.extend(right_values);
            let mut rowids = Vec::with_capacity(left_row.rowids.len() + 1);
            rowids.extend_from_slice(&left_row.rowids);
            rowids.push(Some(rowid));
            rows.push(SourceRow { values, rowids });
        }
    }

    left.tables.push(
        SourceTable::new(
            info.name.clone(),
            info.columns.clone(),
            info.collations.clone(),
            info.affinities.clone(),
        )
        .with_types(info.types.clone())
        .with_rowid(!info.without_rowid),
    );
    left.rows = rows;
    Ok(left)
}

/// Splits a WHERE clause into AND-ed conjuncts.
pub(in crate::exec) fn split_conjuncts(expr: &Expr) -> Vec<&Expr> {
    match expr {
        Expr::Binary {
            left,
            op: BinaryOp::And,
            right,
        } => {
            let mut conjuncts = split_conjuncts(left);
            conjuncts.extend(split_conjuncts(right));
            conjuncts
        }
        _ => vec![expr],
    }
}

/// Whether an expression refers only to `table` (qualified references).
pub(in crate::exec) fn only_references(expr: &Expr, table: &str) -> bool {
    match expr {
        Expr::Column {
            table: Some(qualifier),
            ..
        } => qualifier.eq_ignore_ascii_case(table),
        Expr::Literal(_) | Expr::TriggerValue { .. } | Expr::Parameter(_) => true,
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => only_references(expr, table),
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            base.as_deref()
                .is_none_or(|base| only_references(base, table))
                && whens.iter().all(|(when, then)| {
                    only_references(when, table) && only_references(then, table)
                })
                && else_expr
                    .as_deref()
                    .is_none_or(|expr| only_references(expr, table))
        }
        Expr::Binary { left, right, .. } => {
            only_references(left, table) && only_references(right, table)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            only_references(expr, table)
                && only_references(low, table)
                && only_references(high, table)
        }
        Expr::InList { expr, list, .. } => {
            only_references(expr, table) && list.iter().all(|item| only_references(item, table))
        }
        Expr::Function { args, .. } => args.iter().all(|arg| only_references(arg, table)),
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            only_references(expr, table)
                && only_references(pattern, table)
                && escape
                    .as_deref()
                    .is_none_or(|escape| only_references(escape, table))
        }
        Expr::Raise { message, .. } => message
            .as_deref()
            .is_none_or(|message| only_references(message, table)),
        Expr::Filter { function, filter } => {
            only_references(function, table) && only_references(filter, table)
        }
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            only_references(expr, table)
                && function_args
                    .iter()
                    .flatten()
                    .all(|arg| only_references(arg, table))
        }
        Expr::Column { table: None, .. }
        | Expr::Row(_)
        | Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::Window { .. }
        | Expr::InSubquery { .. } => false,
    }
}

/// The (table, local column) holding a global column index.
pub(in crate::exec) fn locate_column(tables: &[SourceTable], mut global: usize) -> (usize, usize) {
    for (index, table) in tables.iter().enumerate() {
        if global < table.columns.len() {
            return (index, global);
        }
        global -= table.columns.len();
    }
    (tables.len().saturating_sub(1), 0)
}

/// The value an expression sees for a global column: the merged value when
/// the column was merged by a previous `USING`/`NATURAL` join.
pub(in crate::exec) fn visible_value(
    tables: &[SourceTable],
    values: &[Value],
    global: usize,
) -> Value {
    let (table, column) = locate_column(tables, global);
    match tables
        .get(table)
        .and_then(|table| table.merged.get(column))
        .and_then(Option::as_ref)
    {
        Some(merge) => merge.eval(values),
        None => values.get(global).cloned().unwrap_or(Value::Null),
    }
}

/// First visible column named `name`, as a global index.
pub(in crate::exec) fn visible_column(tables: &[SourceTable], name: &str) -> Option<usize> {
    let mut offset = 0;
    for table in tables {
        for (index, column) in table.columns.iter().enumerate() {
            if table.is_visible(index) && column.eq_ignore_ascii_case(name) {
                return Some(offset + index);
            }
        }
        offset += table.columns.len();
    }
    None
}

/// Number of visible columns named `name` across all source tables.
pub(in crate::exec) fn visible_columns_named(tables: &[SourceTable], name: &str) -> usize {
    tables
        .iter()
        .map(|table| {
            table
                .columns
                .iter()
                .enumerate()
                .filter(|(index, column)| {
                    table.is_visible(*index) && column.eq_ignore_ascii_case(name)
                })
                .count()
        })
        .sum()
}

/// Builds the `USING` column pairs for a join, verifying both sides.
///
/// A `RIGHT` or `FULL` join reads its `USING` columns from the right side, so
/// a name that matches more than one visible column on the left is ambiguous.
/// Inner and left joins keep SQLite's lenient behaviour and use the first one.
pub(in crate::exec) fn using_pairs(
    table_ref: &TableRef,
    left_tables: &[SourceTable],
    right_table: &SourceTable,
    right_offset: usize,
) -> Result<Vec<UsingPair>> {
    using_pairs_multi(
        table_ref,
        left_tables,
        std::slice::from_ref(right_table),
        right_offset,
    )
}

/// Builds the `USING` column pairs for a join whose right side may be a
/// composite source (a parenthesized/nested join), verifying both sides.
pub(in crate::exec) fn using_pairs_multi(
    table_ref: &TableRef,
    left_tables: &[SourceTable],
    right_tables: &[SourceTable],
    right_offset: usize,
) -> Result<Vec<UsingPair>> {
    let mut pairs = Vec::new();
    let check_ambiguous = matches!(table_ref.join, JoinKind::Right | JoinKind::Full);
    let mut push = |left: usize, right: usize| -> Result<()> {
        let (table, column) = locate_column(left_tables, left);
        // A `USING` comparison uses the left column's declared rules, even
        // when that column's visible value was merged from a previous RIGHT
        // join (whose output has its own collation).
        let source = left_tables
            .get(table)
            .ok_or(Error::InvalidDatabase("join column table index out of range"))?;
        let collation = source.collations.get(column).copied().unwrap_or_default();
        pairs.push(UsingPair {
            left,
            right,
            collation,
        });
        Ok(())
    };

    match (&table_ref.constraint, table_ref.natural) {
        (_, true) => {
            let right_width: usize = right_tables.iter().map(|table| table.columns.len()).sum();
            let mut used_right = vec![false; right_width];
            let mut offset = 0;
            for table in left_tables {
                for (index, column) in table.columns.iter().enumerate() {
                    if !table.is_visible(index) {
                        continue;
                    }
                    let mut right_col = 0usize;
                    let mut found = None;
                    'right_tables: for right_table in right_tables {
                        for (r_idx, other) in right_table.columns.iter().enumerate() {
                            if !used_right[right_col + r_idx]
                                && right_table.is_visible(r_idx)
                                && other.eq_ignore_ascii_case(column)
                            {
                                found = Some(right_col + r_idx);
                                break 'right_tables;
                            }
                        }
                        right_col += right_table.columns.len();
                    }
                    if let Some(right) = found {
                        if check_ambiguous && visible_columns_named(left_tables, column) > 1 {
                            return Err(Error::Message(format!(
                                "ambiguous reference to {column} in USING()"
                            )));
                        }
                        used_right[right] = true;
                        push(offset + index, right_offset + right)?;
                    }
                }
                offset += table.columns.len();
            }
        }
        (JoinConstraint::Using(names), false) => {
            for name in names {
                let left = visible_column(left_tables, name).ok_or_else(|| {
                    Error::Message(format!(
                        "cannot join using column {name} - column not present in both tables"
                    ))
                })?;
                let mut right_col = 0usize;
                let mut found = None;
                'right_tables: for right_table in right_tables {
                    for (r_idx, column) in right_table.columns.iter().enumerate() {
                        if right_table.is_visible(r_idx) && column.eq_ignore_ascii_case(name) {
                            found = Some(right_col + r_idx);
                            break 'right_tables;
                        }
                    }
                    right_col += right_table.columns.len();
                }
                let right = found.ok_or_else(|| {
                    Error::Message(format!(
                        "cannot join using column {name} - column not present in both tables"
                    ))
                })?;
                if check_ambiguous && visible_columns_named(left_tables, name) > 1 {
                    return Err(Error::Message(format!(
                        "ambiguous reference to {name} in USING()"
                    )));
                }
                push(left, right_offset + right)?;
            }
        }
        (JoinConstraint::None | JoinConstraint::On(_), false) => {}
    }
    Ok(pairs)
}

/// Updates the merged/hidden metadata after a `USING`/`NATURAL` join.
pub(in crate::exec) fn apply_merges(
    tables: &mut [SourceTable],
    pairs: &[UsingPair],
    kind: JoinKind,
) {
    for pair in pairs {
        let (left_table, left_column) = locate_column(tables, pair.left);
        let (right_table, right_column) = locate_column(tables, pair.right);
        if right_table >= tables.len() || left_table >= tables.len() {
            continue;
        }
        if right_column >= tables[right_table].hidden.len()
            || left_column >= tables[left_table].merged.len()
        {
            continue;
        }
        tables[right_table].hidden[right_column] = true;
        let existing = tables[left_table].merged[left_column].clone();
        let left_collation = tables[left_table].collations.get(left_column).copied();
        let left_affinity = tables[left_table].affinities.get(left_column).copied();
        let right_collation = tables[right_table].collations.get(right_column).copied();
        let right_affinity = tables[right_table].affinities.get(right_column).copied();
        let right_merge = MergeExpr::Column {
            index: pair.right,
            collation: right_collation,
            affinity: right_affinity,
        };
        let merged = match kind {
            // The merged value comes from the right column, so its
            // comparison rules do too. The left column itself keeps its own
            // metadata: `ln.k` still uses NOCASE while the merged `k` uses
            // the right column's rules.
            JoinKind::Right => Some(right_merge),
            JoinKind::Full => Some(MergeExpr::Coalesce(
                Box::new(existing.unwrap_or(MergeExpr::Column {
                    index: pair.left,
                    collation: left_collation,
                    affinity: left_affinity,
                })),
                Box::new(right_merge),
            )),
            JoinKind::Plain | JoinKind::Inner | JoinKind::Left | JoinKind::Cross => existing,
        };
        tables[left_table].merged[left_column] = merged;
    }
}

/// Whether a candidate row satisfies the join's `USING` pairs.
///
/// The equality between the two columns applies affinity exactly like an
/// explicit `left = right` comparison: numeric affinity wins over a text or
/// blob operand, and a text column converts a no-affinity operand to text.
pub(in crate::exec) fn pairs_match(
    pairs: &[UsingPair],
    tables: &[SourceTable],
    values: &[Value],
) -> bool {
    pairs.iter().all(|pair| {
        let (left_table, left_column) = locate_column(tables, pair.left);
        let (right_table, right_column) = locate_column(tables, pair.right);
        let Some(left_source) = tables.get(left_table) else {
            return false;
        };
        let Some(right_source) = tables.get(right_table) else {
            return false;
        };
        // Like the collation, `USING` affinity comes from the left column
        // itself rather than from a value merged into it. Both operands also
        // keep their own affinity: a value merged in from a RIGHT join may
        // not conform to the left column's declared affinity yet.
        let declared_left = left_source.affinities.get(left_column).copied();
        let declared_right = right_source.affinities.get(right_column).copied();
        let (left_cross, right_cross) = eval::affinity_pair(declared_left, declared_right);
        let left = eval::apply_optional_affinity(
            visible_value(tables, values, pair.left),
            left_cross.or(declared_left),
        );
        let right = eval::apply_optional_affinity(
            values.get(pair.right).cloned().unwrap_or(Value::Null),
            right_cross.or(declared_right),
        );
        left.compare_with(&right, pair.collation) == Some(Ordering::Equal)
    })
}

/// The `ON` expression of a join, preferring the mirrored field so trigger
/// substitution stays effective.
pub(in crate::exec) fn join_on(table_ref: &TableRef) -> Option<&Expr> {
    table_ref.on.as_ref().or_else(|| table_ref.join_on())
}

/// The expressions a join can probe an index with, in index-prefix order,
/// plus the chosen lookup.
///
/// Candidates are `ON left = right.col` equalities and a single BINARY,
/// unmerged `USING` column. Probing evaluates the expressions against the rows
/// collected so far, so it is only offered when that means the same as
/// evaluating after the join: each expression must not reference the table
/// being joined, and the comparison must not convert the right-hand column
/// (its stored value is what the index is probed with).
pub(in crate::exec) fn probe_for_join(
    table_ref: &TableRef,
    info: &TableInfo,
    tables: &[SourceTable],
    pairs: &[UsingPair],
    left_width: usize,
    filter: Option<&Expr>,
) -> Option<(Vec<Expr>, Lookup)> {
    // The probe replaces the whole ON clause, so only use it when every
    // conjunct is an equality the index can answer; otherwise the nested
    // loop must still evaluate the remaining conditions.
    let on = join_on(table_ref);
    let equalities = join_equalities(on, info);
    if equalities.len() != on.map_or(0, |on| split_conjuncts(on).len()) {
        return None;
    }
    // WHERE equalities that tie the right table to the tables already read
    // are probes too; the WHERE clause still runs afterwards.
    let mut raw = equalities;
    if let Some(filter) = filter {
        raw.extend(join_equalities(Some(filter), info));
    }
    let mut candidates: Vec<(Expr, usize)> = Vec::new();
    for (expr, column) in raw {
        if candidates.iter().any(|(_, existing)| *existing == column) {
            continue;
        }
        let (_, right_conversion) = eval::affinity_pair(
            expression_affinity(expr, tables),
            info.affinities.get(column).copied(),
        );
        if right_conversion.is_none() && resolves_outside_right(expr, tables, info) {
            candidates.push((expr.clone(), column));
        }
    }
    if candidates.is_empty()
        && let [pair] = pairs
    {
        let (table, column) = locate_column(tables, pair.left);
        let source = tables.get(table)?;
        let usable = source.is_visible(column)
            && matches!(source.merged.get(column), Some(None))
            && !source.name.is_empty()
            && pair.collation == Collation::Binary;
        let right = pair.right.checked_sub(left_width);
        if usable && let Some(right) = right {
            let (_, right_conversion) = eval::affinity_pair(
                source.affinities.get(column).copied(),
                info.affinities.get(right).copied(),
            );
            if right_conversion.is_none()
                && let Some(name) = source.columns.get(column).cloned()
            {
                candidates.push((
                    Expr::Column {
                        table: Some(source.name.clone()),
                        name,
                    },
                    right,
                ));
            }
        }
    }

    let mut best: Option<(Vec<Expr>, Lookup, usize, i64)> = None;
    for (_, column) in &candidates {
        let Some(lookup) = lookup_kind(info, *column) else {
            continue;
        };
        let Some(exprs) = align_join_probe(&candidates, &lookup, info, tables) else {
            continue;
        };
        let rows = match &lookup {
            Lookup::Rowid => 1,
            Lookup::Index(index) => index_name(info, index)
                .and_then(|name| info.stats.index_prefix_rows(name, exprs.len()))
                .unwrap_or(i64::MAX),
        };
        let score = (exprs.len(), -rows.min(i64::MAX - 1));
        let better = best.as_ref().is_none_or(|(_, _, best_len, best_rows)| {
            score.0 > *best_len || (score.0 == *best_len && rows <= *best_rows)
        });
        if better {
            best = Some((exprs, lookup, score.0, rows));
        }
    }
    best.map(|(exprs, lookup, _, _)| (exprs, lookup))
}

/// Orders and truncates candidate equalities to the leading prefix of the
/// chosen lookup, checking each term's collation.
fn align_join_probe(
    candidates: &[(Expr, usize)],
    lookup: &Lookup,
    info: &TableInfo,
    tables: &[SourceTable],
) -> Option<Vec<Expr>> {
    match lookup {
        Lookup::Rowid => {
            let (expr, _column) = candidates
                .iter()
                .find(|(_, column)| info.alias_indices.contains(column))?;
            Some(vec![expr.clone()])
        }
        Lookup::Index(index) => {
            let mut exprs = Vec::new();
            for (position, &column) in index.column_indices.iter().enumerate() {
                let Some((expr, _)) = candidates.iter().find(|(_, key)| *key == column) else {
                    break;
                };
                if index.key_info.field(position).collation
                    != join_probe_collation(expr, column, info, tables)
                {
                    break;
                }
                exprs.push(expr.clone());
            }
            if exprs.is_empty() { None } else { Some(exprs) }
        }
    }
}

/// Affinity of an expression given only the metadata of `tables`.
pub(in crate::exec) fn expression_affinity(
    expr: &Expr,
    tables: &[SourceTable],
) -> Option<Affinity> {
    let scope = metadata_scope(tables);
    eval::expression_affinity(expr, &RowContext::new(&scope))
}

/// Whether every column `expr` could refer to resolves without needing the
/// table being joined: left tables and outer scopes resolve the same way
/// before and after the join.
pub(in crate::exec) fn resolves_outside_right(
    expr: &Expr,
    tables: &[SourceTable],
    info: &TableInfo,
) -> bool {
    match expr {
        Expr::Column { table, name } => {
            if let Some(qualifier) = table {
                return !qualifier.eq_ignore_ascii_case(&info.name);
            }
            if eval::is_rowid_name(name) && !tables.is_empty() {
                return true;
            }
            let in_left = tables.iter().any(|source| {
                source.columns.iter().enumerate().any(|(index, column)| {
                    source.is_visible(index) && column.eq_ignore_ascii_case(name)
                })
            });
            in_left
                || !info
                    .columns
                    .iter()
                    .any(|column| column.eq_ignore_ascii_case(name))
        }
        Expr::Literal(_) | Expr::TriggerValue { .. } | Expr::Parameter(_) => true,
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => resolves_outside_right(expr, tables, info),
        Expr::Binary { left, right, .. } => {
            resolves_outside_right(left, tables, info)
                && resolves_outside_right(right, tables, info)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            resolves_outside_right(expr, tables, info)
                && resolves_outside_right(low, tables, info)
                && resolves_outside_right(high, tables, info)
        }
        Expr::InList { expr, list, .. } => {
            resolves_outside_right(expr, tables, info)
                && list
                    .iter()
                    .all(|item| resolves_outside_right(item, tables, info))
        }
        Expr::Function { args, .. } => args
            .iter()
            .all(|arg| resolves_outside_right(arg, tables, info)),
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            resolves_outside_right(expr, tables, info)
                && resolves_outside_right(pattern, tables, info)
                && escape
                    .as_deref()
                    .is_none_or(|escape| resolves_outside_right(escape, tables, info))
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            base.as_deref()
                .is_none_or(|base| resolves_outside_right(base, tables, info))
                && whens.iter().all(|(when, then)| {
                    resolves_outside_right(when, tables, info)
                        && resolves_outside_right(then, tables, info)
                })
                && else_expr
                    .as_deref()
                    .is_none_or(|expr| resolves_outside_right(expr, tables, info))
        }
        Expr::Raise { message, .. } => message
            .as_deref()
            .is_none_or(|message| resolves_outside_right(message, tables, info)),
        Expr::Filter { function, filter } => {
            resolves_outside_right(function, tables, info)
                && resolves_outside_right(filter, tables, info)
        }
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            resolves_outside_right(expr, tables, info)
                && function_args
                    .iter()
                    .flatten()
                    .all(|arg| resolves_outside_right(arg, tables, info))
        }
        // A subquery can reference the joined table through its own FROM or
        // enclosing scope, which the left-only evaluation would not see.
        Expr::Row(_)
        | Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::InSubquery { .. }
        | Expr::Window { .. } => false,
    }
}

/// Collation of the equality used to probe a join index.
pub(in crate::exec) fn join_probe_collation(
    left_expr: &Expr,
    column_index: usize,
    info: &TableInfo,
    tables: &[SourceTable],
) -> Collation {
    let right = Expr::Column {
        table: Some(info.name.clone()),
        name: info.columns.get(column_index).cloned().unwrap_or_default(),
    };
    explicit_collation(left_expr)
        .or_else(|| explicit_collation(&right))
        .or_else(|| table_column_collation(left_expr, tables))
        .or_else(|| info.collations.get(column_index).copied())
        .unwrap_or_default()
}

/// Canonical hash key for one equality operand.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum JoinKeyPart {
    Integer(i64),
    Real(u64),
    Text(String),
    NoCaseText(String, usize),
    RTrimText(String),
    Blob(Vec<u8>),
}

/// Which side of the join a column reference came from.
enum JoinColumnRef {
    Left { global: usize, visible: bool },
    Right { local: usize, visible: bool },
}

/// One equality term of a hash join.
struct HashJoinTerm {
    left_column: usize,
    left_visible: bool,
    right_column: usize,
    right_visible: bool,
    left_conversion: Option<Affinity>,
    right_conversion: Option<Affinity>,
    collation: Collation,
}

#[derive(Clone, Copy)]
enum JoinKeySide {
    Left,
    Right,
}

/// Whether a collation can be canonicalized into an equality-preserving key.
fn is_hashable_collation(collation: Collation) -> bool {
    matches!(
        collation,
        Collation::Binary | Collation::NoCase | Collation::RTrim
    )
}

/// Canonicalizes a value into a hashable, SQLite-equality-preserving key part.
///
/// Returns `None` for NULL and NaN, which never compare equal. Integral reals
/// within the integer range fold to the matching integer so `1 = 1.0` shares
/// a bucket.
#[allow(clippy::float_cmp)]
fn hash_join_key_part(value: &Value, collation: Collation) -> Option<JoinKeyPart> {
    match value {
        Value::Null => None,
        Value::Integer(integer) => Some(JoinKeyPart::Integer(*integer)),
        Value::Real(real) => {
            if real.is_nan() {
                return None;
            }
            if *real >= i64::MIN as f64 && *real < i64::MAX as f64 {
                let integer = *real as i64;
                if *real == integer as f64 {
                    return Some(JoinKeyPart::Integer(integer));
                }
            }
            Some(JoinKeyPart::Real(real.to_bits()))
        }
        Value::Text(text) => match collation {
            Collation::Binary => Some(JoinKeyPart::Text(text.clone())),
            Collation::NoCase => {
                let bytes = text.as_bytes();
                let end = bytes
                    .iter()
                    .position(|&byte| byte == 0)
                    .unwrap_or(bytes.len());
                let lowered = bytes[..end]
                    .iter()
                    .map(u8::to_ascii_lowercase)
                    .collect();
                let prefix = String::from_utf8(lowered).ok()?;
                Some(JoinKeyPart::NoCaseText(prefix, bytes.len()))
            }
            Collation::RTrim => Some(JoinKeyPart::RTrimText(
                text.trim_end_matches(' ').to_owned(),
            )),
            Collation::Decimal | Collation::Uint | Collation::Custom(_) => None,
        },
        Value::Blob(blob) => Some(JoinKeyPart::Blob(blob.clone())),
    }
}

/// Computes the hash key of one row on one side of the join.
fn row_hash_key(
    row: &SourceRow,
    terms: &[HashJoinTerm],
    side: JoinKeySide,
    tables: &[SourceTable],
) -> Option<Vec<JoinKeyPart>> {
    let mut key = Vec::with_capacity(terms.len());
    for term in terms {
        let (column, visible, conversion) = match side {
            JoinKeySide::Left => (term.left_column, term.left_visible, term.left_conversion),
            JoinKeySide::Right => (term.right_column, term.right_visible, term.right_conversion),
        };
        let value = if visible {
            visible_value_cow(tables, &row.values, column)
        } else {
            std::borrow::Cow::Borrowed(row.values.get(column).unwrap_or(&Value::Null))
        };
        match conversion {
            Some(conv) => {
                let value = eval::apply_optional_affinity(value.into_owned(), Some(conv));
                key.push(hash_join_key_part(&value, term.collation)?);
            }
            None => {
                key.push(hash_join_key_part(value.as_ref(), term.collation)?);
            }
        }
    }
    Some(key)
}

/// Like `visible_value` but avoids cloning when the column is not merged.
fn visible_value_cow<'a>(
    tables: &[SourceTable],
    values: &'a [Value],
    global: usize,
) -> std::borrow::Cow<'a, Value> {
    let (table, column) = locate_column(tables, global);
    match tables
        .get(table)
        .and_then(|table| table.merged.get(column))
        .and_then(Option::as_ref)
    {
        Some(merge) => std::borrow::Cow::Owned(merge.eval(values)),
        None => std::borrow::Cow::Borrowed(values.get(global).unwrap_or(&Value::Null)),
    }
}

fn single_integer_binary_term(terms: &[HashJoinTerm]) -> Option<&HashJoinTerm> {
    if let [term] = terms
        && term.collation == Collation::Binary
        && term.left_conversion.is_none()
        && term.right_conversion.is_none()
    {
        return Some(term);
    }
    None
}

/// Classifies a plain column expression as a left or right join column.
///
/// Anything else (expressions, rowid pseudo-columns, outer references, or
/// ambiguous unqualified names) returns `None` so the caller falls back to
/// the general nested-loop join.
fn classify_join_column(
    expr: &Expr,
    left_tables: &[SourceTable],
    right_table: &SourceTable,
) -> Option<JoinColumnRef> {
    let Expr::Column { table, name } = expr else {
        return None;
    };
    let mut matches = 0usize;
    let mut found = None;
    let mut offset = 0usize;
    if let Some(qualifier) = table {
        for source in left_tables {
            if source.name.eq_ignore_ascii_case(qualifier)
                && let Some(local) = source
                    .columns
                    .iter()
                    .position(|column| column.eq_ignore_ascii_case(name))
            {
                matches += 1;
                found = Some(JoinColumnRef::Left {
                    global: offset + local,
                    visible: false,
                });
            }
            offset += source.columns.len();
        }
        if right_table.name.eq_ignore_ascii_case(qualifier)
            && let Some(local) = right_table
                .columns
                .iter()
                .position(|column| column.eq_ignore_ascii_case(name))
        {
            matches += 1;
            found = Some(JoinColumnRef::Right {
                local,
                visible: false,
            });
        }
    } else {
        for source in left_tables {
            if let Some(local) = source
                .columns
                .iter()
                .enumerate()
                .find(|(index, column)| {
                    source.is_visible(*index) && column.eq_ignore_ascii_case(name)
                })
                .map(|(index, _)| index)
            {
                matches += 1;
                found = Some(JoinColumnRef::Left {
                    global: offset + local,
                    visible: true,
                });
            }
            offset += source.columns.len();
        }
        if let Some(local) = right_table
            .columns
            .iter()
            .enumerate()
            .find(|(index, column)| {
                right_table.is_visible(*index) && column.eq_ignore_ascii_case(name)
            })
            .map(|(index, _)| index)
        {
            matches += 1;
            found = Some(JoinColumnRef::Right {
                local,
                visible: true,
            });
        }
    }
    if matches == 1 { found } else { None }
}

/// Plans a hash join when the join condition is a conjunction of plain-column
/// equalities with hashable collations. Anything else falls back.
fn plan_hash_join(
    left_tables: &[SourceTable],
    right_tables: &[SourceTable],
    tables: &[SourceTable],
    on: Option<&Expr>,
    pairs: &[UsingPair],
    outer: Option<&RowContext<'_>>,
) -> Option<Vec<HashJoinTerm>> {
    let [right_table] = right_tables else {
        return None;
    };
    let left_width = column_count(left_tables);
    let scope = metadata_scope(tables);
    let context = RowContext::nested(&scope, outer);
    let mut terms = Vec::new();
    if let Some(on) = on {
        for conjunct in split_conjuncts(on) {
            let Expr::Binary {
                left,
                op: BinaryOp::Eq,
                right,
            } = conjunct
            else {
                return None;
            };
            let left_ref = classify_join_column(left, left_tables, right_table);
            let right_ref = classify_join_column(right, left_tables, right_table);
            let (left_column, left_visible, right_column, right_visible, operands_swapped) =
                match (left_ref, right_ref) {
                    (
                        Some(JoinColumnRef::Left {
                            global,
                            visible: left_visible,
                        }),
                        Some(JoinColumnRef::Right {
                            local,
                            visible: right_visible,
                        }),
                    ) => (global, left_visible, local, right_visible, false),
                    (
                        Some(JoinColumnRef::Right {
                            local,
                            visible: right_visible,
                        }),
                        Some(JoinColumnRef::Left {
                            global,
                            visible: left_visible,
                        }),
                    ) => (global, left_visible, local, right_visible, true),
                    _ => return None,
                };
            let left_affinity = eval::expression_affinity(left, &context);
            let right_affinity = eval::expression_affinity(right, &context);
            let (left_conversion, right_conversion) =
                eval::affinity_pair(left_affinity, right_affinity);
            // `affinity_pair` follows the written operand order; map its
            // conversions back to the left/right table sides.
            let (left_conversion, right_conversion) = if operands_swapped {
                (right_conversion, left_conversion)
            } else {
                (left_conversion, right_conversion)
            };
            let collation = eval::comparison_collation(left, right, &context);
            if !is_hashable_collation(collation) {
                return None;
            }
            terms.push(HashJoinTerm {
                left_column,
                left_visible,
                right_column,
                right_visible,
                left_conversion,
                right_conversion,
                collation,
            });
        }
    } else if !pairs.is_empty() {
        for pair in pairs {
            let (left_table, left_column) = locate_column(left_tables, pair.left);
            let right_local = pair.right.checked_sub(left_width)?;
            if right_local >= right_table.columns.len() {
                return None;
            }
            let left_source = left_tables.get(left_table)?;
            let declared_left = left_source.affinities.get(left_column).copied();
            let declared_right = right_table.affinities.get(right_local).copied();
            let (left_cross, right_cross) = eval::affinity_pair(declared_left, declared_right);
            if !is_hashable_collation(pair.collation) {
                return None;
            }
            terms.push(HashJoinTerm {
                left_column: pair.left,
                left_visible: true,
                right_column: right_local,
                right_visible: false,
                left_conversion: left_cross.or(declared_left),
                right_conversion: right_cross.or(declared_right),
                collation: pair.collation,
            });
        }
    } else {
        return None;
    }
    if terms.is_empty() { None } else { Some(terms) }
}

#[inline]
fn push_joined_row(
    rows: &mut Vec<SourceRow>,
    left_row: &SourceRow,
    right_row: &SourceRow,
) {
    let mut values = Vec::with_capacity(left_row.values.len() + right_row.values.len());
    values.extend(left_row.values.iter().cloned());
    values.extend(right_row.values.iter().cloned());
    let mut rowids = Vec::with_capacity(left_row.rowids.len() + right_row.rowids.len());
    rowids.extend_from_slice(&left_row.rowids);
    rowids.extend_from_slice(&right_row.rowids);
    rows.push(SourceRow { values, rowids });
}

#[inline]
fn push_left_unmatched(
    rows: &mut Vec<SourceRow>,
    left_row: &SourceRow,
    right_width: usize,
    right_table_count: usize,
) {
    let mut values = Vec::with_capacity(left_row.values.len() + right_width);
    values.extend(left_row.values.iter().cloned());
    values.extend(std::iter::repeat_n(Value::Null, right_width));
    let mut rowids = Vec::with_capacity(left_row.rowids.len() + right_table_count);
    rowids.extend_from_slice(&left_row.rowids);
    rowids.extend(std::iter::repeat_n(None, right_table_count));
    rows.push(SourceRow { values, rowids });
}

#[inline]
fn push_right_unmatched(
    rows: &mut Vec<SourceRow>,
    right_row: &SourceRow,
    left_width: usize,
    left_table_count: usize,
) {
    let mut values = Vec::with_capacity(left_width + right_row.values.len());
    values.extend(std::iter::repeat_n(Value::Null, left_width));
    values.extend(right_row.values.iter().cloned());
    let mut rowids = Vec::with_capacity(left_table_count + right_row.rowids.len());
    rowids.extend(std::iter::repeat_n(None, left_table_count));
    rowids.extend_from_slice(&right_row.rowids);
    rows.push(SourceRow { values, rowids });
}

/// Runs the hash join, preserving the nested-loop join's output row order.
#[allow(clippy::too_many_lines)]
fn run_hash_join(
    left_rows: &[SourceRow],
    left_tables: &[SourceTable],
    right_rows: &[SourceRow],
    right_tables: &[SourceTable],
    terms: &[HashJoinTerm],
    join: JoinKind,
) -> Vec<SourceRow> {
    let left_width = column_count(left_tables);
    let right_width = column_count(right_tables);
    let right_table_count = right_tables.len();
    let left_table_count = left_tables.len();
    let is_left = matches!(join, JoinKind::Left | JoinKind::Full);
    let is_right = matches!(join, JoinKind::Right | JoinKind::Full);

    // Fast path for the common case: single-column integer equality (e.g. rowid joins).
    if let Some(term) = single_integer_binary_term(terms) {
        let mut index: HashMap<i64, Vec<usize>> = HashMap::with_capacity(right_rows.len());
        let mut has_non_integer = false;
        for (right_index, right_row) in right_rows.iter().enumerate() {
            let value = if term.right_visible {
                visible_value_cow(right_tables, &right_row.values, term.right_column)
            } else {
                std::borrow::Cow::Borrowed(
                    right_row
                        .values
                        .get(term.right_column)
                        .unwrap_or(&Value::Null),
                )
            };
            match value.as_ref() {
                Value::Integer(i) => {
                    index.entry(*i).or_default().push(right_index);
                }
                Value::Null => {}
                _ => {
                    has_non_integer = true;
                    break;
                }
            }
        }
        if !has_non_integer {
            // Also ensure left side has no non-integer/non-null values that require generic comparison.
            let mut left_has_non_integer = false;
            // We'll detect during probing; but we must not miss real==int semantics.
            // If any left value is a non-integer (e.g. Real) we fall back to generic.
            for left_row in left_rows {
                let value = if term.left_visible {
                    visible_value_cow(left_tables, &left_row.values, term.left_column)
                } else {
                    std::borrow::Cow::Borrowed(
                        left_row
                            .values
                            .get(term.left_column)
                            .unwrap_or(&Value::Null),
                    )
                };
                match value.as_ref() {
                    Value::Integer(_) | Value::Null => {}
                    _ => {
                        left_has_non_integer = true;
                        break;
                    }
                }
            }
            if !left_has_non_integer {
                let mut rows = Vec::with_capacity(left_rows.len());
                let mut right_matched = vec![false; right_rows.len()];
                for left_row in left_rows {
                    let key = if term.left_visible {
                        visible_value_cow(left_tables, &left_row.values, term.left_column)
                    } else {
                        std::borrow::Cow::Borrowed(
                            left_row
                                .values
                                .get(term.left_column)
                                .unwrap_or(&Value::Null),
                        )
                    };
                    let candidate_indices = match key.as_ref() {
                        Value::Integer(i) => index.get(i).map_or(&[][..], Vec::as_slice),
                        _ => &[][..],
                    };
                    let mut matched = false;
                    for &right_index in candidate_indices {
                        push_joined_row(&mut rows, left_row, &right_rows[right_index]);
                        matched = true;
                        right_matched[right_index] = true;
                    }
                    if !matched && is_left {
                        push_left_unmatched(&mut rows, left_row, right_width, right_table_count);
                    }
                }
                if is_right {
                    for (right_index, right_row) in right_rows.iter().enumerate() {
                        if right_matched[right_index] {
                            continue;
                        }
                        push_right_unmatched(&mut rows, right_row, left_width, left_table_count);
                    }
                }
                return rows;
            }
        }
        // Fall through to generic path when non-integer values are present.
    }

    if terms.len() == 1 {
        let term = &terms[0];
        let mut index: HashMap<JoinKeyPart, Vec<usize>> = HashMap::with_capacity(right_rows.len());
        for (right_index, right_row) in right_rows.iter().enumerate() {
            let value = if term.right_visible {
                visible_value_cow(right_tables, &right_row.values, term.right_column)
            } else {
                std::borrow::Cow::Borrowed(
                    right_row
                        .values
                        .get(term.right_column)
                        .unwrap_or(&Value::Null),
                )
            };
            let key = match term.right_conversion {
                Some(conv) => {
                    let value = eval::apply_optional_affinity(value.into_owned(), Some(conv));
                    hash_join_key_part(&value, term.collation)
                }
                None => hash_join_key_part(value.as_ref(), term.collation),
            };
            if let Some(key) = key {
                index.entry(key).or_default().push(right_index);
            }
        }

        let mut rows = Vec::with_capacity(left_rows.len());
        let mut right_matched = vec![false; right_rows.len()];
        for left_row in left_rows {
            let value = if term.left_visible {
                visible_value_cow(left_tables, &left_row.values, term.left_column)
            } else {
                std::borrow::Cow::Borrowed(
                    left_row.values.get(term.left_column).unwrap_or(&Value::Null),
                )
            };
            let key = match term.left_conversion {
                Some(conv) => {
                    let value = eval::apply_optional_affinity(value.into_owned(), Some(conv));
                    hash_join_key_part(&value, term.collation)
                }
                None => hash_join_key_part(value.as_ref(), term.collation),
            };
            let candidate_indices = key
                .and_then(|key| index.get(&key))
                .map_or(&[][..], Vec::as_slice);
            let mut matched = false;
            for &right_index in candidate_indices {
                push_joined_row(&mut rows, left_row, &right_rows[right_index]);
                matched = true;
                right_matched[right_index] = true;
            }
            if !matched && is_left {
                push_left_unmatched(&mut rows, left_row, right_width, right_table_count);
            }
        }
        if is_right {
            for (right_index, right_row) in right_rows.iter().enumerate() {
                if right_matched[right_index] {
                    continue;
                }
                push_right_unmatched(&mut rows, right_row, left_width, left_table_count);
            }
        }
        return rows;
    }

    let mut index: HashMap<Vec<JoinKeyPart>, Vec<usize>> = HashMap::with_capacity(right_rows.len());
    for (right_index, right_row) in right_rows.iter().enumerate() {
        if let Some(key) = row_hash_key(right_row, terms, JoinKeySide::Right, right_tables) {
            index.entry(key).or_default().push(right_index);
        }
    }

    let mut rows = Vec::with_capacity(left_rows.len());
    let mut right_matched = vec![false; right_rows.len()];
    for left_row in left_rows {
        let candidate_indices = row_hash_key(left_row, terms, JoinKeySide::Left, left_tables)
            .and_then(|key| index.get(&key))
            .map_or(&[][..], Vec::as_slice);
        let mut matched = false;
        for &right_index in candidate_indices {
            push_joined_row(&mut rows, left_row, &right_rows[right_index]);
            matched = true;
            right_matched[right_index] = true;
        }
        if !matched && is_left {
            push_left_unmatched(&mut rows, left_row, right_width, right_table_count);
        }
    }
    if is_right {
        for (right_index, right_row) in right_rows.iter().enumerate() {
            if right_matched[right_index] {
                continue;
            }
            push_right_unmatched(&mut rows, right_row, left_width, left_table_count);
        }
    }
    rows
}

/// Nested-loop join of `right` into `left`.
pub(in crate::exec) fn join(
    mut left: Source,
    right: Source,
    table_ref: &TableRef,
    outer: Option<&RowContext<'_>>,
    pager: &mut Pager,
) -> Result<Source> {
    if right.tables.is_empty() {
        return Err(Error::InvalidDatabase("join without a table"));
    }
    let right_width: usize = right.tables.iter().map(|table| table.columns.len()).sum();
    let right_table_count = right.tables.len();
    let left_table_count = left.tables.len();
    let left_width = column_count(&left.tables);
    let pairs = using_pairs_multi(table_ref, &left.tables, &right.tables, left_width)?;
    let on = join_on(table_ref).cloned();

    let mut tables = left.tables;
    tables.extend(right.tables);

    let mut rows = Vec::new();
    if let Some(terms) = plan_hash_join(
        &tables[..left_table_count],
        &tables[left_table_count..],
        &tables,
        on.as_ref(),
        &pairs,
        outer,
    ) {
        rows = run_hash_join(
            &left.rows,
            &tables[..left_table_count],
            &right.rows,
            &tables[left_table_count..],
            &terms,
            table_ref.join,
        );
        apply_merges(&mut tables, &pairs, table_ref.join);
        left.tables = tables;
        left.rows = rows;
        return Ok(left);
    }

    let mut right_matched = vec![false; right.rows.len()];
    for left_row in &left.rows {
        let mut matched = false;
        for (right_index, right_row) in right.rows.iter().enumerate() {
            let mut values = Vec::with_capacity(left_row.values.len() + right_row.values.len());
            values.extend(left_row.values.iter().cloned());
            values.extend(right_row.values.iter().cloned());
            let mut rowids = Vec::with_capacity(left_row.rowids.len() + right_row.rowids.len());
            rowids.extend_from_slice(&left_row.rowids);
            rowids.extend_from_slice(&right_row.rowids);
            let candidate = SourceRow { values, rowids };

            let keep = if let Some(on) = &on {
                let scope = row_scope(&tables, &candidate);
                let context = RowContext::nested(&scope, outer);
                let mut hooks = ExecutorHooks { pager: &mut *pager };
                eval::is_truthy(&eval::eval_with(on, &context, &mut hooks)?)
            } else {
                pairs_match(&pairs, &tables, &candidate.values)
            };
            if !keep {
                continue;
            }
            matched = true;
            right_matched[right_index] = true;
            rows.push(candidate);
        }
        if !matched && matches!(table_ref.join, JoinKind::Left | JoinKind::Full) {
            let mut values = Vec::with_capacity(left_row.values.len() + right_width);
            values.extend(left_row.values.iter().cloned());
            values.extend(std::iter::repeat_n(Value::Null, right_width));
            let mut rowids = Vec::with_capacity(left_row.rowids.len() + right_table_count);
            rowids.extend_from_slice(&left_row.rowids);
            rowids.extend(std::iter::repeat_n(None, right_table_count));
            rows.push(SourceRow { values, rowids });
        }
    }
    if matches!(table_ref.join, JoinKind::Right | JoinKind::Full) {
        for (right_index, right_row) in right.rows.iter().enumerate() {
            if right_matched[right_index] {
                continue;
            }
            let mut values = Vec::with_capacity(left_width + right_row.values.len());
            values.extend(std::iter::repeat_n(Value::Null, left_width));
            values.extend(right_row.values.iter().cloned());
            let mut rowids = Vec::with_capacity(left_table_count + right_row.rowids.len());
            rowids.extend(std::iter::repeat_n(None, left_table_count));
            rowids.extend_from_slice(&right_row.rowids);
            rows.push(SourceRow { values, rowids });
        }
    }

    apply_merges(&mut tables, &pairs, table_ref.join);
    left.tables = tables;
    left.rows = rows;
    Ok(left)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(pager: &mut Pager, sql: &str) {
        crate::exec::executor::execute_all(pager, sql).unwrap();
    }

    fn query(pager: &mut Pager, sql: &str) -> String {
        crate::exec::executor::execute(pager, sql)
            .unwrap()
            .rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(Value::to_cli_string)
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn check_queries(pager: &mut Pager, queries: &[(&str, &str)]) {
        for (sql, expected) in queries {
            assert_eq!(&query(pager, sql), expected, "query: {sql}");
        }
    }

    #[test]
    fn hash_join_key_preserves_equality() {
        assert_eq!(hash_join_key_part(&Value::Null, Collation::Binary), None);
        assert_eq!(
            hash_join_key_part(&Value::Real(f64::NAN), Collation::Binary),
            None
        );
        assert_eq!(
            hash_join_key_part(&Value::Integer(1), Collation::Binary),
            hash_join_key_part(&Value::Real(1.0), Collation::Binary)
        );
        assert_eq!(
            hash_join_key_part(&Value::Integer(0), Collation::Binary),
            hash_join_key_part(&Value::Real(-0.0), Collation::Binary)
        );
        assert_eq!(
            hash_join_key_part(&Value::Integer(i64::MIN), Collation::Binary),
            hash_join_key_part(&Value::Real(i64::MIN as f64), Collation::Binary)
        );
        assert_ne!(
            hash_join_key_part(&Value::Integer(1), Collation::Binary),
            hash_join_key_part(&Value::Text("1".to_owned()), Collation::Binary)
        );
        assert_eq!(
            hash_join_key_part(&Value::Text("Abc".to_owned()), Collation::NoCase),
            hash_join_key_part(&Value::Text("aBC".to_owned()), Collation::NoCase)
        );
        // SQLite's NOCASE comparison stops at a NUL in the left operand but
        // still requires equal lengths, so bytes after it do not distinguish.
        assert_eq!(
            hash_join_key_part(&Value::Text("a\0b".to_owned()), Collation::NoCase),
            hash_join_key_part(&Value::Text("A\0c".to_owned()), Collation::NoCase)
        );
        assert_ne!(
            hash_join_key_part(&Value::Text("a\0b".to_owned()), Collation::NoCase),
            hash_join_key_part(&Value::Text("A\0bc".to_owned()), Collation::NoCase)
        );
        assert_eq!(
            hash_join_key_part(&Value::Text("a ".to_owned()), Collation::RTrim),
            hash_join_key_part(&Value::Text("a".to_owned()), Collation::RTrim)
        );
        assert_eq!(
            hash_join_key_part(&Value::Text("1".to_owned()), Collation::Decimal),
            None
        );
    }

    #[test]
    fn hash_join_end_to_end_kinds_duplicates_nulls_and_composite_keys() {
        let mut pager = Pager::open_memory().unwrap();
        setup(
            &mut pager,
            "CREATE TABLE l(id INTEGER, k INTEGER, a INTEGER, b INTEGER, v TEXT);
             CREATE TABLE r(id INTEGER, k INTEGER, a INTEGER, b INTEGER, w TEXT);
             INSERT INTO l VALUES
               (1, 1, 1, 1, 'l1'), (2, 1, 1, 2, 'l2'),
               (3, NULL, 1, 1, 'l3'), (4, 2, 2, 1, 'l4'),
               (5, 9, 9, 9, 'l5');
             INSERT INTO r VALUES
               (10, 1, 1, 1, 'r10'), (11, 1, 1, 2, 'r11'),
               (12, 2, 2, 1, 'r12'), (13, NULL, 2, 2, 'r13'),
               (14, 3, 3, 3, 'r14');
             CREATE TABLE ni(id INTEGER, k);
             CREATE TABLE nr(id INTEGER, k);
             INSERT INTO ni VALUES (1, 1), (2, 1);
             INSERT INTO nr VALUES (10, 1.0), (11, 2.0);",
        );
        check_queries(
            &mut pager,
            &[
                (
                    "SELECT l.id, r.id FROM l JOIN r ON l.k = r.k",
                    "1|10\n1|11\n2|10\n2|11\n4|12",
                ),
                (
                    "SELECT l.id, r.id FROM l LEFT JOIN r ON l.k = r.k",
                    "1|10\n1|11\n2|10\n2|11\n3|\n4|12\n5|",
                ),
                (
                    "SELECT l.id, r.id FROM l RIGHT JOIN r ON l.k = r.k",
                    "1|10\n1|11\n2|10\n2|11\n4|12\n|13\n|14",
                ),
                (
                    "SELECT l.id, r.id FROM l FULL JOIN r ON l.k = r.k",
                    "1|10\n1|11\n2|10\n2|11\n3|\n4|12\n5|\n|13\n|14",
                ),
                (
                    "SELECT l.id, r.id FROM l JOIN r ON l.a = r.a AND l.b = r.b",
                    "1|10\n2|11\n3|10\n4|12",
                ),
                (
                    "SELECT l.id, r.id FROM l JOIN r ON l.b = r.b AND l.a = r.a",
                    "1|10\n2|11\n3|10\n4|12",
                ),
                (
                    "SELECT ni.id, nr.id FROM ni JOIN nr ON ni.k = nr.k",
                    "1|10\n2|10",
                ),
            ],
        );
    }

    #[test]
    fn hash_join_end_to_end_using_natural_collations_and_affinity() {
        let mut pager = Pager::open_memory().unwrap();
        setup(
            &mut pager,
            "CREATE TABLE lk(id INTEGER, k INTEGER, v TEXT);
             CREATE TABLE rk(id INTEGER, k INTEGER, w TEXT);
             INSERT INTO lk VALUES
               (1, 1, 'a'), (2, 1, 'b'), (3, NULL, 'c'), (4, 2, 'd');
             INSERT INTO rk VALUES
               (10, 1, 'x'), (11, 1, 'y'), (12, 2, 'z'),
               (13, NULL, 'q'), (14, 3, 'p');
             CREATE TABLE nleft(k INTEGER, v TEXT);
             CREATE TABLE nright(k INTEGER, w TEXT);
             INSERT INTO nleft VALUES (1, 'a'), (1, 'b'), (NULL, 'c'), (2, 'd');
             INSERT INTO nright VALUES
               (1, 'x'), (1, 'y'), (2, 'z'), (NULL, 'q'), (3, 'p');
             CREATE TABLE ln(id INTEGER, k TEXT COLLATE NOCASE);
             CREATE TABLE rn(id INTEGER, k TEXT);
             INSERT INTO ln VALUES (1, 'Abc'), (2, 'x'), (3, 'zzz');
             INSERT INTO rn VALUES (10, 'aBC'), (11, 'X'), (12, 'qqq');
             CREATE TABLE lt(id INTEGER, k TEXT COLLATE RTRIM);
             CREATE TABLE rt(id INTEGER, k TEXT);
             INSERT INTO lt VALUES (1, 'a '), (2, 'b  '), (3, 'c');
             INSERT INTO rt VALUES (10, 'a'), (11, 'b'), (12, 'd');
             CREATE TABLE ta(id INTEGER, k TEXT);
             CREATE TABLE tb(id INTEGER, k INTEGER);
             INSERT INTO ta VALUES (1, '10'), (2, '20'), (3, 'x'), (4, NULL);
             INSERT INTO tb VALUES (10, 10), (20, 20), (30, NULL);
             CREATE TABLE ld(id INTEGER, k TEXT COLLATE DECIMAL);
             CREATE TABLE rd(id INTEGER, k TEXT);
             INSERT INTO ld VALUES (1, '10'), (2, '010'), (3, '2'), (4, 'x');
             INSERT INTO rd VALUES (10, '10'), (11, '2.0');",
        );
        check_queries(
            &mut pager,
            &hash_join_cases(),
        );
    }

    fn hash_join_cases() -> Vec<(&'static str, &'static str)> {
        vec![
                (
                    "SELECT lk.id, rk.id FROM lk JOIN rk USING(k)",
                    "1|10\n1|11\n2|10\n2|11\n4|12",
                ),
                (
                    "SELECT lk.id, rk.id FROM lk LEFT JOIN rk USING(k)",
                    "1|10\n1|11\n2|10\n2|11\n3|\n4|12",
                ),
                (
                    "SELECT lk.id, rk.id FROM lk RIGHT JOIN rk USING(k)",
                    "1|10\n1|11\n2|10\n2|11\n4|12\n|13\n|14",
                ),
                (
                    "SELECT lk.id, rk.id FROM lk FULL JOIN rk USING(k)",
                    "1|10\n1|11\n2|10\n2|11\n3|\n4|12\n|13\n|14",
                ),
                (
                    "SELECT nleft.v, nright.w FROM nleft NATURAL JOIN nright",
                    "a|x\na|y\nb|x\nb|y\nd|z",
                ),
                (
                    "SELECT nleft.v, nright.w FROM nleft NATURAL LEFT JOIN nright",
                    "a|x\na|y\nb|x\nb|y\nc|\nd|z",
                ),
                (
                    "SELECT nleft.v, nright.w FROM nleft NATURAL RIGHT JOIN nright",
                    "a|x\na|y\nb|x\nb|y\nd|z\n|q\n|p",
                ),
                (
                    "SELECT nleft.v, nright.w FROM nleft NATURAL FULL JOIN nright",
                    "a|x\na|y\nb|x\nb|y\nc|\nd|z\n|q\n|p",
                ),
                (
                    "SELECT ln.id, rn.id FROM ln JOIN rn ON ln.k = rn.k",
                    "1|10\n2|11",
                ),
                (
                    "SELECT ln.id, rn.id FROM ln LEFT JOIN rn ON ln.k = rn.k",
                    "1|10\n2|11\n3|",
                ),
                (
                    "SELECT lt.id, rt.id FROM lt JOIN rt ON lt.k = rt.k",
                    "1|10\n2|11",
                ),
                (
                    "SELECT ta.id, tb.id FROM ta JOIN tb ON ta.k = tb.k",
                    "1|10\n2|20",
                ),
                (
                    "SELECT ta.id, tb.id FROM tb JOIN ta ON tb.k = ta.k",
                    "1|10\n2|20",
                ),
                (
                    "SELECT ta.id, tb.id FROM ta JOIN tb ON tb.k = ta.k",
                    "1|10\n2|20",
                ),
                (
                    "SELECT ta.id, tb.id FROM tb JOIN ta ON ta.k = tb.k",
                    "1|10\n2|20",
                ),
                (
                    "SELECT ld.id, rd.id FROM ld JOIN rd ON ld.k = rd.k",
                    "1|10\n2|10\n3|11",
                ),
                (
                    "SELECT ld.id, rd.id FROM ld LEFT JOIN rd ON ld.k = rd.k",
                    "1|10\n2|10\n3|11\n4|",
                ),
        ]
    }
}
