#[allow(clippy::wildcard_imports)]
use super::*;

pub(in crate::exec) fn load_indexes(
    pager: &mut Pager,
    table_name: &str,
    def: &TableDef,
) -> Result<Vec<IndexInfo>> {
    let entries = schema::load(pager)?;
    let mut indexes = Vec::new();
    for entry in entries
        .iter()
        .filter(|entry| entry.kind == "index" && entry.table_name.eq_ignore_ascii_case(table_name))
    {
        let Some(sql) = entry.sql.as_deref() else {
            if !entry
                .name
                .to_ascii_lowercase()
                .starts_with("sqlite_autoindex_")
            {
                return Err(Error::Unsupported("tables with automatic indexes"));
            }
            let constraint = auto_index_constraint(def, &entry.name)?;
            let column_indices: Vec<usize> = constraint
                .columns
                .iter()
                .map(|column| column.column)
                .collect();
            let terms: Vec<(usize, Option<String>, bool)> = constraint
                .columns
                .iter()
                .map(|column| (column.column, column.collation.clone(), column.descending))
                .collect();
            let (key_info, pk_suffix) = index_key_info(def, &terms, pager.header().text_encoding)?;
            indexes.push(IndexInfo {
                root: entry.root_page,
                column_indices,
                key_info,
                unique: true,
                pk_suffix,
                filter: None,
            });
            continue;
        };
        let create = parser::parse_index_def(sql)?;
        let mut column_indices = Vec::with_capacity(create.columns.len());
        let mut terms = Vec::with_capacity(create.columns.len());
        for term in &create.columns {
            let index = def
                .columns
                .iter()
                .position(|column| column.name.eq_ignore_ascii_case(&term.name))
                .ok_or_else(|| Error::NoSuchColumn(term.name.clone()))?;
            column_indices.push(index);
            terms.push((index, term.collation.clone(), term.descending));
        }
        let (key_info, pk_suffix) = index_key_info(def, &terms, pager.header().text_encoding)?;
        indexes.push(IndexInfo {
            root: entry.root_page,
            column_indices,
            key_info,
            unique: create.unique,
            pk_suffix,
            filter: create.filter.clone().map(Box::new),
        });
    }
    Ok(indexes)
}

/// Finds the constraint that created `sqlite_autoindex_<table>_<N>`.
pub(in crate::exec) fn auto_index_constraint<'a>(
    def: &'a TableDef,
    name: &str,
) -> Result<&'a AutoIndex> {
    let number = name
        .rsplit_once('_')
        .and_then(|(_, suffix)| suffix.parse::<usize>().ok())
        .filter(|number| *number > 0)
        .ok_or(Error::InvalidDatabase("automatic index without a number"))?;
    def.auto_indexes
        .get(number - 1)
        .ok_or(Error::InvalidDatabase(
            "automatic index does not match the schema",
        ))
}

pub(in crate::exec) fn index_record(
    column_indices: &[usize],
    values: &[Value],
    rowid: i64,
) -> Vec<Value> {
    let mut record: Vec<Value> = column_indices
        .iter()
        .map(|&index| values[index].clone())
        .collect();
    record.push(Value::Integer(rowid));
    record
}

/// Encodes one secondary index entry. WITHOUT ROWID indexes end with the
/// primary key columns instead of a rowid.
pub(in crate::exec) fn index_record_for(
    index: &IndexInfo,
    values: &[Value],
    rowid: Option<i64>,
) -> Vec<Value> {
    let mut record: Vec<Value> = index
        .column_indices
        .iter()
        .map(|&column| values[column].clone())
        .collect();
    match rowid {
        Some(rowid) => record.push(Value::Integer(rowid)),
        None => record.extend(index.pk_suffix.iter().map(|&column| values[column].clone())),
    }
    record
}

/// Whether a row belongs in an index, honoring a partial index's filter.
fn index_matches(
    pager: &mut Pager,
    index: &IndexInfo,
    values: &[Value],
    rowid: Option<i64>,
    def: &TableDef,
) -> Result<bool> {
    let Some(filter) = index.filter.as_deref() else {
        return Ok(true);
    };
    let columns: Vec<String> = def
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();
    let collations = column_collations(pager, def)?;
    let affinities = column_affinities(def);
    let table = eval::TableRow {
        name: "",
        columns: &columns,
        values,
        collations: &collations,
        affinities: &affinities,
        rowid,
        has_rowid: rowid.is_some(),
        hidden: &[],
        merged: Vec::new(),
        aux: None,
    };
    let scope = [table];
    let context = eval::RowContext::new(&scope);
    let mut hooks = ExecutorHooks { pager };
    Ok(eval::is_truthy(&eval::eval_with(
        filter, &context, &mut hooks,
    )?))
}

