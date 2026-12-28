#[allow(clippy::wildcard_imports)]
use super::*;
use crate::sql::ast::NullsOrder;
use std::hash::{Hash, Hasher};

/// Collects the aggregate calls of an expression into `specs`.
#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn collect_aggregates(
    expr: &Expr,
    specs: &mut Vec<AggregateSpec>,
) -> Result<()> {
    match expr {
        Expr::Function {
            name,
            args,
            distinct,
            ..
        } if eval::is_aggregate(name, args.len()) => {
            if *distinct {
                return Err(Error::Unsupported("DISTINCT aggregate"));
            }
            if args.iter().any(contains_aggregate) {
                return Err(Error::Unsupported("nested aggregate"));
            }
            if name.eq_ignore_ascii_case("zipfile") {
                return Err(Error::Unsupported("zipfile aggregate"));
            }
            let (arg, separator) = match args.as_slice() {
                [arg] if !name.eq_ignore_ascii_case("string_agg") => (arg.clone(), None),
                [arg, separator]
                    if name.eq_ignore_ascii_case("group_concat")
                        || name.eq_ignore_ascii_case("string_agg") =>
                {
                    // The vector path evaluates the separator once per group;
                    // a separator that changes per row stays on the scalar path.
                    if !matches!(separator, Expr::Literal(_)) {
                        return Err(Error::Unsupported("non-constant group_concat separator"));
                    }
                    (arg.clone(), Some(separator.clone()))
                }
                _ => return Err(Error::Function(name.clone())),
            };
            let spec = AggregateSpec {
                name: name.clone(),
                arg,
                separator,
            };
            if !specs.iter().any(|existing| existing.same_as(&spec)) {
                specs.push(spec);
            }
            Ok(())
        }
        Expr::Function { args, .. } => {
            for arg in args {
                collect_aggregates(arg, specs)?;
            }
            Ok(())
        }
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => collect_aggregates(expr, specs),
        Expr::Binary { left, right, .. } => {
            collect_aggregates(left, specs)?;
            collect_aggregates(right, specs)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_aggregates(expr, specs)?;
            collect_aggregates(low, specs)?;
            collect_aggregates(high, specs)
        }
        Expr::InList { expr, list, .. } => {
            collect_aggregates(expr, specs)?;
            for item in list {
                collect_aggregates(item, specs)?;
            }
            Ok(())
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            collect_aggregates(expr, specs)?;
            collect_aggregates(pattern, specs)?;
            match escape {
                Some(escape) => collect_aggregates(escape, specs),
                None => Ok(()),
            }
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            if let Some(base) = base {
                collect_aggregates(base, specs)?;
            }
            for (when, then) in whens {
                collect_aggregates(when, specs)?;
                collect_aggregates(then, specs)?;
            }
            match else_expr {
                Some(else_expr) => collect_aggregates(else_expr, specs),
                None => Ok(()),
            }
        }
        Expr::Raise { message, .. } => match message {
            Some(message) => collect_aggregates(message, specs),
            None => Ok(()),
        },
        Expr::Row(items) => {
            for item in items {
                collect_aggregates(item, specs)?;
            }
            Ok(())
        }
        Expr::Filter { function, filter } => {
            // An aggregate inside the FILTER of another aggregate is misuse,
            // not a second aggregate to collect.
            if let Some(name) = find_aggregate(filter) {
                return Err(Error::Message(format!(
                    "misuse of aggregate function {name}()"
                )));
            }
            collect_aggregates(function, specs)?;
            collect_aggregates(filter, specs)
        }
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            collect_aggregates(expr, specs)?;
            for arg in function_args.iter().flatten() {
                collect_aggregates(arg, specs)?;
            }
            Ok(())
        }
        Expr::Literal(_)
        | Expr::TriggerValue { .. }
        | Expr::Parameter(_)
        | Expr::Column { .. }
        | Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::InSubquery { .. }
        | Expr::Window { .. } => Ok(()),
    }
}

pub(in crate::exec) fn is_aggregate_query(select: &Select) -> bool {
    !select.group_by.is_empty()
        || select.having.is_some()
        || select.items.iter().any(|item| {
            matches!(item, SelectItem::Expr { expr, .. } if contains_aggregate_through_windows(expr))
        })
}

/// Whether an expression contains a window function.
pub(in crate::exec) fn contains_window(expr: &Expr) -> bool {
    let recurse = contains_window;
    match expr {
        Expr::Window { .. } => true,
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::InSubquery { expr, .. } => recurse(expr),
        Expr::Binary { left, right, .. } => recurse(left) || recurse(right),
        Expr::Between {
            expr, low, high, ..
        } => recurse(expr) || recurse(low) || recurse(high),
        Expr::InList { expr, list, .. } => recurse(expr) || list.iter().any(recurse),
        Expr::Row(items) => items.iter().any(recurse),
        Expr::Function { args, .. } => args.iter().any(recurse),
        Expr::Like {
            expr,
            pattern,
            escape,
        } => recurse(expr) || recurse(pattern) || escape.as_deref().is_some_and(recurse),
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            base.as_deref().is_some_and(recurse)
                || whens
                    .iter()
                    .any(|(when, then)| recurse(when) || recurse(then))
                || else_expr.as_deref().is_some_and(recurse)
        }
        Expr::Raise { message, .. } => message.as_deref().is_some_and(recurse),
        Expr::Filter { function, filter } => recurse(function) || recurse(filter),
        Expr::InTable {
            expr,
            function_args,
            ..
        } => recurse(expr) || function_args.iter().flatten().any(recurse),
        Expr::Literal(_)
        | Expr::TriggerValue { .. }
        | Expr::Parameter(_)
        | Expr::Column { .. }
        | Expr::Subquery(_)
        | Expr::Exists { .. } => false,
    }
}

/// Whether an expression contains an aggregate outside any window.
pub(in crate::exec) fn contains_aggregate(expr: &Expr) -> bool {
    contains_aggregate_inner(expr, false)
}

/// Whether an expression contains an aggregate, including inside the
/// arguments of a window function (which are evaluated after grouping).
pub(in crate::exec) fn contains_aggregate_through_windows(expr: &Expr) -> bool {
    contains_aggregate_inner(expr, true)
}

