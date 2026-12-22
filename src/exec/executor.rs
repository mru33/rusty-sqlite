//! Query execution: scans, filtering, sorting, projection and limits for
//! single-table SELECTs, plus INSERT and CREATE TABLE.

use std::cmp::Ordering;

use crate::{
    error::{Error, Result},
    sql::{
        ast::{
            BinaryOp, Compound, CompoundOp, CreateIndex, CreateTable, Delete, DropTable, Expr,
            Insert, JoinKind, Literal, Select, SelectItem, Statement, TableDef, TableRef, Update,
        },
        parser,
    },
    storage::{
        btree::{self, IndexCursor},
        btree_write,
        btree_write::BtreeWriter,
        free,
        pager::Pager,
        record,
        record::Value,
        schema, table,
    },
};

use super::eval::{self, RowContext, TableRow};

/// The result of a query.
#[derive(Debug, Clone, PartialEq)]
pub struct QueryResult {
    /// Output column names.
    pub columns: Vec<String>,
    /// Output rows.
    pub rows: Vec<Vec<Value>>,
}

/// Executes a single SQL statement.
pub fn execute(pager: &mut Pager, sql: &str) -> Result<QueryResult> {
    match parser::parse_statement(sql)? {
        Statement::Select(select) => execute_select(pager, &select),
        Statement::Compound(compound) => execute_compound(pager, &compound),
        Statement::Insert(insert) => {
            execute_insert(pager, &insert)?;
            Ok(QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            })
        }
        Statement::CreateTable(create) => {
            execute_create_table(pager, &create)?;
            Ok(QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            })
        }
        Statement::CreateIndex(create) => {
            execute_create_index(pager, &create)?;
            Ok(QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            })
        }
        Statement::DropTable(drop_table) => {
            execute_drop_table(pager, &drop_table)?;
            Ok(QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            })
        }
        Statement::Update(update) => {
            execute_update(pager, &update)?;
            Ok(QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            })
        }
        Statement::Delete(delete) => {
            execute_delete(pager, &delete)?;
            Ok(QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            })
        }
        Statement::Begin => {
            pager.begin()?;
            Ok(QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            })
        }
        Statement::Commit => {
            pager.commit_transaction()?;
            Ok(QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            })
        }
        Statement::Rollback => {
            pager.rollback()?;
            Ok(QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            })
        }
    }
}

struct Source {
    tables: Vec<SourceTable>,
    rows: Vec<SourceRow>,
}

struct SourceTable {
    name: String,
    columns: Vec<String>,
}

struct SourceRow {
    values: Vec<Value>,
    rowids: Vec<i64>,
}

/// Combined column count across all source tables.
fn column_count(tables: &[SourceTable]) -> usize {
    tables.iter().map(|table| table.columns.len()).sum()
}

/// Builds the per-table slices an expression is evaluated against.
fn row_scope<'a>(tables: &'a [SourceTable], row: &'a SourceRow) -> Vec<TableRow<'a>> {
    let mut scope = Vec::with_capacity(tables.len());
    let mut offset = 0;
    for (index, table) in tables.iter().enumerate() {
        let width = table.columns.len();
        scope.push(TableRow {
            name: &table.name,
            columns: &table.columns,
            values: row.values.get(offset..offset + width).unwrap_or(&[]),
            rowid: row.rowids.get(index).copied().unwrap_or(0),
        });
        offset += width;
    }
    scope
}

fn execute_select(pager: &mut Pager, select: &Select) -> Result<QueryResult> {
    let mut source = load_from(pager, &select.from, select.filter.as_ref())?;

    if let Some(filter) = &select.filter {
        let mut kept = Vec::with_capacity(source.rows.len());
        for row in source.rows.drain(..) {
            let keep = {
                let scope = row_scope(&source.tables, &row);
                let context = RowContext { tables: &scope };
                eval::is_truthy(&eval::eval(filter, &context)?)
            };
            if keep {
                kept.push(row);
            }
        }
        source.rows = kept;
    }

    let order_terms = select
        .order_by
        .iter()
        .map(|term| Ok((resolve_order_expr(&term.expr, select)?, term.descending)))
        .collect::<Result<Vec<_>>>()?;
    let group_by = select
        .group_by
        .iter()
        .map(|expr| resolve_order_expr(expr, select))
        .collect::<Result<Vec<_>>>()?;
    let columns = output_columns(&source, select)?;

    let mut rows: Vec<(Vec<Value>, Vec<Value>)> = Vec::new();
    if is_aggregate_query(select, &order_terms) {
        for group in group_indices(&source, &group_by)? {
            let group_rows: Vec<&SourceRow> =
                group.iter().map(|&index| &source.rows[index]).collect();
            if let Some(having) = &select.having
                && !eval::is_truthy(&eval_group(having, &group_rows, &source)?)
            {
                continue;
            }
            let order_keys = order_terms
                .iter()
                .map(|(expr, _)| eval_group(expr, &group_rows, &source))
                .collect::<Result<Vec<_>>>()?;
            let mut projected = Vec::new();
            for item in &select.items {
                match item {
                    SelectItem::Wildcard => match group_rows.first() {
                        Some(row) => projected.extend(row.values.iter().cloned()),
                        None => {
                            projected.extend(std::iter::repeat_n(
                                Value::Null,
                                column_count(&source.tables),
                            ));
                        }
                    },
                    SelectItem::Expr { expr, .. } => {
                        projected.push(eval_group(expr, &group_rows, &source)?);
                    }
                }
            }
            rows.push((order_keys, projected));
        }
    } else {
        for row in &source.rows {
            let scope = row_scope(&source.tables, row);
            let context = RowContext { tables: &scope };
            let order_keys = order_terms
                .iter()
                .map(|(expr, _)| eval::eval(expr, &context))
                .collect::<Result<Vec<_>>>()?;
            let mut projected = Vec::new();
            for item in &select.items {
                match item {
                    SelectItem::Wildcard => projected.extend(row.values.iter().cloned()),
                    SelectItem::Expr { expr, .. } => projected.push(eval::eval(expr, &context)?),
                }
            }
            rows.push((order_keys, projected));
        }
    }

    sort_rows_by_keys(&mut rows, &order_terms);
    if select.distinct {
        rows = dedupe(rows);
    }

    let (limit, offset) = row_limits(select)?;
    let rows = rows
        .into_iter()
        .skip(offset)
        .take(limit.unwrap_or(usize::MAX))
        .map(|(_, row)| row)
        .collect();
    Ok(QueryResult { columns, rows })
}

