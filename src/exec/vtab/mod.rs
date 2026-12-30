//! Virtual-table execution glue: connecting modules, planning constraints
//! and materializing rows into an executor [`Source`].

mod bytecode;
mod dbstat;
mod fts;
mod fts3tokenize;
mod fts4aux;
mod fts5;
mod json;
mod rtree;
mod series;
mod stmt;
mod tables;
mod zipfile;

pub(in crate::exec) use fts5::{
    auxiliary as fts5_auxiliary, clear_state as fts5_clear_state,
    match_active_row as fts5_match_active_row, match_value as fts5_match_value,
};
pub(in crate::exec) use rtree::rtreecheck;
pub(in crate::exec) use stmt::{ActiveStatement, enter_statement};

use crate::{
    ext::{
        self, Constraint, ConstraintOp, Cursor, Hidden, IndexInfo, Module, OrderBy, Table,
        TableSchema,
    },
    sql::ast::{
        BinaryOp, ConflictAction, CreateVirtualTable, Delete, Expr, Insert, InsertSource, Query,
        Statement, Update,
    },
};

#[allow(clippy::wildcard_imports)]
use super::*;

/// Shadow table names belonging to a virtual table declared by `sql`.
pub(in crate::exec) fn shadow_names(sql: &str, table: &str) -> Vec<String> {
    let Some(create) = parse_virtual_sql(sql) else {
        return Vec::new();
    };
    ensure_builtins();
    let Some(module) = ext::find_module(&create.module) else {
        return Vec::new();
    };
    let args = stored_args(&create.args);
    module
        .shadow_tables(&args)
        .into_iter()
        .map(|shadow| module.shadow_name(table, &shadow.suffix))
        .collect()
}

/// Calls a module's destroy hook for a virtual table.
pub(in crate::exec) fn destroy(sql: &str) -> Result<()> {
    let Some(create) = parse_virtual_sql(sql) else {
        return Ok(());
    };
    ensure_builtins();
    let Some(module) = ext::find_module(&create.module) else {
        return Ok(());
    };
    module.destroy(&stored_args(&create.args))
}

/// A virtual table discovered in the schema.
#[derive(Debug, Clone)]
pub(in crate::exec) struct VTabInfo {
    /// Name of the virtual table in the schema.
    pub table: String,
    /// Module name.
    pub module: String,
    /// Module arguments, as stored.
    pub args: Vec<Value>,
}

/// Resolves a table name to a virtual table, if it is one.
pub(in crate::exec) fn virtual_target(
    pager: &mut Pager,
    schema_name: Option<&str>,
    table: &str,
) -> Result<Option<VTabInfo>> {
    if let Some(schema_name) = schema_name
        && !schema_name.eq_ignore_ascii_case("main")
        && !schema_name.eq_ignore_ascii_case("temp")
    {
        return Ok(None);
    }
    let entries = schema::load(pager)?;
    let Some(entry) = entries
        .iter()
        .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(table))
    else {
        return Ok(None);
    };
    let Some(sql) = entry.sql.as_deref() else {
        return Ok(None);
    };
    if !schema::is_create_virtual_table(sql) {
        return Ok(None);
    }
    let create =
        parse_virtual_sql(sql).ok_or(Error::Unsupported("this virtual table declaration"))?;
    Ok(Some(VTabInfo {
        table: entry.name.clone(),
        module: create.module,
        args: stored_args(&create.args),
    }))
}

/// Where one written value of an INSERT or UPDATE goes.
#[derive(Clone, Copy)]
enum WriteTarget {
    Column(usize),
    Rowid,
}

/// The columns a plain `INSERT INTO t VALUES(...)` fills.
fn insert_columns(schema: &TableSchema, written: &[String]) -> Result<Vec<WriteTarget>> {
    if written.is_empty() {
        return Ok((0..schema.columns.len())
            .filter(|index| schema.columns[*index].hidden == Hidden::No)
            .map(WriteTarget::Column)
            .collect());
    }
    written
        .iter()
        .map(|name| {
            if let Some(index) = schema
                .columns
                .iter()
                .position(|column| column.name.eq_ignore_ascii_case(name))
            {
                return Ok(WriteTarget::Column(index));
            }
            if ["rowid", "oid", "_rowid_"]
                .iter()
                .any(|pseudo| pseudo.eq_ignore_ascii_case(name))
            {
                return Ok(WriteTarget::Rowid);
            }
            Err(Error::Message(format!("table has no column named {name}")))
        })
        .collect()
}

/// Converts a value assigned to the rowid pseudo-column.
fn rowid_value(value: &Value) -> Result<Value> {
    match value {
        Value::Null => Ok(Value::Null),
        _ => match value.apply_affinity(Affinity::Integer) {
            Value::Integer(rowid) => Ok(Value::Integer(rowid)),
            _ => Err(Error::Message("datatype mismatch".to_owned())),
        },
    }
}