pub(in crate::exec) fn insert_index_entries(
    pager: &mut Pager,
    indexes: &[IndexInfo],
    values: &[Value],
    rowid: Option<i64>,
    def: &TableDef,
) -> Result<()> {
    for index in indexes {
        if !index_matches(pager, index, values, rowid, def)? {
            continue;
        }
        let payload = record::encode_with(
            &index_record_for(index, values, rowid),
            pager.header().text_encoding,
        );
        BtreeWriter::index_with_key_info(pager, index.root, index.key_info.clone())
            .insert_entry(&payload)?;
    }
    Ok(())
}

pub(in crate::exec) fn delete_index_entries(
    pager: &mut Pager,
    indexes: &[IndexInfo],
    values: &[Value],
    rowid: Option<i64>,
    def: &TableDef,
) -> Result<()> {
    for index in indexes {
        if !index_matches(pager, index, values, rowid, def)? {
            continue;
        }
        let payload = record::encode_with(
            &index_record_for(index, values, rowid),
            pager.header().text_encoding,
        );
        if !BtreeWriter::index_with_key_info(pager, index.root, index.key_info.clone())
            .delete_entry(&payload)?
        {
            return Err(Error::InvalidDatabase("index entry not found"));
        }
    }
    Ok(())
}

/// The unique key for a row, or `None` when a key column is NULL or NaN
/// (which never conflicts, as in SQLite).
pub(in crate::exec) fn index_key(values: &[Value], column_indices: &[usize]) -> Option<Vec<Value>> {
    let key: Vec<Value> = column_indices
        .iter()
        .map(|&index| values.get(index).cloned().unwrap_or(Value::Null))
        .collect();
    if key.iter().any(|value| value.is_null() || value.is_nan()) {
        None
    } else {
        Some(key)
    }
}

pub(in crate::exec) fn key_exists(
    pager: &mut Pager,
    root: u32,
    key: &[Value],
    key_info: &KeyInfo,
) -> Result<bool> {
    let encoding = pager.header().text_encoding;
    let mut cursor = IndexCursor::seek_with_key_info(pager, root, key, key_info)?;
    while let Some(entry) = cursor.next_row() {
        let values = record::parse_with(&entry?, encoding)?;
        match key_info.compare_prefix(key, &values) {
            Ordering::Equal => return Ok(true),
            // The key sorts after this entry: keep scanning.
            Ordering::Greater => {}
            // The key sorts before this entry: it cannot appear later.
            Ordering::Less => return Ok(false),
        }
    }
    Ok(false)
}

pub(in crate::exec) fn index_key_exists(
    pager: &mut Pager,
    index: &IndexInfo,
    key: &[Value],
) -> Result<bool> {
    key_exists(pager, index.root, key, &index.key_info)
}

/// Fills a freshly created index tree from the table. For a unique index the
/// first duplicate key fails the statement with SQLite's constraint message,
/// leaving the statement rollback to remove the new tree. Partial indexes only
/// include rows matching their filter.
#[allow(clippy::too_many_arguments)]
fn expr_has_parameter(expr: &Expr) -> bool {
    match expr {
        Expr::Parameter(_) => true,
        Expr::Literal(_)
        | Expr::Column { .. }
        | Expr::TriggerValue { .. }
        | Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::InSubquery { .. } => false,
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => expr_has_parameter(expr),
        Expr::Binary { left, right, .. } => expr_has_parameter(left) || expr_has_parameter(right),
        Expr::Between { expr, low, high, .. } => {
            expr_has_parameter(expr) || expr_has_parameter(low) || expr_has_parameter(high)
        }
        Expr::InList { expr, list, .. } => {
            expr_has_parameter(expr) || list.iter().any(expr_has_parameter)
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            expr_has_parameter(expr)
                || expr_has_parameter(pattern)
                || escape.as_deref().is_some_and(expr_has_parameter)
        }
        Expr::Function { args, order_by, .. } => {
            args.iter().any(expr_has_parameter)
                || order_by
                    .iter()
                    .any(|term| expr_has_parameter(&term.expr))
        }
        Expr::Filter { function, filter } => {
            expr_has_parameter(function) || expr_has_parameter(filter)
        }
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            expr_has_parameter(expr)
                || function_args
                    .as_ref()
                    .is_some_and(|args| args.iter().any(expr_has_parameter))
        }
        Expr::Row(items) => items.iter().any(expr_has_parameter),
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            base.as_deref().is_some_and(expr_has_parameter)
                || whens
                    .iter()
                    .any(|(when, then)| expr_has_parameter(when) || expr_has_parameter(then))
                || else_expr.as_deref().is_some_and(expr_has_parameter)
        }
        Expr::Window {
            function,
            filter,
            window,
        } => {
            expr_has_parameter(function)
                || filter.as_deref().is_some_and(expr_has_parameter)
                || window.partition_by.iter().any(expr_has_parameter)
                || window
                    .order_by
                    .iter()
                    .any(|term| expr_has_parameter(&term.expr))
                || window.frame.as_ref().is_some_and(|frame| {
                    frame_bound_has_parameter(&frame.start)
                        || frame_bound_has_parameter(&frame.end)
                })
        }
        Expr::Raise { message, .. } => message.as_deref().is_some_and(expr_has_parameter),
    }
}

