//! Query execution: scans, filtering, sorting, projection and limits for
//! single-table SELECTs, plus INSERT and CREATE TABLE.

use std::cmp::Ordering;

use crate::{
    error::{Error, Result},
    sql::{
        ast::{
            BinaryOp, CreateIndex, CreateTable, Delete, DropTable, Expr, Insert, Literal, Select,
            SelectItem, Statement, TableDef, TableRef, Update,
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

use super::eval::{self, RowContext};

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
    }
}

struct Source {
    table: Option<String>,
    columns: Vec<String>,
    rows: Vec<SourceRow>,
}

struct SourceRow {
    values: Vec<Value>,
    rowid: i64,
}

fn execute_select(pager: &mut Pager, select: &Select) -> Result<QueryResult> {
    if select.distinct {
        return Err(Error::Unsupported("DISTINCT"));
    }

    let mut source = match &select.from {
        Some(table_ref) => load_table(pager, table_ref, select.filter.as_ref())?,
        None => Source {
            table: None,
            columns: Vec::new(),
            rows: vec![SourceRow {
                values: Vec::new(),
                rowid: 0,
            }],
        },
    };

    if let Some(filter) = &select.filter {
        let mut kept = Vec::with_capacity(source.rows.len());
        for row in source.rows {
            let keep = {
                let context = RowContext {
                    table: source.table.as_deref(),
                    columns: &source.columns,
                    values: &row.values,
                    rowid: row.rowid,
                };
                eval::is_truthy(&eval::eval(filter, &context)?)
            };
            if keep {
                kept.push(row);
            }
        }
        source.rows = kept;
    }

    if !select.order_by.is_empty() {
        sort_rows(&mut source, select)?;
    }

    project(&source, select)
}

fn load_table(pager: &mut Pager, table_ref: &TableRef, filter: Option<&Expr>) -> Result<Source> {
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

    let indexes = readable_indexes(&entries, &table_ref.name, &def);
    let scanned = match filter.and_then(|filter| equality_probe(filter, &def, &indexes)) {
        Some((index, probe)) => index_lookup(pager, index, &probe, entry.root_page)?,
        None => table::scan(pager, entry.root_page)?,
    };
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

    let mut rows = Vec::with_capacity(scanned.len());
    for (rowid, mut values) in scanned {
        values.resize(columns.len(), Value::Null);
        for &index in &alias_indices {
            values[index] = Value::Integer(rowid);
        }
        rows.push(SourceRow { values, rowid });
    }

    Ok(Source {
        table: Some(
            table_ref
                .alias
                .clone()
                .unwrap_or_else(|| table_ref.name.clone()),
        ),
        columns,
        rows,
    })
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
    def: &TableDef,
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
    let column_index = def
        .columns
        .iter()
        .position(|candidate| candidate.name.eq_ignore_ascii_case(column))?;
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

fn sort_rows(source: &mut Source, select: &Select) -> Result<()> {
    let mut terms = Vec::with_capacity(select.order_by.len());
    for term in &select.order_by {
        terms.push((resolve_order_expr(&term.expr, select)?, term.descending));
    }

    let mut keyed: Vec<(SourceRow, Vec<Value>)> = Vec::with_capacity(source.rows.len());
    for row in source.rows.drain(..) {
        let mut keys = Vec::with_capacity(terms.len());
        {
            let context = RowContext {
                table: source.table.as_deref(),
                columns: &source.columns,
                values: &row.values,
                rowid: row.rowid,
            };
            for (expr, _) in &terms {
                keys.push(eval::eval(expr, &context)?);
            }
        }
        keyed.push((row, keys));
    }

    keyed.sort_by(|(_, left), (_, right)| {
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

    source.rows = keyed.into_iter().map(|(row, _)| row).collect();
    Ok(())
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

fn project(source: &Source, select: &Select) -> Result<QueryResult> {
    let mut columns = Vec::new();
    let mut rows: Vec<Vec<Value>> = vec![Vec::new(); source.rows.len()];

    for item in &select.items {
        match item {
            SelectItem::Wildcard => {
                if source.table.is_none() {
                    return Err(Error::Syntax {
                        message: "no tables specified".to_owned(),
                        offset: 0,
                    });
                }
                columns.extend(source.columns.iter().cloned());
                for (index, row) in source.rows.iter().enumerate() {
                    rows[index].extend(row.values.iter().cloned());
                }
            }
            SelectItem::Expr { expr, alias } => {
                columns.push(alias.clone().unwrap_or_else(|| expr.to_string()));
                for (index, row) in source.rows.iter().enumerate() {
                    let context = RowContext {
                        table: source.table.as_deref(),
                        columns: &source.columns,
                        values: &row.values,
                        rowid: row.rowid,
                    };
                    rows[index].push(eval::eval(expr, &context)?);
                }
            }
        }
    }

    let (limit, offset) = row_limits(select)?;
    let rows = rows
        .into_iter()
        .skip(offset)
        .take(limit.unwrap_or(usize::MAX))
        .collect();
    Ok(QueryResult { columns, rows })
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
    let context = RowContext {
        table: None,
        columns: &[],
        values: &[],
        rowid: 0,
    };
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
    pager.commit()
}

fn execute_delete(pager: &mut Pager, delete: &Delete) -> Result<()> {
    let (root, def) = load_table_for_write(pager, &delete.table)?;
    let (columns, rows) = load_rows_with_alias(pager, root, &def)?;

    let mut doomed = Vec::new();
    for (rowid, values) in rows {
        let matches = match &delete.filter {
            Some(filter) => {
                let context = RowContext {
                    table: Some(&delete.table),
                    columns: &columns,
                    values: &values,
                    rowid,
                };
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
    pager.commit()
}

fn execute_update(pager: &mut Pager, update: &Update) -> Result<()> {
    let (root, def) = load_table_for_write(pager, &update.table)?;
    let (columns, rows) = load_rows_with_alias(pager, root, &def)?;
    let alias_index = def.columns.iter().position(|column| column.rowid_alias);

    let mut changes = Vec::new();
    for (rowid, values) in rows {
        let context = RowContext {
            table: Some(&update.table),
            columns: &columns,
            values: &values,
            rowid,
        };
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
    pager.commit()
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
    pager.commit()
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
    pager.commit()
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
    pager.commit()
}