/// Evaluates an expression against one virtual-table row.
fn eval_row(
    expr: &Expr,
    alias: &str,
    schema: &TableSchema,
    values: &[Value],
    rowid: Option<i64>,
) -> Result<Value> {
    let columns: Vec<String> = schema
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();
    let collations = vec![Collation::Binary; columns.len()];
    let affinities: Vec<Affinity> = schema
        .columns
        .iter()
        .map(|column| affinity_of(&column.decl_type))
        .collect();
    // Hidden columns of a virtual table are hidden from `SELECT *`, not
    // from explicit references such as `docid` or `__langid`.
    let hidden = vec![false; schema.columns.len()];
    let table_row = TableRow {
        name: alias,
        columns: &columns,
        values,
        collations: &collations,
        affinities: &affinities,
        rowid,
        has_rowid: rowid.is_some(),
        hidden: &hidden,
        merged: vec![None; columns.len()],
        aux: None,
    };
    let tables = [table_row];
    let context = RowContext::new(&tables);
    eval::eval(expr, &context)
}

/// Whether an error from a module means a constraint conflict that
/// `OR IGNORE` skips. Modules report it either as a constraint error or as a
/// plain message like SQLite's "constraint failed".
fn is_ignorable_conflict(error: &Error) -> bool {
    match error {
        Error::Constraint(_) => true,
        Error::Message(message) => message.contains("constraint failed"),
        _ => false,
    }
}

/// Evaluates a WHERE filter against one materialized virtual-table row.
fn eval_source_filter(expr: &Expr, source: &Source, row: &SourceRow) -> Result<Value> {
    let scope = row_scope(&source.tables, row);
    let context = RowContext::new(&scope);
    eval::eval(expr, &context)
}

/// The error for a row whose width does not match the INSERT target.
fn insert_width_error(table: &str, expected: usize, found: usize, named: bool) -> Error {
    if named {
        Error::Message(format!("{found} values for {expected} columns"))
    } else {
        Error::Message(format!(
            "table {table} has {expected} columns but {found} values were supplied"
        ))
    }
}

/// Executes an INSERT against a virtual table.
fn eval_returning_vtab(
    pager: &mut Pager,
    items: &[SelectItem],
    table_name: &str,
    schema: &TableSchema,
    values: &[Value],
    rowid: Option<i64>,
) -> Result<Vec<Value>> {
    let columns: Vec<String> = schema.columns.iter().map(|column| column.name.clone()).collect();
    let collations = vec![Collation::Binary; columns.len()];
    let affinities: Vec<Affinity> = schema
        .columns
        .iter()
        .map(|column| affinity_of(&column.decl_type))
        .collect();
    let hidden = vec![false; schema.columns.len()];
    let table_row = TableRow {
        name: table_name,
        columns: &columns,
        values,
        collations: &collations,
        affinities: &affinities,
        rowid,
        has_rowid: rowid.is_some(),
        hidden: &hidden,
        merged: vec![None; columns.len()],
        aux: None,
    };
    let tables = [table_row];
    let context = RowContext::new(&tables);
    let mut out = Vec::new();
    for item in items {
        match item {
            SelectItem::Wildcard(qualifier) => {
                if let Some(qualifier) = qualifier
                    && !qualifier.eq_ignore_ascii_case(table_name)
                {
                    return Err(Error::TableNotFound(qualifier.clone()));
                }
                out.extend(values.iter().cloned());
            }
            SelectItem::Expr { expr, .. } => {
                let mut hooks = crate::exec::executor::ExecutorHooks { pager: &mut *pager };
                out.push(eval::eval_with(expr, &context, &mut hooks)?);
            }
        }
    }
    Ok(out)
}

