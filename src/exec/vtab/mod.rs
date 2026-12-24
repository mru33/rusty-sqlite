//! Virtual-table execution glue: connecting modules, planning constraints
//! and materializing rows into an executor [`Source`].

mod dbstat;
mod json;
mod pragma;
mod series;
mod tables;

pub(in crate::exec) use pragma::{is_pragma_function, materialize_pragma_function};

use crate::{
    ext::{
        self, Constraint, ConstraintOp, Cursor, Hidden, IndexInfo, Module, OrderBy, Table,
        TableSchema,
    },
    sql::ast::{
        BinaryOp, CreateVirtualTable, Delete, Expr, Insert, InsertSource, Query, Statement, Update,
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

/// The columns a plain `INSERT INTO t VALUES(...)` fills.
fn insert_columns(schema: &TableSchema, written: &[String]) -> Result<Vec<usize>> {
    if written.is_empty() {
        return Ok((0..schema.columns.len())
            .filter(|index| schema.columns[*index].hidden == Hidden::No)
            .collect());
    }
    written
        .iter()
        .map(|name| {
            schema
                .columns
                .iter()
                .position(|column| column.name.eq_ignore_ascii_case(name))
                .ok_or_else(|| Error::Message(format!("table has no column named {name}")))
        })
        .collect()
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
    let hidden: Vec<bool> = schema
        .columns
        .iter()
        .map(|column| column.hidden != Hidden::No)
        .collect();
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
    };
    let tables = [table_row];
    let context = RowContext::new(&tables);
    eval::eval(expr, &context)
}

/// Executes an INSERT against a virtual table.
pub(in crate::exec) fn execute_insert_virtual(
    pager: &mut Pager,
    vtab: &VTabInfo,
    insert: &Insert,
) -> Result<QueryResult> {
    if !insert.returning.is_empty() {
        return Err(Error::Unsupported("RETURNING on a virtual table"));
    }
    let schema = table_schema_cached(pager, &vtab.table, &vtab.module, &vtab.args)?;
    let targets = insert_columns(&schema, &insert.columns)?;
    let rows: Vec<Vec<Value>> = match &insert.source {
        InsertSource::Values(rows) => {
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let mut values = vec![Value::Null; schema.columns.len()];
                for (expr, column) in row.iter().zip(&targets) {
                    values[*column] = eval_row(expr, &vtab.table, &schema, &[], None)?;
                }
                out.push(values);
            }
            out
        }
        InsertSource::Select(query) => {
            let result = match query.as_ref() {
                Query::Select(select) => execute_select(pager, select)?,
                Query::Compound(compound) => execute_compound(pager, compound)?,
            };
            let mut out = Vec::with_capacity(result.rows.len());
            for row in result.rows {
                let mut values = vec![Value::Null; schema.columns.len()];
                for (value, column) in row.into_iter().zip(&targets) {
                    values[*column] = value;
                }
                out.push(values);
            }
            out
        }
        InsertSource::DefaultValues => vec![vec![Value::Null; schema.columns.len()]],
    };
    let table = table_instance(pager, &vtab.table, &vtab.module, &vtab.args)?;
    for values in rows {
        let mut args = vec![Value::Null, Value::Null];
        args.extend(values);
        table.update(&args)?;
    }
    Ok(QueryResult {
        columns: Vec::new(),
        rows: Vec::new(),
    })
}

/// Executes an UPDATE against a virtual table.
pub(in crate::exec) fn execute_update_virtual(
    pager: &mut Pager,
    vtab: &VTabInfo,
    update: &Update,
) -> Result<QueryResult> {
    let schema = table_schema_cached(pager, &vtab.table, &vtab.module, &vtab.args)?;
    let source = scan_named(pager, vtab, &vtab.table, update.filter.as_ref())?;
    let columns: Vec<String> = source.tables[0].columns.clone();
    let mut changes = Vec::new();
    for row in &source.rows {
        if let Some(filter) = &update.filter
            && !eval::is_truthy(&eval_row(
                filter,
                &vtab.table,
                &schema,
                &row.values,
                row.rowids.first().copied().flatten(),
            )?)
        {
            continue;
        }
        let rowid = row.rowids.first().copied().flatten();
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
                let Some(index) = columns
                    .iter()
                    .position(|column| column.eq_ignore_ascii_case(name))
                else {
                    return Err(Error::Message(format!("no such column: {name}")));
                };
                values[index] = value;
            }
        }
        changes.push((rowid, values));
    }
    let table = table_instance(pager, &vtab.table, &vtab.module, &vtab.args)?;
    for (rowid, values) in changes {
        let mut args = vec![
            rowid.map_or(Value::Null, Value::Integer),
            rowid.map_or(Value::Null, Value::Integer),
        ];
        args.extend(values);
        table.update(&args)?;
    }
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
    let schema = table_schema_cached(pager, &vtab.table, &vtab.module, &vtab.args)?;
    let source = scan_named(pager, vtab, &vtab.table, delete.filter.as_ref())?;
    let mut rowids = Vec::new();
    for row in &source.rows {
        if let Some(filter) = &delete.filter
            && !eval::is_truthy(&eval_row(
                filter,
                &vtab.table,
                &schema,
                &row.values,
                row.rowids.first().copied().flatten(),
            )?)
        {
            continue;
        }
        rowids.push(row.rowids.first().copied().flatten());
    }
    let table = table_instance(pager, &vtab.table, &vtab.module, &vtab.args)?;
    for rowid in rowids {
        let mut args = vec![rowid.map_or(Value::Null, Value::Integer), Value::Null];
        args.extend(vec![Value::Null; schema.columns.len()]);
        table.update(&args)?;
    }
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