pub(in crate::exec) fn contains_aggregate_inner(expr: &Expr, through_windows: bool) -> bool {
    let recurse = |expr: &Expr| contains_aggregate_inner(expr, through_windows);
    match expr {
        Expr::Function { name, args, .. } => {
            eval::is_aggregate(name, args.len()) || args.iter().any(recurse)
        }
        // A window function is not itself an aggregate, but aggregates in
        // its arguments count when the caller looks through windows.
        Expr::Window {
            function,
            filter,
            window,
        } => {
            through_windows
                && (match &**function {
                    Expr::Function { args, .. } => {
                        args.iter().any(|arg| contains_aggregate_inner(arg, true))
                    }
                    other => contains_aggregate_inner(other, true),
                } || filter
                    .as_deref()
                    .is_some_and(|filter| contains_aggregate_inner(filter, true))
                    || window
                        .partition_by
                        .iter()
                        .any(|expr| contains_aggregate_inner(expr, true))
                    || window
                        .order_by
                        .iter()
                        .any(|term| contains_aggregate_inner(&term.expr, true))
                    || window.frame.as_ref().is_some_and(frame_contains_aggregate))
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => recurse(expr) || recurse(pattern) || escape.as_deref().is_some_and(recurse),
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::InSubquery { expr, .. }
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => recurse(expr),
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            base.as_deref().is_some_and(recurse)
                || whens
                    .iter()
                    .any(|(when, then)| recurse(when) || recurse(then))
                || else_expr.as_deref().is_some_and(recurse)
        }
        Expr::Binary { left, right, .. } => recurse(left) || recurse(right),
        Expr::Between {
            expr, low, high, ..
        } => recurse(expr) || recurse(low) || recurse(high),
        Expr::InList { expr, list, .. } => recurse(expr) || list.iter().any(recurse),
        Expr::Row(items) => items.iter().any(recurse),
        Expr::Raise { message, .. } => message.as_deref().is_some_and(recurse),
        Expr::Filter { function, filter } => recurse(function) || recurse(filter),
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            recurse(expr)
                || function_args
                    .iter()
                    .flatten()
                    .any(|arg| contains_aggregate_inner(arg, through_windows))
        }
        Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::TriggerValue { .. }
        | Expr::Parameter(_)
        | Expr::Literal(_)
        | Expr::Column { .. } => false,
    }
}

pub(in crate::exec) fn frame_contains_aggregate(frame: &FrameSpec) -> bool {
    [&frame.start, &frame.end]
        .into_iter()
        .any(|bound| match bound {
            FrameBound::Preceding(expr) | FrameBound::Following(expr) => {
                contains_aggregate_through_windows(expr)
            }
            FrameBound::UnboundedPreceding
            | FrameBound::CurrentRow
            | FrameBound::UnboundedFollowing => false,
        })
}

/// A value read directly from a row without building a `RowContext`.
#[derive(Clone, Copy)]
enum DirectValue {
    /// Index into `SourceRow::values`.
    Column(usize),
    /// Index of the source table whose rowid is read.
    RowId(usize),
}

/// A compiled fast evaluator for simple GROUP BY keys.
enum FastKeyExpr {
    Direct(DirectValue),
    /// `direct % divisor`, the common bucket key.
    ModConst {
        value: DirectValue,
        divisor: i64,
    },
}

/// Placeholder for a missing column value in a source row.
static NULL_VALUE: Value = Value::Null;

/// Resolves a direct column (or rowid) reference against `tables`.
///
/// Returns `None` for anything that needs the general evaluator: outer-scope
/// references, ambiguous names, merged join columns, or missing columns.
fn compile_direct_value(expr: &Expr, tables: &[SourceTable]) -> Option<DirectValue> {
    let Expr::Column { table, name } = expr else {
        return None;
    };
    if name == "*" {
        return None;
    }
    let mut offset = 0usize;
    if let Some(qualifier) = table.as_deref() {
        let mut found: Option<DirectValue> = None;
        for (table_index, source) in tables.iter().enumerate() {
            let width = source.columns.len();
            if source.name.eq_ignore_ascii_case(qualifier) {
                if let Some(index) = source
                    .columns
                    .iter()
                    .position(|column| column.eq_ignore_ascii_case(name))
                {
                    if found.is_some() {
                        return None;
                    }
                    found = Some(DirectValue::Column(offset + index));
                } else if eval::is_rowid_name(name) && source.has_rowid {
                    if found.is_some() {
                        return None;
                    }
                    found = Some(DirectValue::RowId(table_index));
                }
            }
            offset += width;
        }
        return found;
    }

    let mut found: Option<DirectValue> = None;
    for source in tables {
        if let Some(index) = source
            .columns
            .iter()
            .enumerate()
            .find(|(index, column)| {
                !source.hidden.get(*index).copied().unwrap_or(false)
                    && column.eq_ignore_ascii_case(name)
            })
            .map(|(index, _)| index)
        {
            if source.merged.get(index).is_some_and(Option::is_some) {
                return None;
            }
            if found.is_some() {
                return None;
            }
            found = Some(DirectValue::Column(offset + index));
        }
        offset += source.columns.len();
    }
    if found.is_some() {
        return found;
    }
    if eval::is_rowid_name(name) && tables.len() == 1 && tables[0].has_rowid {
        return Some(DirectValue::RowId(0));
    }
    None
}

fn strip_parentheses(mut expr: &Expr) -> &Expr {
    while let Expr::Parenthesized(inner) = expr {
        expr = inner;
    }
    expr
}

fn compile_fast_key(expr: &Expr, tables: &[SourceTable]) -> Option<FastKeyExpr> {
    match expr {
        Expr::Parenthesized(inner) => compile_fast_key(inner, tables),
        Expr::Column { .. } => compile_direct_value(expr, tables).map(FastKeyExpr::Direct),
        Expr::Binary {
            left,
            op: BinaryOp::Rem,
            right,
        } => {
            let Expr::Literal(crate::sql::ast::Literal::Integer(divisor)) = right.as_ref() else {
                return None;
            };
            let value = compile_direct_value(strip_parentheses(left), tables)?;
            Some(FastKeyExpr::ModConst {
                value,
                divisor: *divisor,
            })
        }
        _ => None,
    }
}

/// Evaluates `value % divisor` with SQLite's exact arithmetic semantics.
///
/// Canonical modulo helper for fast-path key evaluation. Other modules with
/// duplicate modulo logic should reuse this instead of keeping a private copy.
pub(in crate::exec) fn eval_mod_value(value: &Value, divisor: i64) -> Value {
    match value {
        Value::Null => Value::Null,
        Value::Integer(integer) => {
            if divisor == 0 {
                Value::Null
            } else {
                Value::Integer(integer.wrapping_rem(divisor))
            }
        }
        _ => {
            let Some(left) = eval::numeric(value) else {
                return Value::Null;
            };
            if divisor == 0 {
                return Value::Null;
            }
            let result = left.to_i64().wrapping_rem(divisor);
            match left {
                eval::Num::Real(_) => Value::Real(result as f64),
                eval::Num::Int(_) => Value::Integer(result),
            }
        }
    }
}