pub(in crate::exec) fn execute_insert_virtual(
    pager: &mut Pager,
    vtab: &VTabInfo,
    insert: &Insert,
) -> Result<QueryResult> {
    if insert.with.is_some() {
        let mut resolved = insert.clone();
        crate::exec::executor::resolve_insert_ctes(&mut resolved)?;
        return execute_insert_virtual(pager, vtab, &resolved);
    }
    let _changes = eval::DmlGuard::enter();
    let schema = table_schema_cached(pager, &vtab.table, &vtab.module, &vtab.args)?;
    let targets = insert_columns(&schema, &insert.columns)?;
    let named = !insert.columns.is_empty();
    let rows = build_virtual_insert_rows(pager, insert, &schema, &vtab.table, &targets, named)?;
    let replace = matches!(insert.conflict, Some(ConflictAction::Replace));
    let ignore = matches!(insert.conflict, Some(ConflictAction::Ignore));
    let mut table = write_instance(pager, vtab)?;
    table.begin_batch()?;
    let mut returned = Vec::new();
    let mut outcome = Ok(());
    for (rowid, values) in rows {
        let mut args = vec![Value::Null, rowid.clone()];
        args.extend(values.clone());
        match table.update_with_conflict(pager, &args, replace) {
            Ok(new_rowid) => {
                eval::record_row_change();
                if let Some(rid) = new_rowid {
                    eval::record_last_insert(rid);
                }
                if !insert.returning.is_empty() {
                    let actual_rowid = new_rowid.or(match &rowid {
                        Value::Integer(i) => Some(*i),
                        _ => None,
                    });
                    returned.push(eval_returning_vtab(
                        pager,
                        &insert.returning,
                        &vtab.table,
                        &schema,
                        &values,
                        actual_rowid,
                    )?);
                }
            }
            Err(error) if ignore && is_ignorable_conflict(&error) => {}
            Err(error) => {
                outcome = Err(error);
                break;
            }
        }
    }
    let flushed = table.end_batch(pager);
    pager.put_virtual_table(&vtab.table, table);
    outcome?;
    flushed?;
    let columns = if insert.returning.is_empty() {
        Vec::new()
    } else {
        let schema_cols: Vec<String> = schema.columns.iter().map(|c| c.name.clone()).collect();
        let mut out = Vec::new();
        for item in &insert.returning {
            match item {
                SelectItem::Wildcard(_) => out.extend(schema_cols.iter().cloned()),
                SelectItem::Expr { expr, alias } => {
                    out.push(alias.clone().unwrap_or_else(|| expr.to_string()));
                }
            }
        }
        out
    };
    Ok(QueryResult {
        columns,
        rows: returned,
    })
}

/// Executes an UPDATE against a virtual table.
pub(in crate::exec) fn execute_update_virtual(
    pager: &mut Pager,
    vtab: &VTabInfo,
    update: &Update,
) -> Result<QueryResult> {
    if update.with.is_some() {
        let mut resolved = update.clone();
        crate::exec::executor::resolve_update_ctes(&mut resolved)?;
        return execute_update_virtual(pager, vtab, &resolved);
    }
    let _changes = eval::DmlGuard::enter();
    let schema = table_schema_cached(pager, &vtab.table, &vtab.module, &vtab.args)?;
    let source = scan_named(pager, vtab, &vtab.table, update.filter.as_ref())?;
    let columns: Vec<String> = source.tables[0].columns.clone();
    let mut changes = Vec::new();
    for row in &source.rows {
        if let Some(filter) = &update.filter
            && !eval::is_truthy(&eval_source_filter(filter, &source, row)?)
        {
            continue;
        }
        let rowid = row.rowids.first().copied().flatten();
        let mut new_rowid = rowid.map_or(Value::Null, Value::Integer);
        let mut values = row.values.clone();
        for assignment in &update.assignments {
            let assigned: Vec<Value> = match &assignment.value {
                Expr::Row(items) if assignment.columns.len() > 1 => items
                    .iter()
                    .map(|item| eval_row(item, &vtab.table, &schema, &row.values, rowid))
                    .collect::<Result<_>>()?,
                expr => vec![eval_row(expr, &vtab.table, &schema, &row.values, rowid)?],
            };
            if assigned.len() != assignment.columns.len() {
                return Err(Error::Message("row value misused".to_owned()));
            }
            for (name, value) in assignment.columns.iter().zip(assigned) {
                if let Some(index) = columns
                    .iter()
                    .position(|column| column.eq_ignore_ascii_case(name))
                {
                    values[index] = value;
                } else if ["rowid", "oid", "_rowid_"]
                    .iter()
                    .any(|pseudo| pseudo.eq_ignore_ascii_case(name))
                {
                    new_rowid = rowid_value(&value)?;
                } else {
                    return Err(Error::Message(format!("no such column: {name}")));
                }
            }
        }
        changes.push((rowid, new_rowid, values));
    }
    let replace = matches!(update.conflict, Some(ConflictAction::Replace));
    let ignore = matches!(update.conflict, Some(ConflictAction::Ignore));
    let mut table = write_instance(pager, vtab)?;
    table.begin_batch()?;
    let mut outcome = Ok(());
    for (rowid, new_rowid, values) in changes {
        let mut args = vec![rowid.map_or(Value::Null, Value::Integer), new_rowid];
        args.extend(values);
        match table.update_with_conflict(pager, &args, replace) {
            Ok(_) => eval::record_row_change(),
            Err(error) if ignore && is_ignorable_conflict(&error) => {}
            Err(error) => {
                outcome = Err(error);
                break;
            }
        }
    }
    let flushed = table.end_batch(pager);
    pager.put_virtual_table(&vtab.table, table);
    outcome?;
    flushed?;
    Ok(QueryResult {
        columns: Vec::new(),
        rows: Vec::new(),
    })
}