/// Registers the modules built into the engine.
pub(in crate::exec) fn ensure_builtins() {
    ext::register_module(&TOY);
    ext::register_module(&JSON_EACH);
    ext::register_module(&JSON_TREE);
    ext::register_module(&GENERATE_SERIES);
    ext::register_module(&DBSTAT);
    ext::register_module(&DBPAGE);
    ext::register_module(&TABLES_USED);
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

/// Connects to a module, opening one table instance.
pub(in crate::exec) fn connect(module: &str, args: &[Value]) -> Result<Box<dyn Table>> {
    ensure_builtins();
    let module = ext::find_module(module).ok_or_else(|| ext::no_such_module(module))?;
    module.connect(args)
}

/// Creates a new table instance through a module.
pub(in crate::exec) fn create(module: &str, args: &[Value]) -> Result<Box<dyn Table>> {
    ensure_builtins();
    let module = ext::find_module(module).ok_or_else(|| ext::no_such_module(module))?;
    if module.eponymous_only() {
        // SQLite reports an eponymous-only module as missing here.
        return Err(ext::no_such_module(module.name()));
    }
    module.create(args)
}

/// A module's table schema, used by `PRAGMA table_info` and FROM planning.
pub(in crate::exec) fn table_schema(module: &str, args: &[Value]) -> Result<TableSchema> {
    let table = connect(module, args)?;
    Ok(table.schema().clone())
}

/// The live instance of a named virtual table, connected on first use.
pub(in crate::exec) fn table_instance<'a>(
    pager: &'a mut Pager,
    table: &str,
    module: &str,
    args: &[Value],
) -> Result<&'a mut Box<dyn Table>> {
    if pager.virtual_table(table).is_none() {
        ensure_builtins();
        let module_ref = ext::find_module(module).ok_or_else(|| ext::no_such_module(module))?;
        let instance = module_ref.connect_with_pager(pager, args)?;
        pager.connect_virtual_table(table, instance);
    }
    Ok(pager
        .virtual_table(table)
        .expect("the instance was just connected"))
}

/// The schema of a named virtual table, connecting it if needed.
pub(in crate::exec) fn table_schema_cached(
    pager: &mut Pager,
    table: &str,
    module: &str,
    args: &[Value],
) -> Result<TableSchema> {
    Ok(table_instance(pager, table, module, args)?.schema().clone())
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
    let mut table = module_ref.connect_with_pager(pager, connect_args)?;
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
    );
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
    let (schema, plan, mut cursor) = {
        let table = table_instance(pager, &vtab.table, &vtab.module, &vtab.args)?;
        let schema = table.schema().clone();
        let (constraints, arguments) = build_constraints(&schema, alias, filter, &[]);
        let plan = table.best_index(&constraints, &[])?;
        let cursor = table.open()?;
        let _ = arguments;
        (schema, plan, cursor)
    };
    let (_, arguments) = build_constraints(&schema, alias, filter, &[]);
    let mut args = Vec::new();
    for position in &plan.used {
        let Some(Some(expr)) = arguments.get(*position) else {
            args.push(Value::Null);
            continue;
        };
        args.push(eval_tvf_arg(pager, expr, None)?);
    }
    cursor.filter(plan.idx_num, plan.idx_str.as_deref(), &args)?;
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
    let schema = table.schema().clone();
    let (constraints, arguments) = build_constraints(&schema, alias, filter, function_args);
    let plan = table.best_index(&constraints, &[])?;
    let mut cursor = table.open()?;

    let mut args = Vec::new();
    for position in &plan.used {
        let Some(Some(expr)) = arguments.get(*position) else {
            args.push(Value::Null);
            continue;
        };
        args.push(eval_tvf_arg(pager, expr, outer)?);
    }
    cursor.filter(plan.idx_num, plan.idx_str.as_deref(), &args)?;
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

/// Maps a declared type to an affinity.
fn affinity_of(decl_type: &str) -> Affinity {
    Affinity::of_type(Some(decl_type))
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