fn eval_direct_value(value: DirectValue, row: &SourceRow) -> Value {
    match value {
        DirectValue::Column(index) => row.values.get(index).cloned().unwrap_or(Value::Null),
        DirectValue::RowId(table) => row
            .rowids
            .get(table)
            .copied()
            .flatten()
            .map_or(Value::Null, Value::Integer),
    }
}

fn eval_fast_key(expr: &FastKeyExpr, row: &SourceRow) -> Value {
    match expr {
        FastKeyExpr::Direct(value) => eval_direct_value(*value, row),
        FastKeyExpr::ModConst { value, divisor } => match value {
            DirectValue::Column(index) => {
                eval_mod_value(row.values.get(*index).unwrap_or(&NULL_VALUE), *divisor)
            }
            DirectValue::RowId(table) => match row.rowids.get(*table).copied().flatten() {
                Some(rowid) => eval_mod_value(&Value::Integer(rowid), *divisor),
                None => Value::Null,
            },
        },
    }
}

/// Fixed-seed FNV-1a hasher for grouping maps: keys are small values and the
/// map is per-query, so a lightweight hasher beats SipHash.
struct GroupHasher(u64);

impl Default for GroupHasher {
    fn default() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
}

impl Hasher for GroupHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        let mut hash = self.0;
        for &byte in bytes {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
        self.0 = hash;
    }
}

type GroupMap<K> = HashMap<K, Vec<usize>, std::hash::BuildHasherDefault<GroupHasher>>;

/// Row indexes grouped by the GROUP BY keys, in key order.
///
/// SQLite sorts the groups by their keys (a sorter, not a hash table), so the
/// output order is the key order, not the order the rows first produced a
/// key. Each key term compares with the collation of its expression.
/// Without GROUP BY there is a single group, even when it is empty.
pub(in crate::exec) fn group_indices(
    source: &Source,
    group_by: &[Expr],
    group_collations: &[Collation],
    outer: Option<&RowContext<'_>>,
    pager: &mut Pager,
) -> Result<Vec<Vec<usize>>> {
    if group_by.is_empty() {
        return Ok(vec![(0..source.rows.len()).collect()]);
    }
    if source.rows.is_empty() {
        return Ok(Vec::new());
    }
    let encoding = pager.header().text_encoding;
    let has_merged = source
        .tables
        .iter()
        .any(|table| table.merged.iter().any(Option::is_some));
    let mut scope: Vec<TableRow<'_>> = Vec::with_capacity(source.tables.len());
    let mut hooks = ExecutorHooks { pager };
    // Fast path: single GROUP BY key (common case). The key itself is the hash
    // map key, so lookup is direct and does not allocate a Vec per row or scan
    // a bucket chain. Simple key expressions are read straight from the source
    // row without building a RowContext or evaluating through the general
    // expression interpreter.
    if group_by.len() == 1 {
        let collation = group_collations.first().copied().unwrap_or(Collation::Binary);
        let fast_key = compile_fast_key(&group_by[0], &source.tables);
        if let Some(FastKeyExpr::ModConst { value, divisor }) = &fast_key {
            let (value, divisor) = (*value, *divisor);
            if divisor == 0 {
                return Ok(vec![(0..source.rows.len()).collect()]);
            }
            if let Some(abs) = divisor.checked_abs()
                && let Ok(abs) = usize::try_from(abs)
                && abs <= 1024
                && source.rows.len() >= abs
            {
                return Ok(group_indices_mod_dense(source, value, divisor, abs));
            }
        }
        let mut groups: GroupMap<SingleGroupKey> = GroupMap::default();
        for (index, row) in source.rows.iter().enumerate() {
            let value = if let Some(fast_key) = &fast_key {
                eval_fast_key(fast_key, row)
            } else {
                fill_row_scope(&mut scope, &source.tables, row, has_merged);
                let context = RowContext::nested(&scope, outer);
                eval::eval_with(&group_by[0], &context, &mut hooks)?
            };
            let key = SingleGroupKey {
                value,
                collation,
                encoding,
            };
            groups.entry(key).or_default().push(index);
        }
        let mut groups: Vec<(Value, Vec<usize>)> = groups
            .into_iter()
            .map(|(key, indices)| (key.value, indices))
            .collect();
        groups.sort_by(|(left, _), (right, _)| {
            compare_values_with(
                std::slice::from_ref(left),
                std::slice::from_ref(right),
                std::slice::from_ref(&collation),
                encoding,
            )
        });
        return Ok(groups.into_iter().map(|(_, indices)| indices).collect());
    }
    let fast_keys: Option<Vec<FastKeyExpr>> = group_by
        .iter()
        .map(|expr| compile_fast_key(expr, &source.tables))
        .collect();
    let mut groups: GroupMap<MultiGroupKey<'_>> = GroupMap::default();
    for (index, row) in source.rows.iter().enumerate() {
        let values = if let Some(fast_keys) = &fast_keys {
            fast_keys.iter().map(|key| eval_fast_key(key, row)).collect()
        } else {
            fill_row_scope(&mut scope, &source.tables, row, has_merged);
            let context = RowContext::nested(&scope, outer);
            group_by
                .iter()
                .map(|expr| eval::eval_with(expr, &context, &mut hooks))
                .collect::<Result<Vec<_>>>()?
        };
        let key = MultiGroupKey {
            values,
            collations: group_collations,
            encoding,
        };
        groups.entry(key).or_default().push(index);
    }
    let mut groups: Vec<(Vec<Value>, Vec<usize>)> = groups
        .into_iter()
        .map(|(key, indices)| (key.values, indices))
        .collect();
    groups.sort_by(|(left, _), (right, _)| {
        compare_values_with(left, right, group_collations, encoding)
    });
    Ok(groups.into_iter().map(|(_, indices)| indices).collect())
}

/// Groups `direct % divisor` rows by direct lookup when the divisor is small.
///
/// The remainder of a non-NULL number always lies in `-(d-1)..=(d-1)`, so
/// the group slot is an array index and the slots already come out in SQLite's
/// key order (NULL first, then ascending numbers): no hash table and no final
/// sort. `divisor` is non-zero and `abs_divisor` is `|divisor| <= 1024`.
fn group_indices_mod_dense(
    source: &Source,
    value: DirectValue,
    divisor: i64,
    abs_divisor: usize,
) -> Vec<Vec<usize>> {
    let offset = abs_divisor as i64;
    let mut groups: Vec<Vec<usize>> = vec![Vec::new(); abs_divisor * 2];
    for (index, row) in source.rows.iter().enumerate() {
        let slot = match value {
            DirectValue::Column(column) => dense_mod_slot(
                row.values.get(column).unwrap_or(&NULL_VALUE),
                divisor,
                offset,
            ),
            DirectValue::RowId(table) => match row.rowids.get(table).copied().flatten() {
                Some(rowid) => {
                    let slot = rowid.wrapping_rem(divisor) + offset;
                    slot as usize
                }
                None => 0,
            },
        };
        groups[slot].push(index);
    }
    groups
        .into_iter()
        .filter(|indices| !indices.is_empty())
        .collect()
}