/// Executes a DELETE against a virtual table.
pub(in crate::exec) fn execute_delete_virtual(
    pager: &mut Pager,
    vtab: &VTabInfo,
    delete: &Delete,
) -> Result<QueryResult> {
    if !delete.returning.is_empty() {
        return Err(Error::Unsupported("RETURNING on a virtual table"));
    }
    if delete.with.is_some() {
        let mut resolved = delete.clone();
        crate::exec::executor::resolve_delete_ctes(&mut resolved)?;
        return execute_delete_virtual(pager, vtab, &resolved);
    }
    let _changes = eval::DmlGuard::enter();
    let schema = table_schema_cached(pager, &vtab.table, &vtab.module, &vtab.args)?;
    let source = scan_named(pager, vtab, &vtab.table, delete.filter.as_ref())?;
    let mut rowids = Vec::new();
    for row in &source.rows {
        if let Some(filter) = &delete.filter
            && !eval::is_truthy(&eval_source_filter(filter, &source, row)?)
        {
            continue;
        }
        rowids.push(row.rowids.first().copied().flatten());
    }
    let mut table = write_instance(pager, vtab)?;
    table.begin_batch()?;
    let mut outcome = Ok(());
    for rowid in rowids {
        let mut args = vec![rowid.map_or(Value::Null, Value::Integer), Value::Null];
        args.extend(vec![Value::Null; schema.columns.len()]);
        match table.update_with_conflict(pager, &args, false) {
            Ok(_) => {
                if rowid.is_some() {
                    eval::record_row_change();
                }
            }
            Err(error) => {
                outcome = Err(error);
                break;
            }
        }
    }
    let flushed = table.end_batch(pager);
    pager.put_virtual_table(&vtab.table, table);
    outcome?;
    flushed?;
    Ok(QueryResult {
        columns: Vec::new(),
        rows: Vec::new(),
    })
}

/// A toy module used by the framework tests.
pub static TOY: ToyModule = ToyModule;
/// `json_each()` / `json_tree()`.
pub static JSON_EACH: json::JsonEach = json::JsonEach { recursive: false };
/// `json_tree()`.
pub static JSON_TREE: json::JsonEach = json::JsonEach { recursive: true };
/// `generate_series()`.
pub static GENERATE_SERIES: series::GenerateSeries = series::GenerateSeries;
/// `dbstat`.
pub static DBSTAT: dbstat::Dbstat = dbstat::Dbstat;
/// `sqlite_dbpage`.
pub static DBPAGE: dbstat::Dbpage = dbstat::Dbpage;
/// `tables_used()`.
pub static TABLES_USED: tables::TablesUsed = tables::TablesUsed;
/// `rtree`.
pub static RTREE: rtree::Rtree = rtree::Rtree { integer: false };
/// `rtree_i32`.
pub static RTREE_I32: rtree::Rtree = rtree::Rtree { integer: true };
/// `geopoly`.
pub static GEOPOLY: rtree::Geopoly = rtree::Geopoly;
/// `fts5`.
pub static FTS5: fts5::Fts5 = fts5::Fts5;
/// `fts5vocab`.
pub static FTS5VOCAB: fts5::Fts5Vocab = fts5::Fts5Vocab;
/// `fts3tokenize`.
pub static FTS3TOKENIZE: fts3tokenize::Fts3Tokenize = fts3tokenize::Fts3Tokenize;
/// `fts4aux`.
pub static FTS4AUX: fts4aux::Fts4Aux = fts4aux::Fts4Aux;
/// `zipfile`.
pub static ZIPFILE: zipfile::Zipfile = zipfile::Zipfile;
/// `sqlite_stmt`.
pub static SQLITE_STMT: stmt::SqliteStmt = stmt::SqliteStmt;
/// `bytecode()`.
pub static BYTECODE: bytecode::Bytecode = bytecode::Bytecode;
/// Registers the modules built into the engine.
pub(in crate::exec) fn ensure_builtins() {
    ext::register_module(&TOY);
    ext::register_module(&JSON_EACH);
    ext::register_module(&JSON_TREE);
    ext::register_module(&GENERATE_SERIES);
    ext::register_module(&DBSTAT);
    ext::register_module(&DBPAGE);
    ext::register_module(&TABLES_USED);
    ext::register_module(&RTREE);
    ext::register_module(&ZIPFILE);
    ext::register_module(&RTREE_I32);
    ext::register_module(&GEOPOLY);
    ext::register_module(&FTS5);
    ext::register_module(&FTS5VOCAB);
    ext::register_module(&fts::FTS3);
    ext::register_module(&fts::FTS4);
    ext::register_module(&FTS3TOKENIZE);
    ext::register_module(&FTS4AUX);
    ext::register_module(&SQLITE_STMT);
    ext::register_module(&BYTECODE);
}

