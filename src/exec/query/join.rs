#[allow(clippy::wildcard_imports)]
use super::*;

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

/// Joins one table by probing it for each left row.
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
    let right_width = info.columns.len();
    let right_affinities: Vec<Option<Affinity>> = match lookup {
        Lookup::Rowid => vec![Some(Affinity::Integer)],
        Lookup::Index(index) => (0..left_exprs.len())
            .map(|position| {
                index
                    .column_indices
                    .get(position)
                    .and_then(|&column| info.affinities.get(column))
                    .copied()
            })
            .collect(),
    };
    let left_conversions: Vec<Option<Affinity>> = left_exprs
        .iter()
        .zip(&right_affinities)
        .map(|(expr, right)| eval::affinity_pair(expression_affinity(expr, &left.tables), *right).0)
        .collect();
    let mut rows = Vec::new();

    for left_row in &left.rows {
        let scope = row_scope(&left.tables, left_row);
        let context = RowContext::nested(&scope, outer);
        let mut hooks = ExecutorHooks { pager: &mut *pager };
        let mut keys = Vec::with_capacity(left_exprs.len());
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
            match lookup {
                Lookup::Rowid => match keys[0].apply_affinity(Affinity::Integer) {
                    Value::Integer(rowid) => match table::lookup(pager, info.root, rowid)? {
                        Some(values) => vec![(rowid, values)],
                        None => Vec::new(),
                    },
                    _ => Vec::new(),
                },
                Lookup::Index(index) => index_lookup(pager, index, &keys, info.root)?,
            }
        };

        if matches.is_empty() {
            if is_left_join {
                let mut values = left_row.values.clone();
                values.extend(std::iter::repeat_n(Value::Null, right_width));
                let mut rowids = left_row.rowids.clone();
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
                right_values[index] = Value::Integer(rowid);
            }
            let mut values = left_row.values.clone();
            values.extend(right_values);
            let mut rowids = left_row.rowids.clone();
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
    let mut push = |left: usize, right: usize| {
        let (table, column) = locate_column(left_tables, left);
        // A `USING` comparison uses the left column's declared rules, even
        // when that column's visible value was merged from a previous RIGHT
        // join (whose output has its own collation).
        let collation = left_tables[table]
            .collations
            .get(column)
            .copied()
            .unwrap_or_default();
        pairs.push(UsingPair {
            left,
            right,
            collation,
        });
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
                        push(offset + index, right_offset + right);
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
                push(left, right_offset + right);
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
        // Like the collation, `USING` affinity comes from the left column
        // itself rather than from a value merged into it. Both operands also
        // keep their own affinity: a value merged in from a RIGHT join may
        // not conform to the left column's declared affinity yet.
        let declared_left = tables[left_table].affinities.get(left_column).copied();
        let declared_right = tables[right_table].affinities.get(right_column).copied();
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
        let source = &tables[table];
        let usable = source.is_visible(column)
            && source.merged[column].is_none()
            && !source.name.is_empty()
            && pair.collation == Collation::Binary;
        let right = pair.right.checked_sub(left_width);
        if usable && let Some(right) = right {
            let (_, right_conversion) = eval::affinity_pair(
                source.affinities.get(column).copied(),
                info.affinities.get(right).copied(),
            );
            if right_conversion.is_none() {
                candidates.push((
                    Expr::Column {
                        table: Some(source.name.clone()),
                        name: source.columns[column].clone(),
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
    let mut right_matched = vec![false; right.rows.len()];
    for left_row in &left.rows {
        let mut matched = false;
        for (right_index, right_row) in right.rows.iter().enumerate() {
            let mut values = left_row.values.clone();
            values.extend(right_row.values.iter().cloned());
            let mut rowids = left_row.rowids.clone();
            rowids.extend(right_row.rowids.iter().copied());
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
            let mut values = left_row.values.clone();
            values.extend(std::iter::repeat_n(Value::Null, right_width));
            let mut rowids = left_row.rowids.clone();
            rowids.extend(std::iter::repeat_n(None, right_table_count));
            rows.push(SourceRow { values, rowids });
        }
    }
    if matches!(table_ref.join, JoinKind::Right | JoinKind::Full) {
        for (right_index, right_row) in right.rows.iter().enumerate() {
            if right_matched[right_index] {
                continue;
            }
            let mut values = vec![Value::Null; left_width];
            values.extend(right_row.values.iter().cloned());
            let mut rowids = vec![None; left_table_count];
            rowids.extend(right_row.rowids.iter().copied());
            rows.push(SourceRow { values, rowids });
        }
    }

    apply_merges(&mut tables, &pairs, table_ref.join);
    left.tables = tables;
    left.rows = rows;
    Ok(left)
}