/// The dense group slot for one `value % divisor` result: 0 for NULL and
/// `remainder + |divisor|` otherwise.
fn dense_mod_slot(value: &Value, divisor: i64, offset: i64) -> usize {
    match value {
        Value::Null => 0,
        Value::Integer(integer) => (integer.wrapping_rem(divisor) + offset) as usize,
        _ => match eval_mod_value(value, divisor) {
            Value::Integer(result) => (result + offset) as usize,
            Value::Real(result) => (result as i64 + offset) as usize,
            _ => 0,
        },
    }
}

/// Fills a reusable scope buffer for `row`, avoiding a fresh Vec allocation
/// on every row while grouping.
fn fill_row_scope<'a>(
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
            has_rowid: table.has_rowid,
            hidden: &table.hidden,
            merged,
            aux: table.aux.as_deref(),
        });
        offset += width;
    }
}

/// Hash and equality for one GROUP BY key under its collation and encoding.
struct SingleGroupKey {
    value: Value,
    collation: Collation,
    encoding: TextEncoding,
}

impl PartialEq for SingleGroupKey {
    fn eq(&self, other: &Self) -> bool {
        match (&self.value, &other.value) {
            (Value::Integer(left), Value::Integer(right)) => left == right,
            _ => {
                self.value
                    .sort_cmp_with_encoding(&other.value, self.collation, self.encoding)
                    == Ordering::Equal
            }
        }
    }
}

impl Eq for SingleGroupKey {}

impl Hash for SingleGroupKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        hash_group_value_into(&self.value, self.collation, state);
    }
}

/// Hash and equality for a multi-column GROUP BY key.
struct MultiGroupKey<'a> {
    values: Vec<Value>,
    collations: &'a [Collation],
    encoding: TextEncoding,
}

impl PartialEq for MultiGroupKey<'_> {
    fn eq(&self, other: &Self) -> bool {
        compare_values_with(&self.values, &other.values, self.collations, self.encoding)
            == Ordering::Equal
    }
}

impl Eq for MultiGroupKey<'_> {}

impl Hash for MultiGroupKey<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        for (index, value) in self.values.iter().enumerate() {
            let collation = self.collations.get(index).copied().unwrap_or_default();
            hash_group_value_into(value, collation, state);
        }
    }
}

/// Evaluates an expression that may contain aggregate functions over a
/// group of rows.
///
/// Bare columns come from `bare_row` when it is set: the row that supplied
/// the query's `min` or `max` extremum (SQLite's bare-column rule). Otherwise
/// they come from the group's first row.
pub(in crate::exec) fn eval_group(
    expr: &Expr,
    rows: &[&SourceRow],
    source: &Source,
    outer: Option<&RowContext<'_>>,
    pager: &mut Pager,
    bare_row: Option<usize>,
) -> Result<Value> {
    // Fast path: a direct column or `column % constant` can be read straight
    // from the row, without cloning the expression or building a scope.
    if let Some(fast) = compile_fast_key(expr, &source.tables) {
        let chosen = bare_row
            .and_then(|index| rows.get(index))
            .or_else(|| rows.first());
        if let Some(row) = chosen {
            return Ok(eval_fast_key(&fast, row));
        }
    }
    // Fast path: an expression that is just an aggregate call needs no
    // expression rewrite or evaluation context, only the aggregate result.
    if let Expr::Function {
        name,
        args,
        distinct,
        order_by,
    } = expr
        && eval::is_aggregate(name, args.len())
    {
        return if order_by.is_empty() {
            aggregate(name, args, *distinct, rows, source, outer, pager)
        } else {
            let ordered = filtered_and_ordered_rows(rows, None, order_by, source, outer, pager)?;
            aggregate(name, args, *distinct, &ordered, source, outer, pager)
        };
    }
    // Only rewrite the expression when it actually contains an aggregate;
    // otherwise the substitution would just clone it.
    let substituted;
    let expr = if contains_aggregate_through_windows(expr) {
        substituted = substitute_aggregates(expr, rows, source, outer, pager)?;
        &substituted
    } else {
        expr
    };
    let chosen = bare_row
        .and_then(|index| rows.get(index))
        .or_else(|| rows.first());
    let empty_values: Vec<Value> = Vec::new();
    let empty_scope: Vec<TableRow<'_>>;
    let scope = match chosen {
        Some(row) => row_scope(&source.tables, row),
        None => {
            empty_scope = source
                .tables
                .iter()
                .map(|table| TableRow {
                    name: &table.name,
                    columns: &table.columns,
                    values: &empty_values,
                    collations: &table.collations,
                    affinities: &table.affinities,
                    rowid: None,
                    hidden: &table.hidden,
                    has_rowid: false,
                    merged: Vec::new(),
                    aux: None,
                })
                .collect();
            empty_scope
        }
    };
    let context = RowContext::nested(&scope, outer);
    let mut hooks = ExecutorHooks { pager };
    eval::eval_with(expr, &context, &mut hooks)
}

/// The `min`/`max` aggregate calls of a whole query, in evaluation order:
/// select list, then HAVING, then ORDER BY. Windows do not contribute.
pub(in crate::exec) fn query_extrema<'a>(
    select: &'a Select,
    order_terms: &'a [(Expr, bool, Option<NullsOrder>)],
) -> Vec<(&'a str, &'a Expr, bool)> {
    let mut found: Vec<(&'a str, &'a Expr, bool)> = Vec::new();
    let mut collect_unique = |expr: &'a Expr| {
        let mut local = Vec::new();
        collect_extrema(expr, &mut local);
        for (name, arg, distinct) in local {
            // SQLite deduplicates identical aggregate expressions: a repeated
            // min()/max() keeps its first position rather than becoming the
            // last extremum.
            if !found.iter().any(|(existing_name, existing_arg, existing_distinct)| {
                existing_name.eq_ignore_ascii_case(name)
                    && *existing_arg == arg
                    && *existing_distinct == distinct
            }) {
                found.push((name, arg, distinct));
            }
        }
    };
    for item in &select.items {
        if let SelectItem::Expr { expr, .. } = item {
            collect_unique(expr);
        }
    }
    if let Some(having) = &select.having {
        collect_unique(having);
    }
    for (expr, _, _) in order_terms {
        collect_unique(expr);
    }
    found
}