/// The parsed form of a `CREATE VIRTUAL TABLE` schema row.
pub(in crate::exec) fn parse_virtual_sql(sql: &str) -> Option<CreateVirtualTable> {
    let statements = parser::parse_statements(sql).ok()?;
    match statements.into_iter().next()? {
        Statement::CreateVirtualTable(create) => Some(create),
        _ => None,
    }
}

/// Converts stored argument text to the values a module receives.
pub(in crate::exec) fn stored_args(args: &[String]) -> Vec<Value> {
    args.iter().map(|arg| Value::Text(arg.clone())).collect()
}

/// Creates a new table instance through a module.
pub(in crate::exec) fn create(
    pager: &mut Pager,
    table: &str,
    module: &str,
    args: &[Value],
) -> Result<Box<dyn Table>> {
    ensure_builtins();
    let module_ref = ext::find_module(module).ok_or_else(|| ext::no_such_module(module))?;
    if module_ref.eponymous_only() {
        // SQLite reports an eponymous-only module as missing here.
        return Err(ext::no_such_module(module_ref.name()));
    }
    module_ref.create_named(pager, table, args)
}

/// A module's table schema, used by `PRAGMA table_info` and FROM planning.
pub(in crate::exec) fn table_schema(
    pager: &mut Pager,
    module: &str,
    table: &str,
    args: &[Value],
) -> Result<TableSchema> {
    ensure_builtins();
    let module_ref = ext::find_module(module).ok_or_else(|| ext::no_such_module(module))?;
    let instance = module_ref.connect_named(pager, table, args)?;
    Ok(instance.schema().clone())
}

/// Runs `f` with a named virtual table removed from the pager, so the call
/// can borrow the pager and the table at the same time. The instance is put
/// back even when `f` fails.
fn with_table<R>(
    pager: &mut Pager,
    table: &str,
    module: &str,
    args: &[Value],
    f: impl FnOnce(&mut dyn Table, &mut Pager) -> Result<R>,
) -> Result<R> {
    if pager.virtual_table(table).is_none() {
        ensure_builtins();
        let module_ref = ext::find_module(module).ok_or_else(|| ext::no_such_module(module))?;
        let instance = module_ref.connect_named(pager, table, args)?;
        pager.connect_virtual_table(table, instance);
    }
    let mut instance = pager
        .take_virtual_table(table)
        .expect("the instance was just connected or cached");
    let result = f(instance.as_mut(), pager);
    pager.put_virtual_table(table, instance);
    result
}

/// Takes a table instance out of the pager cache, connecting it if needed.
fn write_instance(pager: &mut Pager, vtab: &VTabInfo) -> Result<Box<dyn Table>> {
    if let Some(table) = pager.take_virtual_table(&vtab.table) {
        Ok(table)
    } else {
        ensure_builtins();
        let module =
            ext::find_module(&vtab.module).ok_or_else(|| ext::no_such_module(&vtab.module))?;
        module.connect_named(pager, &vtab.table, &vtab.args)
    }
}

/// The schema of a named virtual table, connecting it if needed.
pub(in crate::exec) fn table_schema_cached(
    pager: &mut Pager,
    table: &str,
    module: &str,
    args: &[Value],
) -> Result<TableSchema> {
    with_table(pager, table, module, args, |instance, _pager| {
        Ok(instance.schema().clone())
    })
}

/// Materializes a virtual table or table-valued function.
///
/// `function_args` are the values of a table-valued function's arguments;
/// they are offered as equality constraints on the module's trailing hidden
/// columns, exactly as SQLite's planner does.
pub(in crate::exec) fn materialize(
    pager: &mut Pager,
    module_name: &str,
    connect_args: &[Value],
    function_args: &[Value],
    alias: &str,
    filter: Option<&Expr>,
    outer: Option<&RowContext<'_>>,
) -> Result<Source> {
    ensure_builtins();
    let module_ref =
        ext::find_module(module_name).ok_or_else(|| ext::no_such_module(module_name))?;
    let mut table = module_ref.connect_named(pager, module_name, connect_args)?;
    run_table(table.as_mut(), pager, function_args, alias, filter, outer)
}