fn execute_compound(pager: &mut Pager, compound: &Compound) -> Result<QueryResult> {
    let mut result = execute_select(pager, &compound.parts[0])?;
    for (op, part) in compound.ops.iter().zip(&compound.parts[1..]) {
        let next = execute_select(pager, part)?;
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
            ));
        }
        result.rows.sort_by(|left, right| {
            for (index, descending) in &terms {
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

    let (limit, offset) = compound_limits(compound)?;
    result.rows = result
        .rows
        .into_iter()
        .skip(offset)
        .take(limit.unwrap_or(usize::MAX))
        .collect();
    Ok(result)
}

fn compound_op_name(op: CompoundOp) -> &'static str {
    match op {
        CompoundOp::Union => "UNION",
        CompoundOp::UnionAll => "UNION ALL",
        CompoundOp::Intersect => "INTERSECT",
        CompoundOp::Except => "EXCEPT",
    }
}

fn order_column_index(expr: &Expr, columns: &[String]) -> Result<usize> {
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

fn compound_limits(compound: &Compound) -> Result<(Option<usize>, usize)> {
    let limit = match &compound.limit {
        Some(expr) => limit_value(&eval_constant(expr)?),
        None => None,
    };
    let offset = match &compound.offset {
        Some(expr) => offset_value(&eval_constant(expr)?).unwrap_or(0),
        None => 0,
    };
    Ok((limit, offset))
}

fn rows_equal(left: &[Value], right: &[Value]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(a, b)| a.sort_cmp(b) == Ordering::Equal)
}

fn dedupe_values(rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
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

/// Output column names, expanding wildcards.
fn output_columns(source: &Source, select: &Select) -> Result<Vec<String>> {
    let mut columns = Vec::new();
    for item in &select.items {
        match item {
            SelectItem::Wildcard => {
                if source.tables.is_empty() {
                    return Err(Error::Syntax {
                        message: "no tables specified".to_owned(),
                        offset: 0,
                    });
                }
                for table in &source.tables {
                    columns.extend(table.columns.iter().cloned());
                }
            }
            SelectItem::Expr { expr, alias } => {
                columns.push(alias.clone().unwrap_or_else(|| expr.to_string()));
            }
        }
    }
    Ok(columns)
}

struct TableInfo {
    name: String,
    root: u32,
    columns: Vec<String>,
    alias_indices: Vec<usize>,
    indexes: Vec<IndexInfo>,
}

fn table_info(pager: &mut Pager, table_ref: &TableRef) -> Result<TableInfo> {
    let entries = schema::load(pager)?;
    let entry = entries
        .iter()
        .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(&table_ref.name))
        .ok_or_else(|| Error::TableNotFound(table_ref.name.clone()))?;

    let sql = entry
        .sql
        .as_deref()
        .ok_or(Error::Unsupported("virtual tables"))?;
    let def = parser::parse_table_def(sql)?;
    if def.without_rowid {
        return Err(Error::Unsupported("WITHOUT ROWID tables"));
    }

    let columns: Vec<String> = def
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();
    let alias_indices: Vec<usize> = def
        .columns
        .iter()
        .enumerate()
        .filter(|(_, column)| column.rowid_alias)
        .map(|(index, _)| index)
        .collect();
    let indexes = readable_indexes(&entries, &table_ref.name, &def);

    Ok(TableInfo {
        name: table_ref
            .alias
            .clone()
            .unwrap_or_else(|| table_ref.name.clone()),
        root: entry.root_page,
        columns,
        alias_indices,
        indexes,
    })
}

fn scan_table(pager: &mut Pager, info: &TableInfo, filter: Option<&Expr>) -> Result<Source> {
    let scanned =
        match filter.and_then(|filter| equality_probe(filter, &info.columns, &info.indexes)) {
            Some((index, probe)) => index_lookup(pager, index, &probe, info.root)?,
            None => table::scan(pager, info.root)?,
        };

    let mut rows = Vec::with_capacity(scanned.len());
    for (rowid, mut values) in scanned {
        values.resize(info.columns.len(), Value::Null);
        for &index in &info.alias_indices {
            values[index] = Value::Integer(rowid);
        }
        rows.push(SourceRow {
            values,
            rowids: vec![rowid],
        });
    }

    Ok(Source {
        tables: vec![SourceTable {
            name: info.name.clone(),
            columns: info.columns.clone(),
        }],
        rows,
    })
}

fn load_table(pager: &mut Pager, table_ref: &TableRef, filter: Option<&Expr>) -> Result<Source> {
    let info = table_info(pager, table_ref)?;
    scan_table(pager, &info, filter)
}

/// How the right side of a join can be probed.
#[derive(Clone)]
enum Lookup {
    Rowid,
    Index(IndexInfo),
}

fn lookup_kind(info: &TableInfo, column_index: usize) -> Option<Lookup> {
    if info.alias_indices.contains(&column_index) {
        return Some(Lookup::Rowid);
    }
    info.indexes
        .iter()
        .find(|index| index.column_indices.first() == Some(&column_index))
        .cloned()
        .map(Lookup::Index)
}

/// Matches `ON left_expr = right.column` against the table being joined.
fn join_equality<'a>(on: Option<&'a Expr>, info: &TableInfo) -> Option<(&'a Expr, usize)> {
    let Some(Expr::Binary {
        left,
        op: BinaryOp::Eq,
        right,
    }) = on
    else {
        return None;
    };
    if let Expr::Column { table, name } = &**left
        && let Some(index) = resolve_right_column(info, table.as_deref(), name)
    {
        return Some((right, index));
    }
    if let Expr::Column { table, name } = &**right
        && let Some(index) = resolve_right_column(info, table.as_deref(), name)
    {
        return Some((left, index));
    }
    None
}