/// The index of the row holding one `min`/`max` extremum, so bare columns
/// follow that row. A `DISTINCT` extremum has no defined bare-column row.
pub(in crate::exec) fn extremum_row(
    extremum: (&str, &Expr, bool),
    rows: &[&SourceRow],
    source: &Source,
    outer: Option<&RowContext<'_>>,
    pager: &mut Pager,
) -> Result<Option<usize>> {
    let (name, arg, distinct) = extremum;
    if distinct {
        return Ok(None);
    }
    let want_max = name.eq_ignore_ascii_case("max");
    // A filtered min/max carries its FILTER node so only rows passing the
    // filter compete for the bare-column row (matching SQLite).
    let (arg, row_filter) = match arg {
        Expr::Filter { function, filter } => {
            let real_arg = match &**function {
                Expr::Function { args, .. } if !args.is_empty() => &args[0],
                _ => arg,
            };
            (real_arg, Some(&**filter))
        }
        _ => (arg, None),
    };
    let encoding = pager.header().text_encoding;
    let collation = scope_collation(arg, &source.tables, outer);
    // Fast path: an unfiltered extremum over a direct column or rowid never
    // needs a RowContext. Borrow the column value so only the new best value
    // is cloned.
    if row_filter.is_none()
        && let Some(direct) = compile_direct_value(arg, &source.tables)
    {
        match direct {
            DirectValue::Column(column) => {
                let mut best: Option<(usize, &Value)> = None;
                for (index, row) in rows.iter().enumerate() {
                    let value = row.values.get(column).unwrap_or(&NULL_VALUE);
                    if value.is_null() {
                        continue;
                    }
                    let replace = match &best {
                        None => true,
                        Some((_, current)) => {
                            let ordering =
                                value.sort_cmp_with_encoding(current, collation, encoding);
                            if want_max {
                                ordering == Ordering::Greater
                            } else {
                                ordering == Ordering::Less
                            }
                        }
                    };
                    if replace {
                        best = Some((index, value));
                    }
                }
                return Ok(best.map(|(index, _)| index));
            }
            DirectValue::RowId(table) => {
                let mut best: Option<(usize, i64)> = None;
                for (index, row) in rows.iter().enumerate() {
                    let Some(rowid) = row.rowids.get(table).copied().flatten() else {
                        continue;
                    };
                    let replace = match best {
                        None => true,
                        Some((_, current)) => {
                            if want_max {
                                rowid > current
                            } else {
                                rowid < current
                            }
                        }
                    };
                    if replace {
                        best = Some((index, rowid));
                    }
                }
                return Ok(best.map(|(index, _)| index));
            }
        }
    }
    let has_merged = source
        .tables
        .iter()
        .any(|table| table.merged.iter().any(Option::is_some));
    let mut scope: Vec<TableRow<'_>> = Vec::with_capacity(source.tables.len());
    let mut best: Option<(usize, Value)> = None;
    for (index, row) in rows.iter().enumerate() {
        fill_row_scope(&mut scope, &source.tables, row, has_merged);
        let context = RowContext::nested(&scope, outer);
        if let Some(filter) = row_filter {
            let mut hooks = ExecutorHooks { pager: &mut *pager };
            if !eval::is_truthy(&eval::eval_with(filter, &context, &mut hooks)?) {
                continue;
            }
        }
        let mut hooks = ExecutorHooks { pager: &mut *pager };
        let value = eval::eval_with(arg, &context, &mut hooks)?;
        if value.is_null() {
            continue;
        }
        let replace = match &best {
            None => true,
            Some((_, current)) => {
                let ordering = value.sort_cmp_with_encoding(current, collation, encoding);
                if want_max {
                    ordering == Ordering::Greater
                } else {
                    ordering == Ordering::Less
                }
            }
        };
        if replace {
            best = Some((index, value));
        }
    }
    Ok(best.map(|(index, _)| index))
}

/// The first aggregate function in `expr`, not looking inside windows or
/// subqueries. Used to reject aggregates in a non-aggregate query's ORDER BY.
pub(in crate::exec) fn find_aggregate(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Function { name, args, .. } => {
            if eval::is_aggregate(name, args.len()) {
                Some(name)
            } else {
                args.iter().find_map(find_aggregate)
            }
        }
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => find_aggregate(expr),
        Expr::Binary { left, right, .. } => find_aggregate(left).or_else(|| find_aggregate(right)),
        Expr::Between {
            expr, low, high, ..
        } => find_aggregate(expr)
            .or_else(|| find_aggregate(low))
            .or_else(|| find_aggregate(high)),
        Expr::InList { expr, list, .. } => {
            find_aggregate(expr).or_else(|| list.iter().find_map(find_aggregate))
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => find_aggregate(expr)
            .or_else(|| find_aggregate(pattern))
            .or_else(|| escape.as_deref().and_then(find_aggregate)),
        Expr::Case {
            base,
            whens,
            else_expr,
        } => base
            .as_deref()
            .and_then(find_aggregate)
            .or_else(|| {
                whens
                    .iter()
                    .find_map(|(when, then)| find_aggregate(when).or_else(|| find_aggregate(then)))
            })
            .or_else(|| else_expr.as_deref().and_then(find_aggregate)),
        Expr::Raise { message, .. } => message.as_deref().and_then(find_aggregate),
        Expr::Filter { function, filter } => {
            find_aggregate(function).or_else(|| find_aggregate(filter))
        }
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            find_aggregate(expr).or_else(|| function_args.iter().flatten().find_map(find_aggregate))
        }
        Expr::Row(items) => items.iter().find_map(find_aggregate),
        Expr::Literal(_)
        | Expr::TriggerValue { .. }
        | Expr::Parameter(_)
        | Expr::Column { .. }
        | Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::InSubquery { .. }
        | Expr::Window { .. } => None,
    }
}