/// Builds planner constraints from the WHERE clause and function arguments.
fn build_constraints(
    schema: &TableSchema,
    alias: &str,
    filter: Option<&Expr>,
    function_args: &[Value],
) -> (Vec<Constraint>, Vec<Option<Expr>>) {
    let width = schema.columns.len();
    let mut constraints = Vec::new();
    let mut arguments: Vec<Option<Expr>> = Vec::new();
    if let Some(filter) = filter {
        for conjunct in split_conjuncts(filter) {
            if let Some((column, op, rhs)) = constraint_from_expr(conjunct, schema, alias) {
                constraints.push(Constraint {
                    column,
                    op,
                    usable: true,
                });
                arguments.push(rhs.cloned());
            }
        }
    }
    // Table-valued function arguments bind to the hidden columns at the end
    // of the declaration, in order.
    let first_hidden = schema
        .columns
        .iter()
        .position(|column| column.hidden != Hidden::No)
        .unwrap_or(width.saturating_sub(function_args.len()));
    for (offset, value) in function_args.iter().enumerate() {
        let column = first_hidden + offset;
        if column >= width {
            break;
        }
        constraints.push(Constraint {
            column,
            op: ConstraintOp::Eq,
            usable: true,
        });
        arguments.push(Some(Expr::Literal(literal_of(value))));
    }
    (constraints, arguments)
}

/// Builds a [`Source`] from a finished cursor.
fn source_from_cursor(
    mut cursor: Box<dyn Cursor>,
    schema: &TableSchema,
    alias: &str,
) -> Result<Source> {
    let width = schema.columns.len();
    let mut rows = Vec::new();
    while !cursor.eof() {
        let mut values = Vec::with_capacity(width);
        for column in 0..width {
            values.push(cursor.column(column)?);
        }
        let rowid = cursor.rowid().ok();
        rows.push(SourceRow {
            values,
            rowids: vec![rowid],
        });
        cursor.next()?;
    }
    let aux = cursor.auxiliary();
    let mut source_table = SourceTable::new(
        alias.to_owned(),
        schema
            .columns
            .iter()
            .map(|column| column.name.clone())
            .collect(),
        vec![Collation::Binary; width],
        schema
            .columns
            .iter()
            .map(|column| affinity_of(&column.decl_type))
            .collect(),
    )
    .with_rowid(true)
    .with_aux(aux);
    for (index, column) in schema.columns.iter().enumerate() {
        source_table.wildcard_hidden[index] = column.hidden != Hidden::No;
    }
    Ok(Source {
        tables: vec![source_table],
        rows,
    })
}

/// Scans a named virtual table, using its cached instance.
pub(in crate::exec) fn scan_named(
    pager: &mut Pager,
    vtab: &VTabInfo,
    alias: &str,
    filter: Option<&Expr>,
) -> Result<Source> {
    let (schema, plan, mut cursor, arguments) = with_table(
        pager,
        &vtab.table,
        &vtab.module,
        &vtab.args,
        |table, pager| {
            table.set_alias(alias);
            table.refresh(pager)?;
            let schema = table.schema().clone();
            let (constraints, arguments) = build_constraints(&schema, alias, filter, &[]);
            let plan = table.best_index(&constraints, &[])?;
            let cursor = table.open_with_pager(pager)?;
            Ok((schema, plan, cursor, arguments))
        },
    )?;
    let mut args = Vec::new();
    for position in &plan.used {
        let Some(Some(expr)) = arguments.get(*position) else {
            args.push(Value::Null);
            continue;
        };
        args.push(eval_tvf_arg(pager, expr, None)?);
    }
    cursor.filter_with_pager(pager, plan.idx_num, plan.idx_str.as_deref(), &args)?;
    source_from_cursor(cursor, &schema, alias)
}

/// Plans and runs one connected virtual table.
pub(in crate::exec) fn run_table(
    table: &mut dyn Table,
    pager: &mut Pager,
    function_args: &[Value],
    alias: &str,
    filter: Option<&Expr>,
    outer: Option<&RowContext<'_>>,
) -> Result<Source> {
    table.set_alias(alias);
    table.refresh(pager)?;
    let schema = table.schema().clone();
    let (constraints, arguments) = build_constraints(&schema, alias, filter, function_args);
    let plan = table.best_index(&constraints, &[])?;
    let mut cursor = table.open_with_pager(pager)?;

    let mut args = Vec::new();
    for position in &plan.used {
        let Some(Some(expr)) = arguments.get(*position) else {
            args.push(Value::Null);
            continue;
        };
        args.push(eval_tvf_arg(pager, expr, outer)?);
    }
    cursor.filter_with_pager(pager, plan.idx_num, plan.idx_str.as_deref(), &args)?;
    source_from_cursor(cursor, &schema, alias)
}