fn resolve_right_column(info: &TableInfo, table: Option<&str>, name: &str) -> Option<usize> {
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
fn join_with_lookup(
    pager: &mut Pager,
    mut left: Source,
    info: &TableInfo,
    lookup: &Lookup,
    left_expr: &Expr,
    is_left_join: bool,
) -> Result<Source> {
    let right_width = info.columns.len();
    let mut rows = Vec::new();

    for left_row in &left.rows {
        let scope = row_scope(&left.tables, left_row);
        let context = RowContext { tables: &scope };
        let key = eval::eval(left_expr, &context)?;

        let matches = match lookup {
            Lookup::Rowid => match key {
                Value::Integer(rowid) => match table::lookup(pager, info.root, rowid)? {
                    Some(values) => vec![(rowid, values)],
                    None => Vec::new(),
                },
                _ => Vec::new(),
            },
            Lookup::Index(index) => index_lookup(pager, index, &key, info.root)?,
        };

        if matches.is_empty() {
            if is_left_join {
                let mut values = left_row.values.clone();
                values.extend(std::iter::repeat_n(Value::Null, right_width));
                let mut rowids = left_row.rowids.clone();
                rowids.push(0);
                rows.push(SourceRow { values, rowids });
            }
            continue;
        }

        for (rowid, mut right_values) in matches {
            right_values.resize(right_width, Value::Null);
            for &index in &info.alias_indices {
                right_values[index] = Value::Integer(rowid);
            }
            let mut values = left_row.values.clone();
            values.extend(right_values);
            let mut rowids = left_row.rowids.clone();
            rowids.push(rowid);
            rows.push(SourceRow { values, rowids });
        }
    }

    left.tables.push(SourceTable {
        name: info.name.clone(),
        columns: info.columns.clone(),
    });
    left.rows = rows;
    Ok(left)
}

/// Loads the FROM clause, joining tables left to right.
fn load_from(pager: &mut Pager, from: &[TableRef], filter: Option<&Expr>) -> Result<Source> {
    if from.is_empty() {
        return Ok(Source {
            tables: Vec::new(),
            rows: vec![SourceRow {
                values: Vec::new(),
                rowids: Vec::new(),
            }],
        });
    }
    if from.len() == 1 {
        return load_table(pager, &from[0], filter);
    }

    let mut source = Source {
        tables: Vec::new(),
        rows: vec![SourceRow {
            values: Vec::new(),
            rowids: Vec::new(),
        }],
    };
    for table_ref in from {
        let info = table_info(pager, table_ref)?;
        if source.tables.is_empty() {
            source = scan_table(pager, &info, None)?;
            continue;
        }
        if let Some((left_expr, column_index)) = join_equality(table_ref.on.as_ref(), &info)
            && let Some(lookup) = lookup_kind(&info, column_index)
        {
            source = join_with_lookup(
                pager,
                source,
                &info,
                &lookup,
                left_expr,
                table_ref.join == JoinKind::Left,
            )?;
            continue;
        }
        let right = scan_table(pager, &info, None)?;
        source = join(source, right, table_ref)?;
    }
    Ok(source)
}

/// Nested-loop join of `right` into `left`.
fn join(mut left: Source, right: Source, table_ref: &TableRef) -> Result<Source> {
    let right_table = right
        .tables
        .into_iter()
        .next()
        .ok_or(Error::InvalidDatabase("join without a table"))?;
    let right_width = right_table.columns.len();
    let mut tables = left.tables;
    tables.push(right_table);

    let mut rows = Vec::new();
    for left_row in &left.rows {
        let mut matched = false;
        for right_row in &right.rows {
            let mut values = left_row.values.clone();
            values.extend(right_row.values.iter().cloned());
            let mut rowids = left_row.rowids.clone();
            rowids.extend(right_row.rowids.iter().copied());
            let candidate = SourceRow { values, rowids };

            if let Some(on) = &table_ref.on {
                let scope = row_scope(&tables, &candidate);
                let context = RowContext { tables: &scope };
                if !eval::is_truthy(&eval::eval(on, &context)?) {
                    continue;
                }
            }
            matched = true;
            rows.push(candidate);
        }
        if !matched && table_ref.join == JoinKind::Left {
            let mut values = left_row.values.clone();
            values.extend(std::iter::repeat_n(Value::Null, right_width));
            let mut rowids = left_row.rowids.clone();
            rowids.push(0);
            rows.push(SourceRow { values, rowids });
        }
    }

    left.tables = tables;
    left.rows = rows;
    Ok(left)
}

/// Builds index metadata for indexes we can parse and safely use.
fn readable_indexes(
    entries: &[schema::SchemaEntry],
    table_name: &str,
    def: &TableDef,
) -> Vec<IndexInfo> {
    let mut indexes = Vec::new();
    for entry in entries
        .iter()
        .filter(|entry| entry.kind == "index" && entry.table_name.eq_ignore_ascii_case(table_name))
    {
        let Some(sql) = entry.sql.as_deref() else {
            continue;
        };
        let Ok(create) = parser::parse_index_def(sql) else {
            continue;
        };
        if create.unique {
            continue;
        }
        let mut column_indices = Vec::with_capacity(create.columns.len());
        let mut resolved = true;
        for name in &create.columns {
            if let Some(index) = def
                .columns
                .iter()
                .position(|column| column.name.eq_ignore_ascii_case(name))
            {
                column_indices.push(index);
            } else {
                resolved = false;
                break;
            }
        }
        if resolved {
            indexes.push(IndexInfo {
                root: entry.root_page,
                column_indices,
            });
        }
    }
    indexes
}

/// Matches `column = constant` against the first column of an index.
fn equality_probe<'a>(
    filter: &Expr,
    columns: &[String],
    indexes: &'a [IndexInfo],
) -> Option<(&'a IndexInfo, Value)> {
    let Expr::Binary {
        left,
        op: BinaryOp::Eq,
        right,
    } = filter
    else {
        return None;
    };
    let (column, value_expr) = if let Expr::Column { name, .. } = &**left {
        (name, &**right)
    } else if let Expr::Column { name, .. } = &**right {
        (name, &**left)
    } else {
        return None;
    };
    let value = eval_constant(value_expr).ok()?;
    let column_index = columns
        .iter()
        .position(|candidate| candidate.eq_ignore_ascii_case(column))?;
    let index = indexes
        .iter()
        .find(|index| index.column_indices.first() == Some(&column_index))?;
    Some((index, value))
}