/// Collects the `min`/`max` aggregate calls of an expression, with the
/// argument expression and DISTINCT flag each was written with.
fn collect_extrema<'a>(expr: &'a Expr, found: &mut Vec<(&'a str, &'a Expr, bool)>) {
    match expr {
        Expr::Function {
            name,
            args,
            distinct,
            ..
        } if eval::is_aggregate(name, args.len()) => {
            if args.len() == 1
                && (name.eq_ignore_ascii_case("min") || name.eq_ignore_ascii_case("max"))
            {
                found.push((name, &args[0], *distinct));
            }
        }
        Expr::Function { args, .. } => {
            for arg in args {
                collect_extrema(arg, found);
            }
        }
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => collect_extrema(expr, found),
        Expr::Binary { left, right, .. } => {
            collect_extrema(left, found);
            collect_extrema(right, found);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_extrema(expr, found);
            collect_extrema(low, found);
            collect_extrema(high, found);
        }
        Expr::InList { expr, list, .. } => {
            collect_extrema(expr, found);
            for item in list {
                collect_extrema(item, found);
            }
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            collect_extrema(expr, found);
            collect_extrema(pattern, found);
            if let Some(escape) = escape {
                collect_extrema(escape, found);
            }
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            if let Some(base) = base {
                collect_extrema(base, found);
            }
            for (when, then) in whens {
                collect_extrema(when, found);
                collect_extrema(then, found);
            }
            if let Some(else_expr) = else_expr {
                collect_extrema(else_expr, found);
            }
        }
        Expr::Raise { message, .. } => {
            if let Some(message) = message {
                collect_extrema(message, found);
            }
        }
        Expr::Row(items) => {
            for item in items {
                collect_extrema(item, found);
            }
        }
        Expr::Filter { function, filter } => {
            if let Expr::Function {
                name,
                args,
                distinct,
                ..
            } = &**function
                && eval::is_aggregate(name, args.len())
            {
                if args.len() == 1
                    && (name.eq_ignore_ascii_case("min") || name.eq_ignore_ascii_case("max"))
                {
                    // Carry the FILTER node so extremum_row can apply it when
                    // choosing the bare-column row.
                    found.push((name, expr, *distinct));
                }
                // Other aggregates (or min/max args) do not contribute extrema.
            } else {
                collect_extrema(function, found);
            }
            collect_extrema(filter, found);
        }
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            collect_extrema(expr, found);
            for arg in function_args.iter().flatten() {
                collect_extrema(arg, found);
            }
        }
        Expr::Literal(_)
        | Expr::TriggerValue { .. }
        | Expr::Parameter(_)
        | Expr::Column { .. }
        | Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::InSubquery { .. }
        | Expr::Window { .. } => {}
    }
}

/// Replaces aggregate calls with their computed values.
#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn substitute_aggregates(
    expr: &Expr,
    rows: &[&SourceRow],
    source: &Source,
    outer: Option<&RowContext<'_>>,
    pager: &mut Pager,
) -> Result<Expr> {
    Ok(match expr {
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
        Expr::Function {
            name,
            args,
            distinct,
            order_by,
        } if eval::is_aggregate(name, args.len()) => {
            let value = if order_by.is_empty() {
                aggregate(name, args, *distinct, rows, source, outer, pager)?
            } else {
                let ordered =
                    filtered_and_ordered_rows(rows, None, order_by, source, outer, pager)?;
                aggregate(name, args, *distinct, &ordered, source, outer, pager)?
            };
            Expr::Literal(value_to_literal(value))
        }
        Expr::Filter { function, filter } => {
            if let Some(aggregate) = find_aggregate(filter) {
                return Err(Error::Message(format!(
                    "misuse of aggregate function {aggregate}()"
                )));
            }
            let Expr::Function {
                name,
                args,
                distinct,
                order_by,
            } = &**function
            else {
                return Err(Error::Unsupported("FILTER on non-window aggregates"));
            };
            let ordered =
                filtered_and_ordered_rows(rows, Some(filter), order_by, source, outer, pager)?;
            Expr::Literal(value_to_literal(aggregate(
                name, args, *distinct, &ordered, source, outer, pager,
            )?))
        }
        Expr::Function {
            name,
            args,
            distinct,
            order_by,
        } => Expr::Function {
            name: name.clone(),
            args: args
                .iter()
                .map(|arg| substitute_aggregates(arg, rows, source, outer, pager))
                .collect::<Result<_>>()?,
            distinct: *distinct,
            order_by: order_by.clone(),
        },
        Expr::Like {
            expr,
            pattern,
            escape,
        } => Expr::Like {
            expr: Box::new(substitute_aggregates(expr, rows, source, outer, pager)?),
            pattern: Box::new(substitute_aggregates(pattern, rows, source, outer, pager)?),
            escape: escape
                .as_ref()
                .map(|escape| {
                    substitute_aggregates(escape, rows, source, outer, pager).map(Box::new)
                })
                .transpose()?,
        },
        Expr::Unary { op, expr } => Expr::Unary {
            op: *op,
            expr: Box::new(substitute_aggregates(expr, rows, source, outer, pager)?),
        },
        Expr::Binary { left, op, right } => Expr::Binary {
            left: Box::new(substitute_aggregates(left, rows, source, outer, pager)?),
            op: *op,
            right: Box::new(substitute_aggregates(right, rows, source, outer, pager)?),
        },
        Expr::Between {
            expr,
            low,
            high,
            not,
        } => Expr::Between {
            expr: Box::new(substitute_aggregates(expr, rows, source, outer, pager)?),
            low: Box::new(substitute_aggregates(low, rows, source, outer, pager)?),
            high: Box::new(substitute_aggregates(high, rows, source, outer, pager)?),
            not: *not,
        },
        Expr::Row(items) => Expr::Row(
            items
                .iter()
                .map(|item| substitute_aggregates(item, rows, source, outer, pager))
                .collect::<Result<_>>()?,
        ),
        Expr::InList { expr, list, not } => Expr::InList {
            expr: Box::new(substitute_aggregates(expr, rows, source, outer, pager)?),
            list: list
                .iter()
                .map(|item| substitute_aggregates(item, rows, source, outer, pager))
                .collect::<Result<_>>()?,
            not: *not,
        },
        Expr::Parenthesized(expr) => Expr::Parenthesized(Box::new(substitute_aggregates(
            expr, rows, source, outer, pager,
        )?)),
        Expr::Collate { expr, collation } => Expr::Collate {
            expr: Box::new(substitute_aggregates(expr, rows, source, outer, pager)?),
            collation: collation.clone(),
        },
        Expr::Cast { expr, type_name } => Expr::Cast {
            expr: Box::new(substitute_aggregates(expr, rows, source, outer, pager)?),
            type_name: type_name.clone(),
        },
        Expr::Case {
            base,
            whens,
            else_expr,
        } => Expr::Case {
            base: base
                .as_ref()
                .map(|base| substitute_aggregates(base, rows, source, outer, pager).map(Box::new))
                .transpose()?,
            whens: whens
                .iter()
                .map(|(when, then)| {
                    Ok((
                        substitute_aggregates(when, rows, source, outer, pager)?,
                        substitute_aggregates(then, rows, source, outer, pager)?,
                    ))
                })
                .collect::<Result<_>>()?,
            else_expr: else_expr
                .as_ref()
                .map(|expr| substitute_aggregates(expr, rows, source, outer, pager).map(Box::new))
                .transpose()?,
        },
        Expr::Subquery(select) => Expr::Subquery(select.clone()),
        Expr::Exists { subquery, not } => Expr::Exists {
            subquery: subquery.clone(),
            not: *not,
        },
        Expr::InSubquery {
            expr,
            subquery,
            not,
        } => Expr::InSubquery {
            expr: Box::new(substitute_aggregates(expr, rows, source, outer, pager)?),
            subquery: subquery.clone(),
            not: *not,
        },
        Expr::InTable {
            expr,
            table,
            function_args,
            not,
        } => Expr::InTable {
            expr: Box::new(substitute_aggregates(expr, rows, source, outer, pager)?),
            table: table.clone(),
            function_args: function_args
                .as_ref()
                .map(|args| {
                    args.iter()
                        .map(|arg| substitute_aggregates(arg, rows, source, outer, pager))
                        .collect::<Result<Vec<_>>>()
                })
                .transpose()?,
            not: *not,
        },
        Expr::Raise { action, message } => Expr::Raise {
            action: *action,
            message: message
                .as_ref()
                .map(|message| {
                    substitute_aggregates(message, rows, source, outer, pager).map(Box::new)
                })
                .transpose()?,
        },
        Expr::Window {
            function,
            filter,
            window,
        } => {
            let mut window = window.clone();
            for expr in &mut window.partition_by {
                *expr = substitute_aggregates(expr, rows, source, outer, pager)?;
            }
            for term in &mut window.order_by {
                term.expr = substitute_aggregates(&term.expr, rows, source, outer, pager)?;
            }
            if let Some(frame) = &mut window.frame {
                for bound in [&mut frame.start, &mut frame.end] {
                    match bound {
                        FrameBound::Preceding(expr) | FrameBound::Following(expr) => {
                            **expr = substitute_aggregates(expr, rows, source, outer, pager)?;
                        }
                        FrameBound::UnboundedPreceding
                        | FrameBound::CurrentRow
                        | FrameBound::UnboundedFollowing => {}
                    }
                }
            }
            Expr::Window {
                function: Box::new(substitute_aggregates(function, rows, source, outer, pager)?),
                filter: filter
                    .as_ref()
                    .map(|filter| {
                        substitute_aggregates(filter, rows, source, outer, pager).map(Box::new)
                    })
                    .transpose()?,
                window,
            }
        }
    })
}