/// Evaluates a table-valued function argument.
fn eval_tvf_arg(pager: &mut Pager, expr: &Expr, outer: Option<&RowContext<'_>>) -> Result<Value> {
    match outer {
        Some(outer) => {
            let context = RowContext::nested(&[], Some(outer));
            eval::eval(expr, &context)
        }
        None => eval_constant_query(pager, expr),
    }
}

/// Converts a value back into a literal expression, for synthetic
/// constraints.
fn literal_of(value: &Value) -> Literal {
    match value {
        Value::Null => Literal::Null,
        Value::Integer(value) => Literal::Integer(*value),
        Value::Real(value) => Literal::Real(*value),
        Value::Text(value) => Literal::Text(value.clone()),
        Value::Blob(value) => Literal::Blob(value.clone()),
    }
}

/// Extracts a column constraint from a WHERE conjunct.
fn constraint_from_expr<'a>(
    expr: &'a Expr,
    schema: &TableSchema,
    alias: &str,
) -> Option<(usize, ConstraintOp, Option<&'a Expr>)> {
    let column_index = |expr: &Expr| -> Option<usize> {
        let Expr::Column { table, name } = expr else {
            return None;
        };
        if let Some(table) = table
            && !table.eq_ignore_ascii_case(alias)
        {
            return None;
        }
        schema
            .columns
            .iter()
            .position(|column| column.name.eq_ignore_ascii_case(name))
    };
    match expr {
        Expr::Binary { left, op, right } => {
            let constraint_op = match op {
                BinaryOp::Eq => ConstraintOp::Eq,
                BinaryOp::Gt => ConstraintOp::Gt,
                BinaryOp::LtEq => ConstraintOp::Le,
                BinaryOp::Lt => ConstraintOp::Lt,
                BinaryOp::GtEq => ConstraintOp::Ge,
                BinaryOp::NotEq => ConstraintOp::Ne,
                BinaryOp::Match => ConstraintOp::Match,
                BinaryOp::Glob => ConstraintOp::Glob,
                BinaryOp::Regexp => ConstraintOp::Regexp,
                BinaryOp::Is => ConstraintOp::Is,
                BinaryOp::IsNot => ConstraintOp::IsNot,
                _ => return None,
            };
            if matches!(right.as_ref(), Expr::Literal(Literal::Null))
                && let Some(column) = column_index(left)
            {
                let op = match constraint_op {
                    ConstraintOp::Is => ConstraintOp::IsNull,
                    ConstraintOp::IsNot => ConstraintOp::IsNotNull,
                    other => other,
                };
                return Some((column, op, None));
            }
            if let Some(column) = column_index(left) {
                return Some((column, constraint_op, Some(right)));
            }
            if let Some(column) = column_index(right) {
                let flipped = match constraint_op {
                    ConstraintOp::Gt => ConstraintOp::Lt,
                    ConstraintOp::Lt => ConstraintOp::Gt,
                    ConstraintOp::Ge => ConstraintOp::Le,
                    ConstraintOp::Le => ConstraintOp::Ge,
                    other => other,
                };
                return Some((column, flipped, Some(left)));
            }
            None
        }
        _ => None,
    }
}

/// Maps a virtual-table declared type to an affinity.
///
/// An empty virtual-table declaration means "no type" (BLOB affinity); it is
/// not the explicit empty type name accepted in a real CREATE TABLE.
fn affinity_of(decl_type: &str) -> Affinity {
    Affinity::of_type((!decl_type.is_empty()).then_some(decl_type))
}

/// A toy module exercising the framework end to end.
pub struct ToyModule;

/// A toy table: rows a module keeps in memory.
pub struct ToyTable {
    schema: TableSchema,
    values: Vec<Vec<Value>>,
}

impl Module for ToyModule {
    fn name(&self) -> &'static str {
        "toy"
    }

    fn connect(&self, args: &[Value]) -> Result<Box<dyn Table>> {
        let count = match args.first() {
            Some(Value::Integer(count)) => (*count).max(0) as usize,
            Some(Value::Text(text)) => text.parse::<i64>().unwrap_or(0).max(0) as usize,
            _ => 3,
        };
        let schema = TableSchema::new(vec![
            ext::Column::new("value", "INTEGER"),
            ext::Column::hidden("arg", "TEXT"),
        ]);
        let values = (0..count)
            .map(|index| vec![Value::Integer(index as i64), Value::Null])
            .collect();
        Ok(Box::new(ToyTable { schema, values }))
    }
}

impl Table for ToyTable {
    fn schema(&self) -> &TableSchema {
        &self.schema
    }