/// Fetches table rows through an index equality probe.
fn index_lookup(
    pager: &mut Pager,
    index: &IndexInfo,
    probe: &Value,
    table_root: u32,
) -> Result<Vec<(i64, Vec<Value>)>> {
    let mut rowids = Vec::new();
    {
        let mut cursor = IndexCursor::seek(pager, index.root, std::slice::from_ref(probe))?;
        while let Some(entry) = cursor.next_row() {
            let values = record::parse(&entry?)?;
            let matches = values
                .first()
                .is_some_and(|value| value.compare(probe) == Some(Ordering::Equal));
            if !matches {
                break;
            }
            match values.last() {
                Some(Value::Integer(rowid)) => rowids.push(*rowid),
                _ => return Err(Error::InvalidDatabase("index entry without a rowid")),
            }
        }
    }

    let mut rows = Vec::with_capacity(rowids.len());
    for rowid in rowids {
        if let Some(values) = table::lookup(pager, table_root, rowid)? {
            rows.push((rowid, values));
        }
    }
    Ok(rows)
}

fn sort_rows_by_keys(rows: &mut [(Vec<Value>, Vec<Value>)], terms: &[(Expr, bool)]) {
    rows.sort_by(|(left, _), (right, _)| {
        for (index, (_, descending)) in terms.iter().enumerate() {
            let ordering = left[index].sort_cmp(&right[index]);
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

/// Resolves ORDER BY aliases and ordinals to the underlying expressions.
fn resolve_order_expr(expr: &Expr, select: &Select) -> Result<Expr> {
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
            SelectItem::Wildcard => Err(Error::Unsupported("ORDER BY on a wildcard column")),
        };
    }
    Ok(expr.clone())
}

fn is_aggregate_query(select: &Select, order_terms: &[(Expr, bool)]) -> bool {
    !select.group_by.is_empty()
        || select.having.is_some()
        || select
            .items
            .iter()
            .any(|item| matches!(item, SelectItem::Expr { expr, .. } if contains_aggregate(expr)))
        || order_terms.iter().any(|(expr, _)| contains_aggregate(expr))
}

fn contains_aggregate(expr: &Expr) -> bool {
    match expr {
        Expr::Function { name, args } => {
            eval::is_aggregate(name, args.len()) || args.iter().any(contains_aggregate)
        }
        Expr::Unary { expr, .. } | Expr::Parenthesized(expr) => contains_aggregate(expr),
        Expr::Binary { left, right, .. } => contains_aggregate(left) || contains_aggregate(right),
        Expr::Between {
            expr, low, high, ..
        } => contains_aggregate(expr) || contains_aggregate(low) || contains_aggregate(high),
        Expr::InList { expr, list, .. } => {
            contains_aggregate(expr) || list.iter().any(contains_aggregate)
        }
        Expr::Literal(_) | Expr::Column { .. } => false,
    }
}

/// Row indexes grouped by the GROUP BY keys, in first-seen order.
/// Without GROUP BY there is a single group, even when it is empty.
fn group_indices(source: &Source, group_by: &[Expr]) -> Result<Vec<Vec<usize>>> {
    if group_by.is_empty() {
        return Ok(vec![(0..source.rows.len()).collect()]);
    }
    let mut groups: Vec<(Vec<Value>, Vec<usize>)> = Vec::new();
    for (index, row) in source.rows.iter().enumerate() {
        let scope = row_scope(&source.tables, row);
        let context = RowContext { tables: &scope };
        let key = group_by
            .iter()
            .map(|expr| eval::eval(expr, &context))
            .collect::<Result<Vec<_>>>()?;
        if let Some((_, indices)) = groups
            .iter_mut()
            .find(|(existing, _)| values_equal(existing, &key))
        {
            indices.push(index);
        } else {
            groups.push((key, vec![index]));
        }
    }
    Ok(groups.into_iter().map(|(_, indices)| indices).collect())
}

fn values_equal(left: &[Value], right: &[Value]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(a, b)| a.sort_cmp(b) == Ordering::Equal)
}

/// Evaluates an expression that may contain aggregate functions over a
/// group of rows. Bare columns come from the group's first row.
fn eval_group(expr: &Expr, rows: &[&SourceRow], source: &Source) -> Result<Value> {
    let substituted = substitute_aggregates(expr, rows, source)?;
    let empty_values: Vec<Value> = Vec::new();
    let empty_scope: Vec<TableRow<'_>> = source
        .tables
        .iter()
        .map(|table| TableRow {
            name: &table.name,
            columns: &table.columns,
            values: &empty_values,
            rowid: 0,
        })
        .collect();
    let scope = match rows.first() {
        Some(row) => row_scope(&source.tables, row),
        None => empty_scope,
    };
    let context = RowContext { tables: &scope };
    eval::eval(&substituted, &context)
}

/// Replaces aggregate calls with their computed values.
fn substitute_aggregates(expr: &Expr, rows: &[&SourceRow], source: &Source) -> Result<Expr> {
    Ok(match expr {
        Expr::Literal(literal) => Expr::Literal(literal.clone()),
        Expr::Column { table, name } => Expr::Column {
            table: table.clone(),
            name: name.clone(),
        },
        Expr::Function { name, args } if eval::is_aggregate(name, args.len()) => {
            Expr::Literal(value_to_literal(aggregate(name, args, rows, source)?))
        }
        Expr::Function { name, args } => Expr::Function {
            name: name.clone(),
            args: args
                .iter()
                .map(|arg| substitute_aggregates(arg, rows, source))
                .collect::<Result<_>>()?,
        },
        Expr::Unary { op, expr } => Expr::Unary {
            op: *op,
            expr: Box::new(substitute_aggregates(expr, rows, source)?),
        },
        Expr::Binary { left, op, right } => Expr::Binary {
            left: Box::new(substitute_aggregates(left, rows, source)?),
            op: *op,
            right: Box::new(substitute_aggregates(right, rows, source)?),
        },
        Expr::Between {
            expr,
            low,
            high,
            not,
        } => Expr::Between {
            expr: Box::new(substitute_aggregates(expr, rows, source)?),
            low: Box::new(substitute_aggregates(low, rows, source)?),
            high: Box::new(substitute_aggregates(high, rows, source)?),
            not: *not,
        },
        Expr::InList { expr, list, not } => Expr::InList {
            expr: Box::new(substitute_aggregates(expr, rows, source)?),
            list: list
                .iter()
                .map(|item| substitute_aggregates(item, rows, source))
                .collect::<Result<_>>()?,
            not: *not,
        },
        Expr::Parenthesized(expr) => {
            Expr::Parenthesized(Box::new(substitute_aggregates(expr, rows, source)?))
        }
    })
}

fn value_to_literal(value: Value) -> Literal {
    match value {
        Value::Null => Literal::Null,
        Value::Integer(value) => Literal::Integer(value),
        Value::Real(value) => Literal::Real(value),
        Value::Text(value) => Literal::Text(value),
        Value::Blob(value) => Literal::Blob(value),
    }
}

#[allow(clippy::too_many_lines)]
fn aggregate(name: &str, args: &[Expr], rows: &[&SourceRow], source: &Source) -> Result<Value> {
    let lower = name.to_ascii_lowercase();

    if lower == "count"
        && args.len() == 1
        && matches!(&args[0], Expr::Column { table: None, name } if name == "*")
    {
        return Ok(Value::Integer(rows.len() as i64));
    }
    if args.len() != 1 {
        return Err(Error::Function(name.to_owned()));
    }

    let mut values = Vec::with_capacity(rows.len());
    for row in rows {
        let scope = row_scope(&source.tables, row);
        let context = RowContext { tables: &scope };
        values.push(eval::eval(&args[0], &context)?);
    }

    Ok(match lower.as_str() {
        "count" => Value::Integer(values.iter().filter(|value| !value.is_null()).count() as i64),
        "sum" | "total" => {
            let mut sum: Option<Value> = None;
            for value in &values {
                let Some(number) = eval::numeric(value) else {
                    continue;
                };
                sum = Some(match (sum, number) {
                    (None, eval::Num::Int(value)) => Value::Integer(value),
                    (None, eval::Num::Real(value)) => Value::Real(value),
                    (Some(Value::Integer(acc)), eval::Num::Int(value)) => acc
                        .checked_add(value)
                        .map_or(Value::Real(acc as f64 + value as f64), Value::Integer),
                    (Some(Value::Integer(acc)), eval::Num::Real(value)) => {
                        Value::Real(acc as f64 + value)
                    }
                    (Some(Value::Real(acc)), number) => Value::Real(acc + number.to_f64()),
                    (Some(other), _) => other,
                });
            }
            if lower == "total" {
                match sum {
                    Some(Value::Integer(value)) => Value::Real(value as f64),
                    Some(Value::Real(value)) => Value::Real(value),
                    _ => Value::Real(0.0),
                }
            } else {
                sum.unwrap_or(Value::Null)
            }
        }
        "avg" => {
            let mut sum = 0.0;
            let mut count = 0u32;
            for value in &values {
                if let Some(number) = eval::numeric(value) {
                    sum += number.to_f64();
                    count += 1;
                }
            }
            if count == 0 {
                Value::Null
            } else {
                Value::Real(sum / f64::from(count))
            }
        }
        "min" | "max" => {
            let mut best: Option<Value> = None;
            for value in values {
                if value.is_null() {
                    continue;
                }
                best = Some(match best {
                    None => value,
                    Some(current) => {
                        let ordering = value.sort_cmp(&current);
                        let replace = if lower == "min" {
                            ordering == Ordering::Less
                        } else {
                            ordering == Ordering::Greater
                        };
                        if replace { value } else { current }
                    }
                });
            }
            best.unwrap_or(Value::Null)
        }
        "group_concat" => {
            let parts: Vec<String> = values
                .iter()
                .filter(|value| !value.is_null())
                .map(Value::to_cli_string)
                .collect();
            if parts.is_empty() {
                Value::Null
            } else {
                Value::Text(parts.join(","))
            }
        }
        _ => return Err(Error::Function(name.to_owned())),
    })
}

fn dedupe(rows: Vec<(Vec<Value>, Vec<Value>)>) -> Vec<(Vec<Value>, Vec<Value>)> {
    let mut out: Vec<(Vec<Value>, Vec<Value>)> = Vec::new();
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

fn row_limits(select: &Select) -> Result<(Option<usize>, usize)> {
    let limit = match &select.limit {
        Some(expr) => limit_value(&eval_constant(expr)?),
        None => None,
    };
    let offset = match &select.offset {
        Some(expr) => offset_value(&eval_constant(expr)?).unwrap_or(0),
        None => 0,
    };
    Ok((limit, offset))
}

fn eval_constant(expr: &Expr) -> Result<Value> {
    let context = RowContext { tables: &[] };
    eval::eval(expr, &context)
}

fn limit_value(value: &Value) -> Option<usize> {
    match value {
        Value::Integer(value) if *value >= 0 => usize::try_from(*value).ok(),
        Value::Real(value) if *value >= 0.0 => Some(*value as usize),
        _ => None,
    }
}

fn offset_value(value: &Value) -> Option<usize> {
    match value {
        Value::Integer(value) if *value > 0 => usize::try_from(*value).ok(),
        Value::Real(value) if *value > 0.0 => Some(*value as usize),
        _ => None,
    }
}

fn max_rowid(pager: &mut Pager, root: u32) -> Result<i64> {
    Ok(btree::max_rowid(pager, root)?.unwrap_or(0))
}

fn load_table_for_write(pager: &mut Pager, name: &str) -> Result<(u32, TableDef)> {
    if name.to_ascii_lowercase().starts_with("sqlite_") {
        return Err(Error::Unsupported("system tables"));
    }
    let entries = schema::load(pager)?;
    let entry = entries
        .iter()
        .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| Error::TableNotFound(name.to_owned()))?;
    let sql = entry
        .sql
        .as_deref()
        .ok_or(Error::Unsupported("virtual tables"))?;
    let def = parser::parse_table_def(sql)?;
    if def.without_rowid {
        return Err(Error::Unsupported("WITHOUT ROWID tables"));
    }
    Ok((entry.root_page, def))
}

/// Column names and `(rowid, values)` pairs, with the rowid alias resolved.
type AliasedRows = (Vec<String>, Vec<(i64, Vec<Value>)>);

/// Loads every row with the rowid alias column filled in from the rowid.
fn load_rows_with_alias(pager: &mut Pager, root: u32, def: &TableDef) -> Result<AliasedRows> {
    let columns: Vec<String> = def
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();
    let alias_index = def.columns.iter().position(|column| column.rowid_alias);
    let mut rows = Vec::new();
    for (rowid, mut values) in table::scan(pager, root)? {
        values.resize(columns.len(), Value::Null);
        if let Some(index) = alias_index {
            values[index] = Value::Integer(rowid);
        }
        rows.push((rowid, values));
    }
    Ok((columns, rows))
}

#[derive(Clone)]
struct IndexInfo {
    root: u32,
    column_indices: Vec<usize>,
}

fn load_indexes(pager: &mut Pager, table_name: &str, def: &TableDef) -> Result<Vec<IndexInfo>> {
    let entries = schema::load(pager)?;
    let mut indexes = Vec::new();
    for entry in entries
        .iter()
        .filter(|entry| entry.kind == "index" && entry.table_name.eq_ignore_ascii_case(table_name))
    {
        let Some(sql) = entry.sql.as_deref() else {
            return Err(Error::Unsupported("tables with automatic indexes"));
        };
        let create = parser::parse_index_def(sql)?;
        if create.unique {
            return Err(Error::Unsupported("UNIQUE indexes"));
        }
        let column_indices = create
            .columns
            .iter()
            .map(|name| {
                def.columns
                    .iter()
                    .position(|column| column.name.eq_ignore_ascii_case(name))
                    .ok_or_else(|| Error::NoSuchColumn(name.clone()))
            })
            .collect::<Result<Vec<_>>>()?;
        indexes.push(IndexInfo {
            root: entry.root_page,
            column_indices,
        });
    }
    Ok(indexes)
}

fn index_record(column_indices: &[usize], values: &[Value], rowid: i64) -> Vec<Value> {
    let mut record: Vec<Value> = column_indices
        .iter()
        .map(|&index| values[index].clone())
        .collect();
    record.push(Value::Integer(rowid));
    record
}

fn insert_index_entries(
    pager: &mut Pager,
    indexes: &[IndexInfo],
    values: &[Value],
    rowid: i64,
) -> Result<()> {
    for index in indexes {
        let payload = record::encode(&index_record(&index.column_indices, values, rowid));
        BtreeWriter::index(pager, index.root).insert_entry(&payload)?;
    }
    Ok(())
}

fn delete_index_entries(
    pager: &mut Pager,
    indexes: &[IndexInfo],
    values: &[Value],
    rowid: i64,
) -> Result<()> {
    for index in indexes {
        let payload = record::encode(&index_record(&index.column_indices, values, rowid));
        if !BtreeWriter::index(pager, index.root).delete_entry(&payload)? {
            return Err(Error::InvalidDatabase("index entry not found"));
        }
    }
    Ok(())
}

fn execute_create_index(pager: &mut Pager, create: &CreateIndex) -> Result<()> {
    if create.unique {
        return Err(Error::Unsupported("UNIQUE indexes"));
    }
    let (table_root, def) = load_table_for_write(pager, &create.table)?;
    let entries = schema::load(pager)?;
    if entries
        .iter()
        .any(|entry| entry.name.eq_ignore_ascii_case(&create.name))
    {
        return Err(Error::Constraint(format!(
            "index {} already exists",
            create.name
        )));
    }
    let column_indices: Vec<usize> = create
        .columns
        .iter()
        .map(|name| {
            def.columns
                .iter()
                .position(|column| column.name.eq_ignore_ascii_case(name))
                .ok_or_else(|| Error::NoSuchColumn(name.clone()))
        })
        .collect::<Result<_>>()?;

    let index_root = btree_write::create_empty_tree(pager, btree_write::TreeKind::Index)?;
    for (rowid, values) in load_rows_with_alias(pager, table_root, &def)?.1 {
        let payload = record::encode(&index_record(&column_indices, &values, rowid));
        BtreeWriter::index(pager, index_root).insert_entry(&payload)?;
    }

    let schema_rowid = max_rowid(pager, 1)?
        .checked_add(1)
        .ok_or_else(|| Error::Constraint("schema rowid overflow".to_owned()))?;
    let payload = record::encode(&[
        Value::Text("index".to_owned()),
        Value::Text(create.name.clone()),
        Value::Text(create.table.clone()),
        Value::Integer(i64::from(index_root)),
        Value::Text(create.sql.clone()),
    ]);
    BtreeWriter::table(pager, 1).insert_row(schema_rowid, &payload)?;
    pager.bump_schema_cookie();
    finish(pager)
}

fn execute_delete(pager: &mut Pager, delete: &Delete) -> Result<()> {
    let (root, def) = load_table_for_write(pager, &delete.table)?;
    let (columns, rows) = load_rows_with_alias(pager, root, &def)?;

    let mut doomed = Vec::new();
    for (rowid, values) in rows {
        let matches = match &delete.filter {
            Some(filter) => {
                let scope = [TableRow {
                    name: &delete.table,
                    columns: &columns,
                    values: &values,
                    rowid,
                }];
                let context = RowContext { tables: &scope };
                eval::is_truthy(&eval::eval(filter, &context)?)
            }
            None => true,
        };
        if matches {
            doomed.push((rowid, values));
        }
    }

    let indexes = load_indexes(pager, &delete.table, &def)?;
    for (rowid, values) in doomed {
        delete_index_entries(pager, &indexes, &values, rowid)?;
        BtreeWriter::table(pager, root).delete_row(rowid)?;
    }
    finish(pager)
}

fn execute_update(pager: &mut Pager, update: &Update) -> Result<()> {
    let (root, def) = load_table_for_write(pager, &update.table)?;
    let (columns, rows) = load_rows_with_alias(pager, root, &def)?;
    let alias_index = def.columns.iter().position(|column| column.rowid_alias);

    let mut changes = Vec::new();
    for (rowid, values) in rows {
        let scope = [TableRow {
            name: &update.table,
            columns: &columns,
            values: &values,
            rowid,
        }];
        let context = RowContext { tables: &scope };
        let matches = match &update.filter {
            Some(filter) => eval::is_truthy(&eval::eval(filter, &context)?),
            None => true,
        };
        if !matches {
            continue;
        }

        let mut new_values = values.clone();
        let mut new_rowid = rowid;
        for (column, expr) in &update.assignments {
            let index = def
                .columns
                .iter()
                .position(|candidate| candidate.name.eq_ignore_ascii_case(column))
                .ok_or_else(|| Error::NoSuchColumn(column.clone()))?;
            let value = eval::eval(expr, &context)?;
            if Some(index) == alias_index {
                match value {
                    Value::Null => {}
                    Value::Integer(rowid) => new_rowid = rowid,
                    _ => {
                        return Err(Error::Constraint(
                            "INTEGER PRIMARY KEY must be an integer".to_owned(),
                        ));
                    }
                }
            } else {
                new_values[index] = value;
            }
        }
        if let Some(index) = alias_index {
            // The alias column is stored as NULL; its value is the rowid.
            new_values[index] = Value::Null;
        }
        changes.push((rowid, values, new_rowid, new_values));
    }

    let indexes = load_indexes(pager, &update.table, &def)?;
    for (old_rowid, old_values, new_rowid, new_values) in changes {
        delete_index_entries(pager, &indexes, &old_values, old_rowid)?;
        let mut resolved = new_values.clone();
        if let Some(index) = alias_index {
            resolved[index] = Value::Integer(new_rowid);
        }
        insert_index_entries(pager, &indexes, &resolved, new_rowid)?;
        BtreeWriter::table(pager, root).delete_row(old_rowid)?;
        BtreeWriter::table(pager, root).insert_row(new_rowid, &record::encode(&new_values))?;
    }
    finish(pager)
}

/// Commits unless an explicit transaction is open.
fn finish(pager: &mut Pager) -> Result<()> {
    if pager.in_transaction() {
        Ok(())
    } else {
        pager.commit()
    }
}

fn execute_create_table(pager: &mut Pager, create: &CreateTable) -> Result<()> {
    if create.def.without_rowid {
        return Err(Error::Unsupported("WITHOUT ROWID tables"));
    }
    if create.name.to_ascii_lowercase().starts_with("sqlite_") {
        return Err(Error::Constraint(format!(
            "object name reserved for internal use: {}",
            create.name
        )));
    }
    let entries = schema::load(pager)?;
    if entries
        .iter()
        .any(|entry| entry.name.eq_ignore_ascii_case(&create.name))
    {
        return Err(Error::Constraint(format!(
            "table {} already exists",
            create.name
        )));
    }

    let root = btree_write::create_empty_tree(pager, btree_write::TreeKind::Table)?;
    let schema_rowid = max_rowid(pager, 1)?
        .checked_add(1)
        .ok_or_else(|| Error::Constraint("schema rowid overflow".to_owned()))?;
    let payload = record::encode(&[
        Value::Text("table".to_owned()),
        Value::Text(create.name.clone()),
        Value::Text(create.name.clone()),
        Value::Integer(i64::from(root)),
        Value::Text(create.sql.clone()),
    ]);
    {
        let mut writer = BtreeWriter::table(pager, 1);
        writer.insert_row(schema_rowid, &payload)?;
    }
    pager.bump_schema_cookie();
    finish(pager)
}

fn execute_drop_table(pager: &mut Pager, drop_table: &DropTable) -> Result<()> {
    let entries = schema::load(pager)?;
    let exists = entries
        .iter()
        .any(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(&drop_table.name));
    if !exists {
        return if drop_table.if_exists {
            Ok(())
        } else {
            Err(Error::TableNotFound(drop_table.name.clone()))
        };
    }

    // Read the schema before touching any pages, then free the dropped
    // objects and rebuild the schema b-tree from the remaining rows.
    let target = drop_table.name.clone();
    let schema_rows = table::scan(pager, 1)?;
    let mut kept = Vec::with_capacity(schema_rows.len());
    let mut dropped_roots = Vec::new();
    for (rowid, values) in schema_rows {
        let kind = schema_text(&values, 0)?;
        let name = schema_text(&values, 1)?;
        let table_name = schema_text(&values, 2)?;
        let root = match values.get(3) {
            Some(Value::Integer(root)) => u32::try_from(*root).unwrap_or(0),
            _ => 0,
        };
        let is_target = kind == "table" && name.eq_ignore_ascii_case(&target);
        let belongs_to_target = matches!(kind.as_str(), "index" | "trigger")
            && table_name.eq_ignore_ascii_case(&target);
        if is_target || belongs_to_target {
            if root > 0 {
                dropped_roots.push(root);
            }
        } else {
            kept.push((rowid, values));
        }
    }

    for root in dropped_roots {
        free::free_tree(pager, root)?;
    }
    free::free_children(pager, 1)?;

    let mut writer = BtreeWriter::table(pager, 1);
    writer.reset()?;
    for (rowid, values) in kept {
        writer.insert_row(rowid, &record::encode(&values))?;
    }
    pager.bump_schema_cookie();
    finish(pager)
}

fn schema_text(values: &[Value], index: usize) -> Result<String> {
    match values.get(index) {
        Some(Value::Text(text)) => Ok(text.clone()),
        _ => Err(Error::InvalidDatabase("schema column is not text")),
    }
}

fn execute_insert(pager: &mut Pager, insert: &Insert) -> Result<()> {
    let (root, def) = load_table_for_write(pager, &insert.table)?;

    let target_indices: Vec<usize> = if insert.columns.is_empty() {
        (0..def.columns.len()).collect()
    } else {
        insert
            .columns
            .iter()
            .map(|name| {
                def.columns
                    .iter()
                    .position(|column| column.name.eq_ignore_ascii_case(name))
                    .ok_or_else(|| Error::NoSuchColumn(name.clone()))
            })
            .collect::<Result<_>>()?
    };
    let alias_index = def.columns.iter().position(|column| column.rowid_alias);

    let mut next_rowid = max_rowid(pager, root)?
        .checked_add(1)
        .ok_or_else(|| Error::Constraint("rowid overflow".to_owned()))?;
    let indexes = load_indexes(pager, &insert.table, &def)?;

    for row in &insert.rows {
        if row.len() != target_indices.len() {
            return Err(Error::Constraint(format!(
                "{} values for {} columns",
                row.len(),
                target_indices.len()
            )));
        }

        let mut values = vec![Value::Null; def.columns.len()];
        let mut explicit_rowid = None;
        for (expr, &index) in row.iter().zip(&target_indices) {
            let value = eval_constant(expr)?;
            if Some(index) == alias_index {
                match value {
                    Value::Null => {}
                    Value::Integer(rowid) => explicit_rowid = Some(rowid),
                    _ => {
                        return Err(Error::Constraint(
                            "INTEGER PRIMARY KEY must be an integer".to_owned(),
                        ));
                    }
                }
                // The rowid alias is stored as NULL in the record.
            } else {
                values[index] = value;
            }
        }

        let rowid = if let Some(rowid) = explicit_rowid {
            next_rowid = next_rowid.max(rowid.saturating_add(1));
            rowid
        } else {
            let rowid = next_rowid;
            next_rowid = next_rowid
                .checked_add(1)
                .ok_or_else(|| Error::Constraint("rowid overflow".to_owned()))?;
            rowid
        };

        BtreeWriter::table(pager, root).insert_row(rowid, &record::encode(&values))?;

        let mut resolved = values;
        if let Some(index) = alias_index {
            resolved[index] = Value::Integer(rowid);
        }
        insert_index_entries(pager, &indexes, &resolved, rowid)?;
    }
    finish(pager)
}