pub(in crate::exec) fn value_to_literal(value: Value) -> Literal {
    match value {
        Value::Null => Literal::Null,
        Value::Integer(value) => Literal::Integer(value),
        Value::Real(value) => Literal::Real(value),
        Value::Text(value) => Literal::Text(value),
        Value::Blob(value) => Literal::Blob(value),
    }
}

#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn aggregate(
    name: &str,
    args: &[Expr],
    distinct: bool,
    rows: &[&SourceRow],
    source: &Source,
    outer: Option<&RowContext<'_>>,
    pager: &mut Pager,
) -> Result<Value> {
    let lower = name.to_ascii_lowercase();

    if lower == "count" && args.is_empty() && !distinct {
        // `count()` without arguments counts the rows, like `count(*)`.
        return Ok(Value::Integer(rows.len() as i64));
    }
    if lower == "count"
        && args.len() == 1
        && matches!(&args[0], Expr::Column { table: None, name } if name == "*")
    {
        return Ok(Value::Integer(rows.len() as i64));
    }
    if lower == "zipfile" {
        let mut accumulator = Accumulator::new(name, None)?;
        for row in rows {
            let scope = row_scope(&source.tables, row);
            let context = RowContext::nested(&scope, outer);
            let mut hooks = ExecutorHooks { pager: &mut *pager };
            let mut values = Vec::with_capacity(args.len());
            for arg in args {
                values.push(eval::eval_with(arg, &context, &mut hooks)?);
            }
            accumulator.step_values(&values);
        }
        return accumulator.finish();
    }
    if distinct && args.len() != 1 {
        return Err(Error::Message(
            "DISTINCT aggregates must have exactly one argument".to_owned(),
        ));
    }
    // Aggregates whose second argument is meaningful per row: the separator of
    // `group_concat`/`string_agg`, the fraction of the percentile family and
    // the key of `json_group_object`.
    let two_argument = matches!(
        lower.as_str(),
        "group_concat"
            | "string_agg"
            | "sha3_agg"
            | "percentile"
            | "percentile_cont"
            | "percentile_disc"
            | "json_group_object"
            | "jsonb_group_object"
    );
    if args.len() != 1 && !(two_argument && args.len() == 2) {
        return Err(Error::FunctionArity(name.to_owned()));
    }
    if lower == "string_agg" && args.len() != 2 {
        return Err(Error::FunctionArity(name.to_owned()));
    }

    let collation = scope_collation(&args[0], &source.tables, outer);
    let encoding = pager.header().text_encoding;
    let has_merged = source
        .tables
        .iter()
        .any(|table| table.merged.iter().any(Option::is_some));
    let mut scope: Vec<TableRow<'_>> = Vec::with_capacity(source.tables.len());

    if two_argument && args.len() == 2 {
        let mut accumulator = Accumulator::new(name, None)?;
        for row in rows {
            fill_row_scope(&mut scope, &source.tables, row, has_merged);
            let context = RowContext::nested(&scope, outer);
            let mut hooks = ExecutorHooks { pager: &mut *pager };
            let first = eval::eval_with(&args[0], &context, &mut hooks)?;
            let second = eval::eval_with(&args[1], &context, &mut hooks)?;
            accumulator.step_pair(&first, &second);
        }
        return accumulator.finish();
    }

    // Fast path: a plain aggregate over a direct column (or rowid) reads the
    // value straight from the source row, skipping scope construction and
    // expression evaluation for every row.
    if !distinct
        && lower == "count"
        && let Some(direct) = compile_direct_value(&args[0], &source.tables)
    {
        let mut count = 0i64;
        match direct {
            DirectValue::Column(index) => {
                for row in rows {
                    if row
                        .values
                        .get(index)
                        .is_some_and(|value| !value.is_null())
                    {
                        count += 1;
                    }
                }
            }
            DirectValue::RowId(table) => {
                for row in rows {
                    if row.rowids.get(table).copied().flatten().is_some() {
                        count += 1;
                    }
                }
            }
        }
        return Ok(Value::Integer(count));
    }

    if !distinct
        && let Some(direct) = compile_direct_value(&args[0], &source.tables)
    {
        let mut accumulator = Accumulator::new(name, None)?.with_collation(collation);
        match direct {
            DirectValue::Column(index) => {
                for row in rows {
                    let value = row.values.get(index).unwrap_or(&NULL_VALUE);
                    accumulator.step(value);
                }
            }
            DirectValue::RowId(table) => {
                for row in rows {
                    let value = row
                        .rowids
                        .get(table)
                        .copied()
                        .flatten()
                        .map_or(Value::Null, Value::Integer);
                    accumulator.step(&value);
                }
            }
        }
        return accumulator.finish();
    }

    if !distinct {
        let mut accumulator = Accumulator::new(name, None)?.with_collation(collation);
        for row in rows {
            fill_row_scope(&mut scope, &source.tables, row, has_merged);
            let context = RowContext::nested(&scope, outer);
            let mut hooks = ExecutorHooks { pager: &mut *pager };
            let value = eval::eval_with(&args[0], &context, &mut hooks)?;
            accumulator.step(&value);
        }
        return accumulator.finish();
    }

    let mut values = Vec::with_capacity(rows.len());
    for row in rows {
        fill_row_scope(&mut scope, &source.tables, row, has_merged);
        let context = RowContext::nested(&scope, outer);
        let mut hooks = ExecutorHooks { pager: &mut *pager };
        values.push(eval::eval_with(&args[0], &context, &mut hooks)?);
    }

    let mut unique: Vec<Value> = Vec::with_capacity(values.len());
    for value in values {
        if !unique.iter().any(|seen| {
            seen.sort_cmp_with_encoding(&value, collation, encoding) == Ordering::Equal
        }) {
            unique.push(value);
        }
    }

    let mut accumulator = Accumulator::new(name, None)?.with_collation(collation);
    for value in &unique {
        accumulator.step(value);
    }
    accumulator.finish()
}