    fn best_index(
        &mut self,
        constraints: &[Constraint],
        _order_by: &[OrderBy],
    ) -> Result<IndexInfo> {
        let mut info = IndexInfo {
            estimated_cost: self.values.len() as f64,
            estimated_rows: self.values.len() as i64,
            ..IndexInfo::default()
        };
        for (position, constraint) in constraints.iter().enumerate() {
            if constraint.usable && constraint.column == 0 && constraint.op == ConstraintOp::Eq {
                info.used.push(position);
                info.omit.push(position);
                info.idx_num = 1;
                info.estimated_cost = 1.0;
                info.estimated_rows = 1;
                break;
            }
        }
        Ok(info)
    }

    fn open(&mut self) -> Result<Box<dyn Cursor>> {
        Ok(Box::new(ToyCursor {
            rows: self
                .values
                .iter()
                .enumerate()
                .map(|(index, values)| (index as i64 + 1, values.clone()))
                .collect(),
            position: 0,
        }))
    }

    fn update(&mut self, args: &[Value]) -> Result<Option<i64>> {
        let old = match args.first() {
            Some(Value::Integer(rowid)) => Some(*rowid),
            _ => None,
        };
        let new = match args.get(1) {
            Some(Value::Integer(rowid)) => Some(*rowid),
            _ => None,
        };
        let values = args.get(2..).unwrap_or_default().to_vec();
        match (old, new) {
            (None, _) => {
                self.values.push(values);
                Ok(Some(self.values.len() as i64))
            }
            (Some(rowid), None) => {
                let index = usize::try_from(rowid - 1).unwrap_or(usize::MAX);
                if index < self.values.len() {
                    self.values.remove(index);
                }
                Ok(None)
            }
            (Some(rowid), Some(new)) => {
                let index = usize::try_from(rowid - 1).unwrap_or(usize::MAX);
                if index < self.values.len() {
                    self.values[index] = values;
                }
                Ok(Some(new))
            }
        }
    }
}

/// Cursor over the toy table.
pub struct ToyCursor {
    rows: Vec<(i64, Vec<Value>)>,
    position: usize,
}

impl Cursor for ToyCursor {
    fn filter(&mut self, idx_num: i64, _idx_str: Option<&str>, args: &[Value]) -> Result<()> {
        if idx_num == 1
            && let Some(wanted) = args.first()
        {
            self.rows.retain(|(_, row)| row.first() == Some(wanted));
        }
        self.position = 0;
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        self.position += 1;
        Ok(())
    }

    fn eof(&self) -> bool {
        self.position >= self.rows.len()
    }

    fn column(&mut self, column: usize) -> Result<Value> {
        Ok(self
            .rows
            .get(self.position)
            .and_then(|(_, row)| row.get(column))
            .cloned()
            .unwrap_or(Value::Null))
    }

    fn rowid(&mut self) -> Result<i64> {
        Ok(self.rows.get(self.position).map_or(0, |(rowid, _)| *rowid))
    }
}


/// Builds the `(rowid, column values)` rows a virtual-table insert feeds in.
fn build_virtual_insert_rows(
    pager: &mut Pager,
    insert: &Insert,
    schema: &TableSchema,
    table_name: &str,
    targets: &[WriteTarget],
    named: bool,
) -> Result<Vec<(Value, Vec<Value>)>> {
match &insert.source {
    InsertSource::Values(rows) => {
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            if row.len() != targets.len() {
                return Err(insert_width_error(
                    table_name,
                    targets.len(),
                    row.len(),
                    named,
                ));
            }
            let mut values = vec![Value::Null; schema.columns.len()];
            let mut rowid = Value::Null;
            for (expr, target) in row.iter().zip(targets) {
                let value = eval_row(expr, table_name, &schema, &[], None)?;
                match target {
                    WriteTarget::Column(column) => values[*column] = value,
                    WriteTarget::Rowid => rowid = rowid_value(&value)?,
                }
            }
            out.push((rowid, values));
        }
        Ok(out)
    }
    InsertSource::Select(query) => {
        let result = match query.as_ref() {
            Query::Select(select) => execute_select(pager, select)?,
            Query::Compound(compound) => execute_compound(pager, compound)?,
        };
        if result.columns.len() != targets.len() {
            return Err(insert_width_error(
                table_name,
                targets.len(),
                result.columns.len(),
                named,
            ));
        }
        let mut out = Vec::with_capacity(result.rows.len());
        for row in result.rows {
            let mut values = vec![Value::Null; schema.columns.len()];
            let mut rowid = Value::Null;
            for (value, target) in row.into_iter().zip(targets) {
                match target {
                    WriteTarget::Column(column) => values[*column] = value,
                    WriteTarget::Rowid => rowid = rowid_value(&value)?,
                }
            }
            out.push((rowid, values));
        }
        Ok(out)
    }
    InsertSource::DefaultValues => {
        Ok(vec![(Value::Null, vec![Value::Null; schema.columns.len()])])
    }
}
}