fn frame_bound_has_parameter(bound: &crate::sql::ast::FrameBound) -> bool {
    match bound {
        crate::sql::ast::FrameBound::Preceding(expr)
        | crate::sql::ast::FrameBound::Following(expr) => expr_has_parameter(expr),
        crate::sql::ast::FrameBound::UnboundedPreceding
        | crate::sql::ast::FrameBound::CurrentRow
        | crate::sql::ast::FrameBound::UnboundedFollowing => false,
    }
}

/// Context identifying the index tree and the key layout to populate.
struct IndexPopulate<'a> {
    table_root: u32,
    index_root: u32,
    column_indices: &'a [usize],
    pk_suffix: &'a [usize],
    key_info: &'a KeyInfo,
    unique: bool,
    table_name: &'a str,
    filter: Option<&'a Expr>,
}

fn populate_index(
    pager: &mut Pager,
    def: &TableDef,
    args: &IndexPopulate<'_>,
) -> Result<()> {
    let IndexPopulate {
        table_root,
        index_root,
        column_indices,
        pk_suffix,
        key_info,
        unique,
        table_name,
        filter,
    } = *args;
    let encoding = pager.header().text_encoding;
    let unique_columns: Vec<String> = column_indices
        .iter()
        .map(|&index| def.columns[index].name.clone())
        .collect();
    let filter_index = IndexInfo {
        root: index_root,
        column_indices: column_indices.to_vec(),
        key_info: key_info.clone(),
        unique,
        pk_suffix: pk_suffix.to_vec(),
        filter: filter.cloned().map(Box::new),
    };
    if def.without_rowid {
        for values in load_without_rowid_rows(pager, table_root, def)?.1 {
            if !index_matches(pager, &filter_index, &values, None, def)? {
                continue;
            }
            if unique
                && let Some(key) = index_key(&values, column_indices)
                && key_exists(pager, index_root, &key, key_info)?
            {
                return Err(unique_constraint_error(table_name, &unique_columns));
            }
            let mut entry: Vec<Value> = column_indices
                .iter()
                .map(|&index| values[index].clone())
                .collect();
            entry.extend(pk_suffix.iter().map(|&index| values[index].clone()));
            BtreeWriter::index_with_key_info(pager, index_root, key_info.clone())
                .insert_entry(&record::encode_with(&entry, encoding))?;
        }
    } else {
        for (rowid, values) in load_rows_with_alias(pager, table_root, def)?.1 {
            if !index_matches(pager, &filter_index, &values, Some(rowid), def)? {
                continue;
            }
            if unique
                && let Some(key) = index_key(&values, column_indices)
                && key_exists(pager, index_root, &key, key_info)?
            {
                return Err(unique_constraint_error(table_name, &unique_columns));
            }
            let payload =
                record::encode_with(&index_record(column_indices, &values, rowid), encoding);
            BtreeWriter::index_with_key_info(pager, index_root, key_info.clone())
                .insert_entry(&payload)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn execute_create_index(pager: &mut Pager, create: &CreateIndex) -> Result<()> {
    ensure_writable_schema(pager, create.schema.as_deref())?;
    if create.table.eq_ignore_ascii_case("sqlite_master")
        || create.table.eq_ignore_ascii_case("sqlite_schema")
    {
        return Err(Error::Message(
            "table sqlite_master may not be indexed".to_owned(),
        ));
    }
    if is_view(pager, &create.table)? {
        return Err(Error::Message("views may not be indexed".to_owned()));
    }
    let (table_root, def, _) =
        load_table_for_write(pager, &create.table).map_err(|err| match err {
            Error::TableNotFound(name) => Error::TableNotFound(format!("main.{name}")),
            other => other,
        })?;
    let entries = schema::load(pager)?;
    if let Some(internal) = entries.iter().find(|entry| {
        entry.kind == "table"
            && entry.name.eq_ignore_ascii_case(&create.table)
            && entry.name.to_ascii_lowercase().starts_with("sqlite_")
    }) {
        return Err(Error::Message(format!(
            "table {} may not be indexed",
            internal.name
        )));
    }
    let entries = schema::load(pager)?;
    if create.name.to_ascii_lowercase().starts_with("sqlite_") {
        return Err(Error::Constraint(format!(
            "object name reserved for internal use: {}",
            create.name
        )));
    }
    if let Some(existing) = entries
        .iter()
        .find(|entry| entry.kind != "trigger" && entry.name.eq_ignore_ascii_case(&create.name))
    {
        if create.if_not_exists && existing.kind == "index" {
            return Ok(());
        }
        return Err(Error::Constraint(match existing.kind.as_str() {
            "index" => format!("index {} already exists", create.name),
            _ => format!("there is already a table named {}", create.name),
        }));
    }
    let mut column_indices = Vec::with_capacity(create.columns.len());
    let mut terms = Vec::with_capacity(create.columns.len());
    for term in &create.columns {
        let index = def
            .columns
            .iter()
            .position(|column| column.name.eq_ignore_ascii_case(&term.name))
            .ok_or_else(|| Error::NoSuchColumn(term.name.clone()))?;
        column_indices.push(index);
        terms.push((index, term.collation.clone(), term.descending));
    }
    if let Some(filter) = create.filter.as_ref()
        && expr_has_parameter(filter)
    {
        return Err(Error::Message(
            "parameters prohibited in partial index WHERE clauses".to_owned(),
        ));
    }
    let encoding = pager.header().text_encoding;
    let (key_info, pk_suffix) = index_key_info(&def, &terms, encoding)?;

    let index_root = btree_write::create_empty_tree(pager, btree_write::TreeKind::Index)?;
    populate_index(
        pager,
        &def,
        &IndexPopulate {
            table_root,
            index_root,
            column_indices: &column_indices,
            pk_suffix: &pk_suffix,
            key_info: &key_info,
            unique: create.unique,
            table_name: &create.table,
            filter: create.filter.as_ref(),
        },
    )?;

    let schema_rowid = max_rowid(pager, 1)?
        .checked_add(1)
        .ok_or_else(|| Error::Constraint("schema rowid overflow".to_owned()))?;
    let payload = record::encode_with(
        &[
            Value::Text("index".to_owned()),
            Value::Text(create.name.clone()),
            Value::Text(create.table.clone()),
            Value::Integer(i64::from(index_root)),
            Value::Text(crate::exec::alter::strip_if_not_exists(&create.sql)),
        ],
        encoding,
    );
    BtreeWriter::table(pager, 1).insert_row(schema_rowid, &payload)?;
    pager.bump_schema_cookie();
    finish(pager)
}

pub(in crate::exec) fn execute_drop_index(pager: &mut Pager, drop_index: &DropIndex) -> Result<()> {
    ensure_writable_schema(pager, drop_index.schema.as_deref())?;
    let entries = schema::load(pager)?;
    let Some(target) = entries
        .iter()
        .find(|entry| entry.kind == "index" && entry.name.eq_ignore_ascii_case(&drop_index.name))
    else {
        return if drop_index.if_exists {
            Ok(())
        } else {
            Err(Error::Constraint(format!(
                "no such index: {}",
                qualified_name(drop_index.schema.as_deref(), &drop_index.name)
            )))
        };
    };
    if target.sql.is_none() {
        return Err(Error::Constraint(
            "index associated with UNIQUE or PRIMARY KEY constraint cannot be dropped".to_owned(),
        ));
    }
    let root = target.root_page;
    if root > 0 {
        free::free_tree(pager, root)?;
    }

    let schema_rows = table::scan(pager, 1)?;
    let mut kept = Vec::with_capacity(schema_rows.len());
    for (rowid, values) in schema_rows {
        let kind = schema_text(&values, 0)?;
        let name = schema_text(&values, 1)?;
        if kind == "index" && name.eq_ignore_ascii_case(&drop_index.name) {
            continue;
        }
        kept.push((rowid, values));
    }

    free::free_children(pager, 1)?;
    let encoding = pager.header().text_encoding;
    let mut writer = BtreeWriter::table(pager, 1);
    writer.reset()?;
    for (rowid, values) in kept {
        writer.insert_row(rowid, &record::encode_with(&values, encoding))?;
    }
    pager.bump_schema_cookie();
    finish(pager)
}