/// Rows of a group kept by an aggregate `FILTER` and sorted by its `ORDER BY`.
fn filtered_and_ordered_rows<'a>(
    rows: &[&'a SourceRow],
    filter: Option<&Expr>,
    order_by: &[OrderTerm],
    source: &Source,
    outer: Option<&RowContext<'_>>,
    pager: &mut Pager,
) -> Result<Vec<&'a SourceRow>> {
    let has_merged = source
        .tables
        .iter()
        .any(|table| table.merged.iter().any(Option::is_some));
    let filtered: Option<Vec<&'a SourceRow>> = if let Some(filter) = filter {
        let mut kept = Vec::with_capacity(rows.len());
        let mut scope: Vec<TableRow<'_>> = Vec::with_capacity(source.tables.len());
        for row in rows {
            fill_row_scope(&mut scope, &source.tables, row, has_merged);
            let context = RowContext::nested(&scope, outer);
            let mut hooks = ExecutorHooks { pager: &mut *pager };
            if eval::is_truthy(&eval::eval_with(filter, &context, &mut hooks)?) {
                kept.push(*row);
            }
        }
        Some(kept)
    } else {
        None
    };
    if order_by.is_empty() {
        return Ok(match filtered {
            Some(kept) => kept,
            None => rows.to_vec(),
        });
    }
    // Avoid copying the row slice when no filter was given and rows are only
    // being sorted.
    let candidates: &[&'a SourceRow] = match &filtered {
        Some(kept) => kept,
        None => rows,
    };
    let encoding = pager.header().text_encoding;
    let collations: Vec<Collation> = order_by
        .iter()
        .map(|term| scope_collation(&term.expr, &source.tables, outer))
        .collect();
    let mut keyed: Vec<(Vec<Value>, &'a SourceRow)> = Vec::with_capacity(candidates.len());
    let mut scope: Vec<TableRow<'_>> = Vec::with_capacity(source.tables.len());
    for &row in candidates {
        fill_row_scope(&mut scope, &source.tables, row, has_merged);
        let context = RowContext::nested(&scope, outer);
        let mut keys = Vec::with_capacity(order_by.len());
        for term in order_by {
            let mut hooks = ExecutorHooks { pager: &mut *pager };
            let value = eval::eval_with(&term.expr, &context, &mut hooks)?;
            keys.push(value);
        }
        keyed.push((keys, row));
    }
    keyed.sort_by(|(left, _), (right, _)| {
        for (index, term) in order_by.iter().enumerate() {
            let left_value = &left[index];
            let right_value = &right[index];
            if let Some(nulls) = term.nulls {
                let left_null = left_value.is_null();
                let right_null = right_value.is_null();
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
            let ordering =
                left_value.sort_cmp_with_encoding(right_value, collations[index], encoding);
            let ordering = if term.descending {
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
    Ok(keyed.into_iter().map(|(_, row)| row).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::hash_map::DefaultHasher;

    fn hash_of<T: Hash>(value: &T) -> u64 {
        let mut hasher = DefaultHasher::new();
        value.hash(&mut hasher);
        hasher.finish()
    }

    #[test]
    fn group_key_hashes_match_hash_values_with_for_all_value_variants() {
        let values = [
            Value::Null,
            Value::Integer(0),
            Value::Integer(-1),
            Value::Integer(7),
            Value::Integer(i64::MIN),
            Value::Integer(i64::MAX),
            Value::Real(0.0),
            Value::Real(-0.0),
            Value::Real(-1.5),
            Value::Real(f64::INFINITY),
            Value::Real(f64::NEG_INFINITY),
            Value::Real(f64::NAN),
            Value::Text(String::new()),
            Value::Text("A".to_owned()),
            Value::Text("a".to_owned()),
            Value::Text("a ".to_owned()),
            Value::Text("é".to_owned()),
            Value::Blob(Vec::new()),
            Value::Blob(vec![0, 1]),
            Value::Blob(vec![0, 1, 2]),
        ];
        let collations = [
            Collation::Binary,
            Collation::NoCase,
            Collation::RTrim,
            Collation::Decimal,
            Collation::Uint,
            Collation::Custom(7),
        ];
        let encodings = [
            TextEncoding::Utf8,
            TextEncoding::Utf16Le,
            TextEncoding::Utf16Be,
        ];
        for value in &values {
            for collation in collations {
                let expected = hash_values_with(
                    std::slice::from_ref(value),
                    std::slice::from_ref(&collation),
                );
                for encoding in encodings {
                    let single = SingleGroupKey {
                        value: value.clone(),
                        collation,
                        encoding,
                    };
                    assert_eq!(
                        hash_of(&single),
                        expected,
                        "single value={value:?} collation={collation:?} encoding={encoding:?}"
                    );
                    let multi = MultiGroupKey {
                        values: vec![value.clone()],
                        collations: std::slice::from_ref(&collation),
                        encoding,
                    };
                    assert_eq!(
                        hash_of(&multi),
                        expected,
                        "multi value={value:?} collation={collation:?} encoding={encoding:?}"
                    );
                }
            }
        }
        for left in &values {
            for right in &values {
                for left_collation in collations {
                    for right_collation in collations {
                        let values = [left.clone(), right.clone()];
                        let collations = [left_collation, right_collation];
                        let expected = hash_values_with(&values, &collations);
                        let multi = MultiGroupKey {
                            values: values.to_vec(),
                            collations: &collations,
                            encoding: TextEncoding::Utf8,
                        };
                        assert_eq!(
                            hash_of(&multi),
                            expected,
                            "multi values={values:?} collations={collations:?}"
                        );
                    }
                }
            }
        }
    }
}
