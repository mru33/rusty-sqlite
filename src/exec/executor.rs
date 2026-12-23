//! Query execution: scans, filtering, sorting, projection and limits for
//! single-table SELECTs, plus INSERT and CREATE TABLE.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{BTreeSet, BinaryHeap, HashMap, VecDeque};
use std::rc::Rc;

use crate::{
    error::{Error, Result},
    sql::{
        ast::{
            AlterTable, AlterTableAction, AutoIndex, BinaryOp, Compound, CompoundOp,
            ConflictAction, CreateIndex, CreateTable, CreateTrigger, CreateView, Delete, DropIndex,
            DropTable, DropTrigger, DropView, Expr, ForeignKey, ForeignKeyAction, FrameBound,
            FrameExclude, FrameSpec, FrameUnits, GeneratedColumn, GeneratedKind, IndexOrigin,
            IndexedColumn, Insert, InsertSource, JoinConstraint, JoinKind, Literal, OrderTerm,
            Query, RaiseAction, RecursiveCte, Select, SelectItem, Statement, TableDef, TableRef,
            TableSource, TriggerTiming, Update, Upsert, UpsertAction, UpsertTarget, WindowDef,
            WindowSpec, With,
        },
        parser,
    },
    storage::{
        btree::{self, IndexCursor},
        btree_write,
        btree_write::BtreeWriter,
        free,
        keyinfo::{KeyField, KeyInfo},
        pager::{Pager, PendingForeignKeyCheck},
        record::{self, Affinity, Collation, Value},
        schema, table,
    },
};

use super::accumulator::Accumulator;
use super::alter;
use super::eval::{self, RowContext, SubqueryHooks, TableRow};
use super::params::{Params, bind_parameters};
use super::pragma;
use super::sequence;
use super::trigger::{self, Event as TriggerEvent, Outcome as TriggerOutcome, RowImage};
use super::vacuum;
use super::values::{hash_values, values_equal};
use super::vector::{
    BatchSource, ColumnLayout, DEFAULT_BATCH_ROWS,
    aggregate::{AggregateSpec, HashAggregate, aggregate_column_name, group_column_name},
    filter::Filter,
    project::Project,
    scan::{ScanSpec, TableScan},
};

/// The result of a query.
#[derive(Debug, Clone, PartialEq)]
pub struct QueryResult {
    /// Output column names.
    pub columns: Vec<String>,
    /// Output rows.
    pub rows: Vec<Vec<Value>>,
}

/// A subquery's cached result: column metadata and rows.
type CachedSubquery = (Vec<eval::SubqueryColumn>, Vec<Vec<Value>>);

thread_local! {
    /// Results of uncorrelated subqueries, alive only while a top-level
    /// SELECT runs. Keyed by the query's address and whether only the first
    /// row was requested.
    static SUBQUERY_CACHE: RefCell<Option<HashMap<(String, bool), CachedSubquery>>> =
        const { RefCell::new(None) };
    /// The one-row bindings of the recursive tables currently being expanded,
    /// innermost last.
    static RECURSIVE_BINDINGS: RefCell<Vec<RecursiveBinding>> =
        const { RefCell::new(Vec::new()) };
}

/// One row bound to a recursive table while its recursive arm runs.
struct RecursiveBinding {
    name: String,
    columns: Vec<String>,
    collations: Vec<Collation>,
    affinities: Vec<Affinity>,
    values: Vec<Value>,
}

/// Pops a recursive binding when the arm that pushed it finishes.
struct BindingGuard;

impl Drop for BindingGuard {
    fn drop(&mut self) {
        RECURSIVE_BINDINGS.with(|bindings| {
            bindings.borrow_mut().pop();
        });
    }
}

fn push_binding(binding: RecursiveBinding) -> BindingGuard {
    RECURSIVE_BINDINGS.with(|bindings| bindings.borrow_mut().push(binding));
    BindingGuard
}

/// Executes a single SQL statement.
///
/// Every statement outside an explicit transaction runs in its own implicit
/// transaction, so a failure discards its partial changes.
///
/// Parameters are left unbound, so they evaluate to `NULL`; use
/// [`execute_with_params`] to bind values.
pub fn execute(pager: &mut Pager, sql: &str) -> Result<QueryResult> {
    execute_with_params(pager, sql, &Params::new())
}

/// Executes a single SQL statement with bound parameters.
///
/// Parameters are substituted with their bound values before execution;
/// unbound parameters evaluate to `NULL`.
pub fn execute_with_params(pager: &mut Pager, sql: &str, params: &Params) -> Result<QueryResult> {
    let mut statement = parser::parse_statement(sql)?;
    bind_parameters(&mut statement, params);
    execute_parsed(pager, &statement)
}

/// Executes every statement in `sql`, in order, returning each result.
///
/// Statements are parsed and executed one at a time, so earlier statements
/// take effect even when a later one fails to parse.
///
/// Parameters are left unbound, so they evaluate to `NULL`; use
/// [`execute_all_with_params`] to bind values.
pub fn execute_all(pager: &mut Pager, sql: &str) -> Result<Vec<QueryResult>> {
    execute_all_with_params(pager, sql, &Params::new())
}

/// Executes every statement in `sql` with bound parameters.
///
/// Each statement is bound and executed in turn; parameter numbering
/// restarts for every statement.
pub fn execute_all_with_params(
    pager: &mut Pager,
    sql: &str,
    params: &Params,
) -> Result<Vec<QueryResult>> {
    let mut statements = parser::Statements::new(sql)?;
    let mut results = Vec::new();
    while let Some(mut statement) = statements.next_statement()? {
        bind_parameters(&mut statement, params);
        results.push(execute_parsed(pager, &statement)?);
    }
    Ok(results)
}

/// Name of the savepoint that isolates one statement inside a transaction.
const STATEMENT_SAVEPOINT: &str = "__rusty_statement__";

fn execute_parsed(pager: &mut Pager, statement: &Statement) -> Result<QueryResult> {
    if is_transaction_control(statement)
        || matches!(
            statement,
            Statement::Vacuum(_) | Statement::Attach(_) | Statement::Detach(_)
        )
    {
        return execute_statement(pager, statement);
    }
    if !pager.is_writable() {
        return execute_statement(pager, statement);
    }

    if !pager.in_transaction() {
        pager.begin()?;
        return match execute_statement(pager, statement) {
            Ok(result) => {
                if let Err(err) = finish_statement_foreign_keys(pager)
                    .and_then(|()| check_commit_foreign_keys(pager))
                {
                    let _ = pager.rollback();
                    return Err(err);
                }
                pager.commit_transaction()?;
                Ok(result)
            }
            Err(err) => {
                // FAIL keeps the changes the statement already made.
                match raise_action(&err) {
                    Some(RaiseAction::Fail) => pager.commit_transaction()?,
                    Some(RaiseAction::Rollback) => {
                        let _ = pager.rollback();
                    }
                    _ => {
                        if matches!(conflict_action(&err), Some(ConflictAction::Fail)) {
                            pager.commit_transaction()?;
                        } else {
                            let _ = pager.rollback();
                        }
                    }
                }
                Err(err)
            }
        };
    }

    // Inside an explicit transaction, isolate the statement so ABORT can
    // undo just its changes.
    if !may_write(statement) {
        return execute_statement(pager, statement);
    }
    pager.savepoint(STATEMENT_SAVEPOINT)?;
    match execute_statement(pager, statement) {
        Ok(result) => match finish_statement_foreign_keys(pager) {
            Ok(()) => {
                pager.release(STATEMENT_SAVEPOINT)?;
                Ok(result)
            }
            Err(err) => {
                let _ = pager.rollback_to(STATEMENT_SAVEPOINT);
                let _ = pager.release(STATEMENT_SAVEPOINT);
                Err(err)
            }
        },
        Err(err) => {
            let action = raise_action(&err);
            let conflict = conflict_action(&err);
            if matches!(action, Some(RaiseAction::Fail))
                || matches!(conflict, Some(ConflictAction::Fail))
            {
                pager.release(STATEMENT_SAVEPOINT)?;
            } else if matches!(action, Some(RaiseAction::Rollback))
                || matches!(conflict, Some(ConflictAction::Rollback))
            {
                let _ = pager.rollback();
            } else {
                let _ = pager.rollback_to(STATEMENT_SAVEPOINT);
                let _ = pager.release(STATEMENT_SAVEPOINT);
            }
            Err(err)
        }
    }
}

fn raise_action(err: &Error) -> Option<RaiseAction> {
    match err {
        Error::Raise { action, .. } => Some(*action),
        _ => None,
    }
}

fn conflict_action(err: &Error) -> Option<ConflictAction> {
    match err {
        Error::Conflict { action, .. } => Some(*action),
        _ => None,
    }
}

fn may_write(statement: &Statement) -> bool {
    matches!(
        statement,
        Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_)
            | Statement::CreateTable(_)
            | Statement::CreateIndex(_)
            | Statement::CreateView(_)
            | Statement::CreateTrigger(_)
            | Statement::DropTable(_)
            | Statement::DropIndex(_)
            | Statement::DropView(_)
            | Statement::DropTrigger(_)
            | Statement::AlterTable(_)
            | Statement::Pragma(_)
    )
}

fn is_transaction_control(statement: &Statement) -> bool {
    matches!(
        statement,
        Statement::Begin
            | Statement::Commit
            | Statement::Rollback
            | Statement::Savepoint(_)
            | Statement::Release(_)
            | Statement::RollbackTo(_)
    )
}

#[allow(clippy::too_many_lines)]
pub(super) fn execute_statement(pager: &mut Pager, statement: &Statement) -> Result<QueryResult> {
    match statement {
        Statement::Select(select) => execute_select(pager, select),
        Statement::Compound(compound) => execute_compound(pager, compound),
        Statement::Insert(insert) => execute_insert(pager, insert),
        Statement::CreateTable(create) => {
            execute_create_table(pager, create)?;
            Ok(QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            })
        }
        Statement::CreateIndex(create) => {
            execute_create_index(pager, create)?;
            Ok(QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            })
        }
        Statement::DropTable(drop_table) => {
            execute_drop_table(pager, drop_table)?;
            Ok(QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            })
        }
        Statement::AlterTable(alter) => {
            execute_alter_table(pager, alter)?;
            Ok(QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            })
        }
        Statement::DropIndex(drop_index) => {
            execute_drop_index(pager, drop_index)?;
            Ok(QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            })
        }
        Statement::CreateView(create) => {
            execute_create_view(pager, create)?;
            Ok(QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            })
        }
        Statement::DropView(drop_view) => {
            execute_drop_view(pager, drop_view)?;
            Ok(QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            })
        }
        Statement::CreateTrigger(create) => {
            execute_create_trigger(pager, create)?;
            Ok(QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            })
        }
        Statement::DropTrigger(drop_trigger) => {
            execute_drop_trigger(pager, drop_trigger)?;
            Ok(QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            })
        }
        Statement::Update(update) => execute_update(pager, update),
        Statement::Delete(delete) => execute_delete(pager, delete),
        Statement::Begin => {
            pager.begin()?;
            pager.mark_explicit_transaction();
            Ok(QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            })
        }
        Statement::Commit => {
            check_commit_foreign_keys(pager)?;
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
        Statement::Savepoint(name) => {
            pager.savepoint(name)?;
            Ok(QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            })
        }
        Statement::Release(name) => {
            pager.release(name)?;
            Ok(QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            })
        }
        Statement::RollbackTo(name) => {
            pager.rollback_to(name)?;
            Ok(QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            })
        }
        Statement::Pragma(pragma) => pragma::execute(pager, pragma),
        Statement::Attach(attach) => {
            execute_attach(pager, attach)?;
            Ok(empty_result())
        }
        Statement::Detach(detach) => {
            pager.detach(&detach.name)?;
            Ok(empty_result())
        }
        Statement::Vacuum(vacuum_statement) => {
            vacuum::execute(pager, vacuum_statement)?;
            Ok(QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            })
        }
    }
}

/// Which database a name resolves to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DatabaseTarget {
    /// The main database.
    Main,
    /// An attached database, by attach-order index.
    Attached(usize),
}

impl DatabaseTarget {
    fn is_main(self) -> bool {
        matches!(self, Self::Main)
    }
}

/// Runs `f` against the pager of `target`.
fn with_database<R>(
    pager: &mut Pager,
    target: DatabaseTarget,
    f: impl FnOnce(&mut Pager) -> Result<R>,
) -> Result<R> {
    match target {
        DatabaseTarget::Main => f(pager),
        DatabaseTarget::Attached(index) => {
            let sub = pager
                .attached_mut(index)
                .ok_or(Error::TableNotFound(String::new()))?;
            f(sub)
        }
    }
}

/// Whether a database holds a table or view named `name`.
fn schema_has_object(pager: &mut Pager, name: &str) -> Result<bool> {
    if name.eq_ignore_ascii_case("sqlite_schema") || name.eq_ignore_ascii_case("sqlite_master") {
        return Ok(true);
    }
    let entries = schema::load(pager)?;
    Ok(entries.iter().any(|entry| {
        matches!(entry.kind.as_str(), "table" | "view") && entry.name.eq_ignore_ascii_case(name)
    }))
}

/// Resolves a table reference for SELECT-like statements.
///
/// Unqualified names search main, then attached databases in attach order.
/// A qualified name must name a known database and an existing object.
fn resolve_table_database(
    pager: &mut Pager,
    schema_name: Option<&str>,
    name: &str,
) -> Result<DatabaseTarget> {
    if let Some(schema_name) = schema_name {
        let target = if schema_name.eq_ignore_ascii_case("main") {
            DatabaseTarget::Main
        } else if let Some(index) = pager.attached_index(schema_name) {
            DatabaseTarget::Attached(index)
        } else {
            return Err(Error::TableNotFound(format!("{schema_name}.{name}")));
        };
        let exists = with_database(pager, target, |sub| schema_has_object(sub, name))?;
        if !exists {
            return Err(Error::TableNotFound(format!("{schema_name}.{name}")));
        }
        return Ok(target);
    }
    if schema_has_object(pager, name)? {
        return Ok(DatabaseTarget::Main);
    }
    for index in 0..pager.attached_databases().len() {
        if let Some(sub) = pager.attached_mut(index)
            && schema_has_object(sub, name)?
        {
            return Ok(DatabaseTarget::Attached(index));
        }
    }
    Err(Error::TableNotFound(name.to_owned()))
}

/// Rejects a DML target in an attached database.
///
/// Attached databases are read-only in this phase, so a write there is
/// refused before anything is changed.
fn ensure_writable_target(pager: &mut Pager, schema_name: Option<&str>, name: &str) -> Result<()> {
    let Some(schema_name) = schema_name else {
        if schema_has_object(pager, name)? {
            return Ok(());
        }
        for index in 0..pager.attached_databases().len() {
            if let Some(sub) = pager.attached_mut(index)
                && schema_has_object(sub, name)?
            {
                return Err(Error::Message(
                    "attempt to write a readonly database".to_owned(),
                ));
            }
        }
        // Let the write path report its own "no such table".
        return Ok(());
    };
    if schema_name.eq_ignore_ascii_case("main") {
        return Ok(());
    }
    if pager.attached_index(schema_name).is_some() {
        return Err(Error::Message(
            "attempt to write a readonly database".to_owned(),
        ));
    }
    Err(Error::TableNotFound(format!("{schema_name}.{name}")))
}

/// Checks a DDL schema qualifier.
///
/// DDL defaults to main; an attached target is refused because attached
/// databases are read-only, and an unknown name is `unknown database`.
fn ensure_writable_schema(pager: &Pager, schema_name: Option<&str>) -> Result<()> {
    let Some(schema_name) = schema_name else {
        return Ok(());
    };
    if schema_name.eq_ignore_ascii_case("main") {
        return Ok(());
    }
    if schema_name.eq_ignore_ascii_case("temp") {
        return Err(Error::Unsupported("temporary tables"));
    }
    if pager.attached_index(schema_name).is_some() {
        return Err(Error::Message(
            "attempt to write a readonly database".to_owned(),
        ));
    }
    Err(Error::Message(format!("unknown database {schema_name}")))
}

/// Runs `ATTACH`: evaluates the file expression and opens it read-only.
fn execute_attach(pager: &mut Pager, attach: &crate::sql::ast::Attach) -> Result<()> {
    let value = eval_constant(&attach.expr)?;
    let path = match value {
        Value::Null => return Err(Error::Unsupported("temporary database")),
        Value::Text(text) => text,
        Value::Integer(integer) => integer.to_string(),
        Value::Real(real) => real.to_string(),
        Value::Blob(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
    };
    if path.is_empty() {
        return Err(Error::Unsupported("temporary database"));
    }
    pager.attach(&attach.name, &path)
}

/// An ORDER BY key with the collation used to compare it.
type SortKey = (Value, Collation);
/// A projected row paired with its ORDER BY keys.
type KeyedRow = (Vec<SortKey>, Vec<Value>);

struct Source {
    tables: Vec<SourceTable>,
    rows: Vec<SourceRow>,
}

struct SourceTable {
    name: String,
    columns: Vec<String>,
    collations: Vec<Collation>,
    affinities: Vec<Affinity>,
    /// Columns hidden from `*` and unqualified lookup by `USING`/`NATURAL`.
    hidden: Vec<bool>,
    /// Per-column value override for merged join columns.
    merged: Vec<Option<MergeExpr>>,
}

impl SourceTable {
    fn new(
        name: String,
        columns: Vec<String>,
        collations: Vec<Collation>,
        affinities: Vec<Affinity>,
    ) -> Self {
        let width = columns.len();
        Self {
            name,
            columns,
            collations,
            affinities,
            hidden: vec![false; width],
            merged: vec![None; width],
        }
    }

    /// Whether column `index` is part of `*` and unqualified lookup.
    fn is_visible(&self, index: usize) -> bool {
        !self.hidden.get(index).copied().unwrap_or(false)
    }
}

/// How a merged `USING` column gets its value.
#[derive(Clone)]
enum MergeExpr {
    /// The raw value at a global column index.
    Column(usize),
    /// The first non-NULL of two expressions.
    Coalesce(Box<MergeExpr>, Box<MergeExpr>),
}

impl MergeExpr {
    fn eval(&self, values: &[Value]) -> Value {
        match self {
            Self::Column(index) => values.get(*index).cloned().unwrap_or(Value::Null),
            Self::Coalesce(left, right) => match left.eval(values) {
                Value::Null => right.eval(values),
                value => value,
            },
        }
    }
}

struct SourceRow {
    values: Vec<Value>,
    /// One entry per source table; `None` for derived tables and unmatched
    /// outer-join rows.
    rowids: Vec<Option<i64>>,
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
        let merged = table
            .merged
            .iter()
            .map(|merge| merge.as_ref().map(|merge| merge.eval(&row.values)))
            .collect();
        scope.push(TableRow {
            name: &table.name,
            columns: &table.columns,
            values: row.values.get(offset..offset + width).unwrap_or(&[]),
            collations: &table.collations,
            affinities: &table.affinities,
            rowid: row.rowids.get(index).copied().flatten(),
            hidden: &table.hidden,
            merged,
        });
        offset += width;
    }
    scope
}

/// Number of columns visible to `*`.
fn visible_column_count(tables: &[SourceTable]) -> usize {
    tables
        .iter()
        .map(|table| {
            table
                .columns
                .iter()
                .enumerate()
                .filter(|(index, _)| table.is_visible(*index))
                .count()
        })
        .sum()
}

/// Values of the columns `*` expands to, with merged join columns applied.
fn visible_row_values(source: &Source, row: &SourceRow) -> Vec<Value> {
    let mut values = Vec::with_capacity(visible_column_count(&source.tables));
    let mut offset = 0;
    for table in &source.tables {
        for index in 0..table.columns.len() {
            if !table.is_visible(index) {
                continue;
            }
            let global = offset + index;
            values.push(match table.merged.get(index).and_then(Option::as_ref) {
                Some(merge) => merge.eval(&row.values),
                None => row.values.get(global).cloned().unwrap_or(Value::Null),
            });
        }
        offset += table.columns.len();
    }
    values
}

/// One row of the relation window functions run over: a source row, or a
/// group of source rows for a grouped query.
struct EvalRow {
    /// Source row index for a plain row.
    row: Option<usize>,
    /// Source row indexes for a grouped row.
    group: Option<Vec<usize>>,
}

impl EvalRow {
    fn source_rows<'a>(&self, source: &'a Source) -> Vec<&'a SourceRow> {
        match &self.group {
            Some(group) => group.iter().map(|&index| &source.rows[index]).collect(),
            None => self
                .row
                .map(|index| vec![&source.rows[index]])
                .unwrap_or_default(),
        }
    }
}

/// Evaluates an expression for one post-grouping row.
fn eval_eval_row(
    expr: &Expr,
    eval_row: &EvalRow,
    source: &Source,
    outer: Option<&RowContext<'_>>,
    pager: &mut Pager,
) -> Result<Value> {
    let rows = eval_row.source_rows(source);
    if eval_row.group.is_some() {
        return eval_group(expr, &rows, source, outer, pager);
    }
    let scope = rows
        .first()
        .map_or_else(Vec::new, |row| row_scope(&source.tables, row));
    let context = RowContext::nested(&scope, outer);
    let mut hooks = ExecutorHooks { pager };
    eval::eval_with(expr, &context, &mut hooks)
}

fn execute_select(pager: &mut Pager, select: &Select) -> Result<QueryResult> {
    execute_select_with_outer(pager, select, None)
}

fn execute_select_with_outer(
    pager: &mut Pager,
    select: &Select,
    outer: Option<&RowContext<'_>>,
) -> Result<QueryResult> {
    if outer.is_some() {
        return execute_select_inner(pager, select, outer);
    }
    // A top-level SELECT owns the subquery cache; nested scopes share it.
    SUBQUERY_CACHE.with(|cache| *cache.borrow_mut() = Some(HashMap::new()));
    let result = execute_select_inner(pager, select, outer);
    SUBQUERY_CACHE.with(|cache| *cache.borrow_mut() = None);
    result
}

fn execute_select_inner(
    pager: &mut Pager,
    select: &Select,
    outer: Option<&RowContext<'_>>,
) -> Result<QueryResult> {
    if outer.is_none()
        && vector_enabled()
        && let Some(result) = try_vector_select(pager, select)?
    {
        return Ok(result);
    }
    Ok(execute_select_scalar(pager, select, outer)?.result)
}

/// Runs a query body, returning its result.
fn execute_query(pager: &mut Pager, query: &Query) -> Result<QueryResult> {
    match query {
        Query::Select(select) => execute_select(pager, select),
        Query::Compound(compound) => execute_compound(pager, compound),
    }
}

/// The executor's subquery hook: run the query against the pager in the
/// enclosing scope.
struct ExecutorHooks<'a> {
    pager: &'a mut Pager,
}

impl SubqueryHooks for ExecutorHooks<'_> {
    fn run(
        &mut self,
        query: &Query,
        context: &RowContext<'_>,
        first_row_only: bool,
    ) -> Result<(Vec<eval::SubqueryColumn>, Vec<Vec<Value>>)> {
        // Only memoize when no column could possibly resolve in the enclosing
        // scope: then the result cannot depend on the current row.
        let cacheable = !query_references_scope(query, context);
        // The query is an AST node, but callers may evaluate a temporary copy
        // of it, so identify it by its structure rather than its address.
        let key = cacheable.then(|| (format!("{query:?}"), first_row_only));
        if let Some(key) = &key
            && let Some(cached) = SUBQUERY_CACHE.with(|cache| {
                cache
                    .borrow()
                    .as_ref()
                    .and_then(|map| map.get(key))
                    .cloned()
            })
        {
            return Ok(cached);
        }

        let mut query = query.clone();
        if first_row_only {
            inject_first_row_limit(&mut query);
        }
        let result = match &query {
            Query::Select(select) => {
                let output = execute_select_scalar(self.pager, select, Some(context))?;
                let columns = output
                    .columns
                    .iter()
                    .map(|meta| eval::SubqueryColumn {
                        affinity: meta.affinity,
                        collation: meta.collation,
                    })
                    .collect();
                (columns, output.result.rows)
            }
            Query::Compound(compound) => {
                let result = execute_compound_with_outer(self.pager, compound, Some(context))?;
                let columns = vec![eval::SubqueryColumn::default(); result.columns.len()];
                (columns, result.rows)
            }
        };
        if let Some(key) = key {
            SUBQUERY_CACHE.with(|cache| {
                if let Some(map) = cache.borrow_mut().as_mut() {
                    map.insert(key, result.clone());
                }
            });
        }
        Ok(result)
    }
}

/// Whether a column reference in `query` could resolve against `context`,
/// which would make the subquery depend on the current row.
fn query_references_scope(query: &Query, context: &RowContext<'_>) -> bool {
    let mut found = false;
    visit_query(query, &mut |table, name| {
        found = found || column_may_resolve_outer(table, name, context);
    });
    found
}

fn column_may_resolve_outer(table: Option<&str>, name: &str, context: &RowContext<'_>) -> bool {
    let mut scope = Some(context);
    while let Some(current) = scope {
        let matches = match table {
            Some(qualifier) => current
                .tables
                .iter()
                .any(|source| source.name.eq_ignore_ascii_case(qualifier)),
            None => {
                current.tables.iter().any(|source| {
                    source
                        .columns
                        .iter()
                        .any(|column| column.eq_ignore_ascii_case(name))
                }) || (eval::is_rowid_name(name) && !current.tables.is_empty())
            }
        };
        if matches {
            return true;
        }
        scope = current.outer;
    }
    false
}

fn visit_query(query: &Query, visit: &mut impl FnMut(Option<&str>, &str)) {
    match query {
        Query::Select(select) => visit_select(select, visit),
        Query::Compound(compound) => {
            if let Some(with) = &compound.with {
                for cte in &with.ctes {
                    visit_query(&cte.body, visit);
                }
            }
            for part in &compound.parts {
                visit_select(part, visit);
            }
            for term in &compound.order_by {
                visit_expr(&term.expr, visit);
            }
            if let Some(expr) = &compound.limit {
                visit_expr(expr, visit);
            }
            if let Some(expr) = &compound.offset {
                visit_expr(expr, visit);
            }
        }
    }
}

fn visit_select(select: &Select, visit: &mut impl FnMut(Option<&str>, &str)) {
    if let Some(with) = &select.with {
        for cte in &with.ctes {
            visit_query(&cte.body, visit);
        }
    }
    for table in &select.from {
        if let Some(on) = &table.on {
            visit_expr(on, visit);
        }
        match &table.source {
            TableSource::Subquery(query) => visit_query(query, visit),
            TableSource::RecursiveCte(cte) => {
                visit_query(&cte.initial, visit);
                visit_query(&cte.term, visit);
                for term in &cte.order_by {
                    visit_expr(&term.expr, visit);
                }
                if let Some(expr) = &cte.limit {
                    visit_expr(expr, visit);
                }
                if let Some(expr) = &cte.offset {
                    visit_expr(expr, visit);
                }
            }
            TableSource::Table(_) | TableSource::CteRef(_) => {}
        }
    }
    for item in &select.items {
        if let SelectItem::Expr { expr, .. } = item {
            visit_expr(expr, visit);
        }
    }
    if let Some(filter) = &select.filter {
        visit_expr(filter, visit);
    }
    for group in &select.group_by {
        visit_expr(group, visit);
    }
    if let Some(having) = &select.having {
        visit_expr(having, visit);
    }
    for def in &select.window_defs {
        visit_window(&def.spec, visit);
    }
    for term in &select.order_by {
        visit_expr(&term.expr, visit);
    }
    if let Some(expr) = &select.limit {
        visit_expr(expr, visit);
    }
    if let Some(expr) = &select.offset {
        visit_expr(expr, visit);
    }
}

fn visit_window(window: &WindowSpec, visit: &mut impl FnMut(Option<&str>, &str)) {
    for expr in &window.partition_by {
        visit_expr(expr, visit);
    }
    for term in &window.order_by {
        visit_expr(&term.expr, visit);
    }
    if let Some(frame) = &window.frame {
        for bound in [&frame.start, &frame.end] {
            match bound {
                FrameBound::Preceding(expr) | FrameBound::Following(expr) => {
                    visit_expr(expr, visit);
                }
                FrameBound::UnboundedPreceding
                | FrameBound::CurrentRow
                | FrameBound::UnboundedFollowing => {}
            }
        }
    }
}

#[allow(clippy::too_many_lines, clippy::match_same_arms)]
fn visit_expr(expr: &Expr, visit: &mut impl FnMut(Option<&str>, &str)) {
    match expr {
        Expr::Column { table, name } => visit(table.as_deref(), name),
        Expr::Literal(_) | Expr::TriggerValue { .. } | Expr::Parameter(_) => {}
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => visit_expr(expr, visit),
        Expr::Binary { left, right, .. } => {
            visit_expr(left, visit);
            visit_expr(right, visit);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            visit_expr(expr, visit);
            visit_expr(low, visit);
            visit_expr(high, visit);
        }
        Expr::InList { expr, list, .. } => {
            visit_expr(expr, visit);
            for item in list {
                visit_expr(item, visit);
            }
        }
        Expr::Function { args, .. } => {
            for arg in args {
                visit_expr(arg, visit);
            }
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            visit_expr(expr, visit);
            visit_expr(pattern, visit);
            if let Some(escape) = escape {
                visit_expr(escape, visit);
            }
        }
        Expr::Subquery(query) => visit_query(query, visit),
        Expr::Exists { subquery, .. } => visit_query(subquery, visit),
        Expr::InSubquery { expr, subquery, .. } => {
            visit_expr(expr, visit);
            visit_query(subquery, visit);
        }
        Expr::Row(items) => {
            for item in items {
                visit_expr(item, visit);
            }
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            if let Some(base) = base {
                visit_expr(base, visit);
            }
            for (when, then) in whens {
                visit_expr(when, visit);
                visit_expr(then, visit);
            }
            if let Some(else_expr) = else_expr {
                visit_expr(else_expr, visit);
            }
        }
        Expr::Raise { message, .. } => {
            if let Some(message) = message {
                visit_expr(message, visit);
            }
        }
        Expr::Window {
            function,
            filter,
            window,
        } => {
            visit_expr(function, visit);
            if let Some(filter) = filter {
                visit_expr(filter, visit);
            }
            visit_window(window, visit);
        }
    }
}

/// `EXISTS` and scalar subqueries only need the first row: add `LIMIT 1`
/// unless the query already has a LIMIT or OFFSET of its own.
fn inject_first_row_limit(query: &mut Query) {
    let limit = Some(Expr::Literal(Literal::Integer(1)));
    match query {
        Query::Select(select) => {
            if select.limit.is_none() && select.offset.is_none() {
                select.limit = limit;
            }
        }
        Query::Compound(compound) => {
            if compound.limit.is_none() && compound.offset.is_none() {
                compound.limit = limit;
            }
        }
    }
}

/// One output column's metadata, used when a subquery result is compared.
#[derive(Debug, Clone, Copy, Default)]
struct ColumnMeta {
    affinity: Option<Affinity>,
    collation: Option<Collation>,
}

/// A select's rows plus the metadata of each output column.
struct SelectOutput {
    result: QueryResult,
    columns: Vec<ColumnMeta>,
}

/// Whether the vectorized path is allowed (the `RUSTY_VECTOR` environment
/// variable can turn it off with `RUSTY_VECTOR=off`).
fn vector_enabled() -> bool {
    vector_switch(std::env::var("RUSTY_VECTOR").ok().as_deref())
}

fn vector_switch(value: Option<&str>) -> bool {
    !value.is_some_and(|value| value.eq_ignore_ascii_case("off"))
}

#[allow(clippy::too_many_lines)]
fn execute_select_scalar(
    pager: &mut Pager,
    select: &Select,
    outer: Option<&RowContext<'_>>,
) -> Result<SelectOutput> {
    let mut select = select.clone();
    normalize_select(pager, &mut select)?;
    // Select-list aliases are visible in GROUP BY, HAVING and ORDER BY (a
    // SQLite extension), including from inside a subquery.
    let alias_scope = select.clone();
    for group in &mut select.group_by {
        *group = resolve_aliases(group, &alias_scope)?;
    }
    if let Some(having) = &mut select.having {
        *having = resolve_aliases(having, &alias_scope)?;
    }
    for term in &mut select.order_by {
        term.expr = resolve_aliases(&term.expr, &alias_scope)?;
    }
    let select = &select;

    validate_select_windows(select)?;

    // The FROM clause is loaded before WHERE aliases are resolved: a real
    // column always wins over a select alias in WHERE, so the alias needs to
    // know which column names the FROM scope actually exposes.
    //
    // LIMIT/OFFSET are evaluated once here: a plain scan over a recursive CTE
    // can stop the recursion once it has enough rows, exactly as SQLite does.
    let (limit, offset) = row_limits(pager, select)?;
    let row_cap = if outer_cap_applies(select) {
        limit.map(|limit| limit.saturating_add(offset))
    } else {
        None
    };
    let mut source = load_from(pager, &select.from, select.filter.as_ref(), outer, row_cap)?;

    if let Some(filter) = &select.filter {
        let filter = resolve_where_aliases(filter, select, &source.tables)?;
        let mut kept = Vec::with_capacity(source.rows.len());
        for row in source.rows.drain(..) {
            let keep = {
                let scope = row_scope(&source.tables, &row);
                let context = RowContext::nested(&scope, outer);
                let mut hooks = ExecutorHooks { pager: &mut *pager };
                eval::is_truthy(&eval::eval_with(&filter, &context, &mut hooks)?)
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
        .map(|term| {
            Ok((
                resolve_order_term(&term.expr, select, &source)?,
                term.descending,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    let group_by = select
        .group_by
        .iter()
        .map(|expr| resolve_order_expr(expr, select))
        .collect::<Result<Vec<_>>>()?;
    let having = select
        .having
        .as_ref()
        .map(|having| resolve_aliases(having, select))
        .transpose()?;
    let columns = output_columns(&source, select)?;
    let column_metas = output_column_metas(&source, select, outer);
    let order_collations: Vec<Collation> = order_terms
        .iter()
        .map(|(expr, _)| scope_collation(expr, &source.tables, outer))
        .collect();

    // The rows windows run over: one per group for an aggregate query, one
    // per source row otherwise.
    let aggregate_query = is_aggregate_query(select, &order_terms);
    let mut eval_rows: Vec<EvalRow> = Vec::new();
    if aggregate_query {
        for group in group_indices(&source, &group_by, outer, pager)? {
            if let Some(having) = &having {
                let group_rows: Vec<&SourceRow> =
                    group.iter().map(|&index| &source.rows[index]).collect();
                if !eval::is_truthy(&eval_group(having, &group_rows, &source, outer, pager)?) {
                    continue;
                }
            }
            eval_rows.push(EvalRow {
                row: None,
                group: Some(group),
            });
        }
    } else {
        for index in 0..source.rows.len() {
            eval_rows.push(EvalRow {
                row: Some(index),
                group: None,
            });
        }
    }

    // Window values are computed after grouping and HAVING, before ORDER BY
    // and LIMIT, once per occurrence in each select-list item and order term.
    let item_windows = select
        .items
        .iter()
        .map(|item| match item {
            SelectItem::Expr { expr, .. } => {
                compute_expr_windows(expr, select, &eval_rows, &source, outer, &mut *pager)
            }
            SelectItem::Wildcard => Ok(Vec::new()),
        })
        .collect::<Result<Vec<_>>>()?;
    let order_windows = order_terms
        .iter()
        .map(|(expr, _)| {
            compute_expr_windows(expr, select, &eval_rows, &source, outer, &mut *pager)
        })
        .collect::<Result<Vec<_>>>()?;

    let mut rows: Vec<KeyedRow> = Vec::new();
    for (row_index, eval_row) in eval_rows.iter().enumerate() {
        let order_keys = order_terms
            .iter()
            .zip(&order_collations)
            .zip(&order_windows)
            .map(|(((expr, _), collation), windows)| {
                let mut counter = 0;
                let expr = substitute_window_values(expr, windows, &mut counter, row_index);
                Ok((
                    eval_eval_row(&expr, eval_row, &source, outer, pager)?,
                    *collation,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        let mut projected = Vec::new();
        for (item, windows) in select.items.iter().zip(&item_windows) {
            match item {
                SelectItem::Wildcard => {
                    if let Some(group) = &eval_row.group {
                        if let Some(&index) = group.first() {
                            projected.extend(visible_row_values(&source, &source.rows[index]));
                        } else {
                            projected.extend(std::iter::repeat_n(
                                Value::Null,
                                visible_column_count(&source.tables),
                            ));
                        }
                    } else {
                        let index = eval_row.row.expect("plain rows have a source row");
                        projected.extend(visible_row_values(&source, &source.rows[index]));
                    }
                }
                SelectItem::Expr { expr, .. } => {
                    let mut counter = 0;
                    let expr = substitute_window_values(expr, windows, &mut counter, row_index);
                    projected.push(eval_eval_row(&expr, eval_row, &source, outer, pager)?);
                }
            }
        }
        rows.push((order_keys, projected));
    }

    if !select.distinct
        && let Some(limit) = limit
    {
        let boundary = limit.saturating_add(offset);
        if rows.len() > boundary {
            if order_terms.is_empty() {
                // No ORDER BY: keep the natural scan order, which is what
                // SQLite returns for a scalar subquery's first row.
                rows.truncate(boundary);
            } else {
                // Only the first `boundary` rows can survive, so partition in
                // linear time and sort just those.
                rows.select_nth_unstable_by(boundary, |(left, _), (right, _)| {
                    compare_order_keys(left, right, &order_terms)
                });
                rows.truncate(boundary);
            }
        }
    }
    sort_rows_by_keys(&mut rows, &order_terms);
    if select.distinct {
        rows = dedupe(rows);
    }

    let rows = rows
        .into_iter()
        .skip(offset)
        .take(limit.unwrap_or(usize::MAX))
        .map(|(_, row)| row)
        .collect();
    Ok(SelectOutput {
        result: QueryResult { columns, rows },
        columns: column_metas,
    })
}

// ---------------------------------------------------------------------------
// Vectorized execution
// ---------------------------------------------------------------------------

/// Runs a SELECT through the vectorized pipeline when it is supported.
///
/// Returns `None` whenever anything is outside the fast path, so the caller
/// falls back to [`execute_select_scalar`].
#[allow(clippy::too_many_lines)]
fn try_vector_select(pager: &mut Pager, select: &Select) -> Result<Option<QueryResult>> {
    if select.with.is_some()
        || select.distinct
        || !select.order_by.is_empty()
        || !select.window_defs.is_empty()
        || select.limit.is_some()
        || select.offset.is_some()
        || select.from.len() != 1
    {
        return Ok(None);
    }
    let table_ref = &select.from[0];
    if table_ref.schema.as_deref().is_some_and(|schema| {
        !schema.eq_ignore_ascii_case("main") && !schema.eq_ignore_ascii_case("temp")
    }) {
        // The vector path scans with the main pager only.
        return Ok(None);
    }
    if !matches!(table_ref.source, TableSource::Table(_))
        || table_ref.join != JoinKind::Plain
        || !matches!(table_ref.constraint, JoinConstraint::None)
        || !table_ref.column_aliases.is_empty()
    {
        return Ok(None);
    }
    let Ok(info) = table_info(pager, table_ref) else {
        // Views (and unknown names) have no table definition: use the old path.
        return Ok(None);
    };
    if info.without_rowid {
        return Ok(None);
    }
    if info
        .def
        .as_ref()
        .is_some_and(|def| def.columns.iter().any(|column| column.generated.is_some()))
    {
        // Generated columns need expression evaluation per row: use the
        // general path.
        return Ok(None);
    }

    if !select.items.iter().all(|item| match item {
        SelectItem::Wildcard => true,
        SelectItem::Expr { expr, .. } => vector_expr_supported(expr, &info),
    }) || select
        .filter
        .as_ref()
        .is_some_and(|expr| !vector_expr_supported(expr, &info))
        || select
            .group_by
            .iter()
            .any(|expr| !vector_expr_supported(expr, &info))
        || select
            .having
            .as_ref()
            .is_some_and(|expr| !vector_expr_supported(expr, &info))
    {
        return Ok(None);
    }

    let layout = ColumnLayout {
        table: info.name.clone(),
        columns: info.columns.clone(),
        collations: info.collations.clone(),
        affinities: info.affinities.clone(),
    };
    let bounds = select
        .filter
        .as_ref()
        .and_then(|filter| rowid_bounds(filter, &info));
    if bounds.is_none()
        && select.filter.as_ref().is_some_and(|filter| {
            equality_probe(filter, &info.columns, &info.collations, &info.indexes).is_some()
        })
    {
        // The indexed probe returns rows in index order, which the scan
        // cannot reproduce: keep the old path.
        return Ok(None);
    }

    let aggregate_query = is_aggregate_query(select, &[]);
    if aggregate_query {
        return vector_aggregate(pager, select, &info, &layout, bounds);
    }
    vector_project(pager, select, &info, &layout, bounds)
}

/// A scan plus its optional filter, shared by both pipeline shapes.
struct VectorInput {
    scan: TableScan,
    filter: Option<Filter>,
    layout: ColumnLayout,
}

fn vector_input(
    info: &TableInfo,
    layout: &ColumnLayout,
    filter: Option<&Expr>,
    bounds: Option<(Option<i64>, Option<i64>)>,
) -> Result<VectorInput> {
    let mut spec = ScanSpec::new(info.root, info.columns.len());
    spec.alias_indices.clone_from(&info.alias_indices);
    spec.affinities.clone_from(&info.affinities);
    for (index, expr) in &info.defaults {
        spec.defaults.push((
            *index,
            eval_constant(expr)?
                .apply_affinity(info.affinities.get(*index).copied().unwrap_or_default()),
        ));
    }
    spec.start = bounds.and_then(|bounds| bounds.0);
    spec.end = bounds.and_then(|bounds| bounds.1);
    spec.batch_rows = DEFAULT_BATCH_ROWS;
    Ok(VectorInput {
        scan: TableScan::new(spec),
        filter: filter.map(|expr| Filter::compile(expr, layout)),
        layout: layout.clone(),
    })
}

fn vector_project(
    pager: &mut Pager,
    select: &Select,
    info: &TableInfo,
    layout: &ColumnLayout,
    bounds: Option<(Option<i64>, Option<i64>)>,
) -> Result<Option<QueryResult>> {
    let Some(expressions) = vector_item_expressions(select, info, false) else {
        return Ok(None);
    };
    let columns = output_columns(&vector_source(info), select)?;
    let project = Project::new(expressions);
    let mut input = vector_input(info, layout, select.filter.as_ref(), bounds)?;

    let mut rows = Vec::new();
    while let Some(batch) = input.scan.next_batch(pager)? {
        let batch = match &input.filter {
            Some(filter) => filter.apply(&batch, &input.layout)?,
            None => batch,
        };
        rows.extend(project.apply(&batch, &input.layout)?.rows());
    }
    Ok(Some(QueryResult { columns, rows }))
}

#[allow(clippy::too_many_lines)]
fn vector_aggregate(
    pager: &mut Pager,
    select: &Select,
    info: &TableInfo,
    layout: &ColumnLayout,
    bounds: Option<(Option<i64>, Option<i64>)>,
) -> Result<Option<QueryResult>> {
    if select.filter.as_ref().is_some_and(contains_aggregate) {
        return Ok(None);
    }
    let group_by = select
        .group_by
        .iter()
        .map(|expr| resolve_order_expr(expr, select))
        .collect::<Result<Vec<_>>>()?;
    if group_by.iter().any(contains_aggregate) {
        return Ok(None);
    }
    let having = select
        .having
        .as_ref()
        .map(|having| resolve_aliases(having, select))
        .transpose()?;
    let Some(item_expressions) = vector_item_expressions(select, info, true) else {
        return Ok(None);
    };
    let columns = output_columns(&vector_source(info), select)?;

    let mut aggregates: Vec<AggregateSpec> = Vec::new();
    for expression in &item_expressions {
        if collect_aggregates(expression, &mut aggregates).is_err() {
            return Ok(None);
        }
    }
    if let Some(having) = &having
        && collect_aggregates(having, &mut aggregates).is_err()
    {
        return Ok(None);
    }
    if aggregates.iter().any(|spec| spec.check_arity().is_err()) {
        return Ok(None);
    }

    let table = layout.table_row(&[]);
    let context = RowContext::new(std::slice::from_ref(&table));
    let mut synthetic = ColumnLayout {
        table: info.name.clone(),
        columns: Vec::new(),
        collations: Vec::new(),
        affinities: Vec::new(),
    };
    for (index, expression) in group_by.iter().enumerate() {
        synthetic.columns.push(group_column_name(index));
        synthetic
            .collations
            .push(eval::sort_collation(expression, &context));
        synthetic
            .affinities
            .push(eval::expression_affinity(expression, &context).unwrap_or(Affinity::Blob));
    }
    for index in 0..aggregates.len() {
        synthetic.columns.push(aggregate_column_name(index));
        synthetic.collations.push(Collation::Binary);
        synthetic.affinities.push(Affinity::Blob);
    }

    let mut projected = Vec::with_capacity(item_expressions.len());
    for expression in &item_expressions {
        match substitute_vector_expr(expression, &group_by, &aggregates) {
            Ok(expression) => projected.push(expression),
            Err(_) => return Ok(None),
        }
    }
    let having = match &having {
        Some(having) => match substitute_vector_expr(having, &group_by, &aggregates) {
            Ok(having) => Some(having),
            Err(_) => return Ok(None),
        },
        None => None,
    };

    let mut input = vector_input(info, layout, select.filter.as_ref(), bounds)?;
    let mut aggregate = HashAggregate::new(group_by, aggregates, layout.clone());
    while let Some(batch) = input.scan.next_batch(pager)? {
        let batch = match &input.filter {
            Some(filter) => filter.apply(&batch, &input.layout)?,
            None => batch,
        };
        aggregate.push(&batch)?;
    }
    let grouped = aggregate.finish()?;
    let grouped = match &having {
        Some(having) => Filter::general(having).apply(&grouped, &synthetic)?,
        None => grouped,
    };
    let rows = Project::new(projected).apply(&grouped, &synthetic)?.rows();
    Ok(Some(QueryResult { columns, rows }))
}

/// The select list as expressions, expanding `*`.
fn vector_item_expressions(
    select: &Select,
    info: &TableInfo,
    aggregate: bool,
) -> Option<Vec<Expr>> {
    let mut expressions = Vec::new();
    for item in &select.items {
        match item {
            SelectItem::Wildcard => {
                if aggregate {
                    // A grouped wildcard reads bare columns from an
                    // arbitrary row: keep the old path.
                    return None;
                }
                for column in &info.columns {
                    expressions.push(Expr::Column {
                        table: None,
                        name: column.clone(),
                    });
                }
            }
            SelectItem::Expr { expr, .. } => expressions.push(expr.clone()),
        }
    }
    Some(expressions)
}

/// Table metadata for `output_columns`, without any rows.
fn vector_source(info: &TableInfo) -> Source {
    Source {
        tables: vec![SourceTable::new(
            info.name.clone(),
            info.columns.clone(),
            info.collations.clone(),
            info.affinities.clone(),
        )],
        rows: Vec::new(),
    }
}

/// Whether an expression can run on the vectorized path.
///
/// Rejects windows, subqueries and any column the base table does not have
/// (rowid pseudo-columns included), so the fast path never changes meaning.
fn vector_expr_supported(expr: &Expr, info: &TableInfo) -> bool {
    match expr {
        Expr::Column { table, name } => {
            if name == "*" {
                return true;
            }
            table
                .as_deref()
                .is_none_or(|qualifier| qualifier.eq_ignore_ascii_case(&info.name))
                && info
                    .columns
                    .iter()
                    .any(|column| column.eq_ignore_ascii_case(name))
        }
        Expr::Literal(_) | Expr::TriggerValue { .. } | Expr::Parameter(_) => true,
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => vector_expr_supported(expr, info),
        Expr::Binary { left, right, .. } => {
            vector_expr_supported(left, info) && vector_expr_supported(right, info)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            vector_expr_supported(expr, info)
                && vector_expr_supported(low, info)
                && vector_expr_supported(high, info)
        }
        Expr::InList { expr, list, .. } => {
            vector_expr_supported(expr, info)
                && list.iter().all(|item| vector_expr_supported(item, info))
        }
        Expr::Function { name, args, .. } => {
            // A window-only function without OVER is an error the old path
            // reports precisely; do not turn it into "no such function".
            !is_window_only_function(name)
                && args.iter().all(|arg| vector_expr_supported(arg, info))
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            vector_expr_supported(expr, info)
                && vector_expr_supported(pattern, info)
                && escape
                    .as_deref()
                    .is_none_or(|escape| vector_expr_supported(escape, info))
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            base.as_deref()
                .is_none_or(|base| vector_expr_supported(base, info))
                && whens.iter().all(|(when, then)| {
                    vector_expr_supported(when, info) && vector_expr_supported(then, info)
                })
                && else_expr
                    .as_deref()
                    .is_none_or(|expr| vector_expr_supported(expr, info))
        }
        Expr::Raise { message, .. } => message
            .as_deref()
            .is_none_or(|message| vector_expr_supported(message, info)),
        Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::InSubquery { .. }
        | Expr::Row(_)
        | Expr::Window { .. } => false,
    }
}

/// Collects the aggregate calls of an expression into `specs`.
#[allow(clippy::too_many_lines)]
fn collect_aggregates(expr: &Expr, specs: &mut Vec<AggregateSpec>) -> Result<()> {
    match expr {
        Expr::Function {
            name,
            args,
            distinct,
        } if eval::is_aggregate(name, args.len()) => {
            if *distinct {
                return Err(Error::Unsupported("DISTINCT aggregate"));
            }
            if args.iter().any(contains_aggregate) {
                return Err(Error::Unsupported("nested aggregate"));
            }
            let (arg, separator) = match args.as_slice() {
                [arg] => (arg.clone(), None),
                [arg, separator] if name.eq_ignore_ascii_case("group_concat") => {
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

/// Rewrites aggregate calls and GROUP BY expressions to synthetic columns.
///
/// Any remaining base-table column is a bare, non-grouped column, which the
/// caller turns into a fallback.
#[allow(clippy::too_many_lines)]
fn substitute_vector_expr(
    expr: &Expr,
    group_by: &[Expr],
    aggregates: &[AggregateSpec],
) -> Result<Expr> {
    if let Some(index) = group_by.iter().position(|group| group == expr) {
        return Ok(Expr::Column {
            table: None,
            name: group_column_name(index),
        });
    }
    if let Expr::Function {
        name,
        args,
        distinct,
    } = expr
        && eval::is_aggregate(name, args.len())
    {
        let (arg, separator) = match args.as_slice() {
            [arg] => (arg.clone(), None),
            [arg, separator] if name.eq_ignore_ascii_case("group_concat") => {
                (arg.clone(), Some(separator.clone()))
            }
            _ => return Err(Error::Function(name.clone())),
        };
        let spec = AggregateSpec {
            name: name.clone(),
            arg,
            separator,
        };
        let _ = distinct;
        let index = aggregates
            .iter()
            .position(|existing| existing.same_as(&spec))
            .ok_or(Error::Unsupported("aggregate not collected"))?;
        return Ok(Expr::Column {
            table: None,
            name: aggregate_column_name(index),
        });
    }
    Ok(match expr {
        Expr::Literal(literal) => Expr::Literal(literal.clone()),
        Expr::Parameter(parameter) => Expr::Parameter(parameter.clone()),
        Expr::Row(items) => Expr::Row(
            items
                .iter()
                .map(|item| substitute_vector_expr(item, group_by, aggregates))
                .collect::<Result<_>>()?,
        ),
        Expr::TriggerValue {
            literal,
            collation,
            affinity,
        } => Expr::TriggerValue {
            literal: literal.clone(),
            collation: collation.clone(),
            affinity: affinity.clone(),
        },
        Expr::Column { .. } => return Err(Error::Unsupported("bare column")),
        Expr::Unary { op, expr } => Expr::Unary {
            op: *op,
            expr: Box::new(substitute_vector_expr(expr, group_by, aggregates)?),
        },
        Expr::Binary { left, op, right } => Expr::Binary {
            left: Box::new(substitute_vector_expr(left, group_by, aggregates)?),
            op: *op,
            right: Box::new(substitute_vector_expr(right, group_by, aggregates)?),
        },
        Expr::Between {
            expr,
            low,
            high,
            not,
        } => Expr::Between {
            expr: Box::new(substitute_vector_expr(expr, group_by, aggregates)?),
            low: Box::new(substitute_vector_expr(low, group_by, aggregates)?),
            high: Box::new(substitute_vector_expr(high, group_by, aggregates)?),
            not: *not,
        },
        Expr::InList { expr, list, not } => Expr::InList {
            expr: Box::new(substitute_vector_expr(expr, group_by, aggregates)?),
            list: list
                .iter()
                .map(|item| substitute_vector_expr(item, group_by, aggregates))
                .collect::<Result<_>>()?,
            not: *not,
        },
        Expr::Function {
            name,
            args,
            distinct,
        } => Expr::Function {
            name: name.clone(),
            args: args
                .iter()
                .map(|arg| substitute_vector_expr(arg, group_by, aggregates))
                .collect::<Result<_>>()?,
            distinct: *distinct,
        },
        Expr::Like {
            expr,
            pattern,
            escape,
        } => Expr::Like {
            expr: Box::new(substitute_vector_expr(expr, group_by, aggregates)?),
            pattern: Box::new(substitute_vector_expr(pattern, group_by, aggregates)?),
            escape: escape
                .as_ref()
                .map(|escape| substitute_vector_expr(escape, group_by, aggregates).map(Box::new))
                .transpose()?,
        },
        Expr::Parenthesized(expr) => Expr::Parenthesized(Box::new(substitute_vector_expr(
            expr, group_by, aggregates,
        )?)),
        Expr::Collate { expr, collation } => Expr::Collate {
            expr: Box::new(substitute_vector_expr(expr, group_by, aggregates)?),
            collation: collation.clone(),
        },
        Expr::Cast { expr, type_name } => Expr::Cast {
            expr: Box::new(substitute_vector_expr(expr, group_by, aggregates)?),
            type_name: type_name.clone(),
        },
        Expr::Case {
            base,
            whens,
            else_expr,
        } => Expr::Case {
            base: base
                .as_ref()
                .map(|base| substitute_vector_expr(base, group_by, aggregates).map(Box::new))
                .transpose()?,
            whens: whens
                .iter()
                .map(|(when, then)| {
                    Ok((
                        substitute_vector_expr(when, group_by, aggregates)?,
                        substitute_vector_expr(then, group_by, aggregates)?,
                    ))
                })
                .collect::<Result<_>>()?,
            else_expr: else_expr
                .as_ref()
                .map(|expr| substitute_vector_expr(expr, group_by, aggregates).map(Box::new))
                .transpose()?,
        },
        Expr::Raise { action, message } => Expr::Raise {
            action: *action,
            message: message
                .as_ref()
                .map(|message| substitute_vector_expr(message, group_by, aggregates).map(Box::new))
                .transpose()?,
        },
        Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. } | Expr::Window { .. } => {
            return Err(Error::Unsupported("expression in vectorized aggregate"));
        }
    })
}

// ---------------------------------------------------------------------------
// Window functions
// ---------------------------------------------------------------------------

/// The family a window function belongs to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WindowKind {
    RowNumber,
    Rank,
    DenseRank,
    PercentRank,
    CumeDist,
    Ntile,
    Lag,
    Lead,
    FirstValue,
    LastValue,
    NthValue,
    Aggregate,
}

/// Window function names that only exist with an `OVER` clause.
const WINDOW_ONLY_FUNCTIONS: &[&str] = &[
    "row_number",
    "rank",
    "dense_rank",
    "percent_rank",
    "cume_dist",
    "ntile",
    "lag",
    "lead",
    "first_value",
    "last_value",
    "nth_value",
];

fn is_window_only_function(name: &str) -> bool {
    WINDOW_ONLY_FUNCTIONS
        .iter()
        .any(|known| name.eq_ignore_ascii_case(known))
}

/// Names of scalar functions in `eval`, used to tell "may not be used as a
/// window function" from "no such function".
fn is_scalar_function(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "abs"
            | "length"
            | "lower"
            | "upper"
            | "substr"
            | "substring"
            | "coalesce"
            | "ifnull"
            | "nullif"
            | "typeof"
            | "round"
            | "trim"
            | "ltrim"
            | "rtrim"
            | "replace"
            | "instr"
            | "min"
            | "max"
            | "quote"
            | "hex"
            | "iif"
            | "concat"
    )
}

/// Classifies a window function call, checking its arity and options.
#[allow(clippy::too_many_lines)]
fn window_kind(
    name: &str,
    arg_count: usize,
    distinct: bool,
    has_filter: bool,
) -> Result<WindowKind> {
    if distinct {
        return Err(Error::Message(
            "DISTINCT is not supported for window functions".to_owned(),
        ));
    }
    let lower = name.to_ascii_lowercase();
    let wrong = || {
        Err(Error::Message(format!(
            "wrong number of arguments to function {lower}()"
        )))
    };
    let kind = match lower.as_str() {
        "row_number" => {
            if arg_count != 0 {
                return wrong();
            }
            WindowKind::RowNumber
        }
        "rank" => {
            if arg_count != 0 {
                return wrong();
            }
            WindowKind::Rank
        }
        "dense_rank" => {
            if arg_count != 0 {
                return wrong();
            }
            WindowKind::DenseRank
        }
        "percent_rank" => {
            if arg_count != 0 {
                return wrong();
            }
            WindowKind::PercentRank
        }
        "cume_dist" => {
            if arg_count != 0 {
                return wrong();
            }
            WindowKind::CumeDist
        }
        "ntile" => {
            if arg_count != 1 {
                return wrong();
            }
            WindowKind::Ntile
        }
        "lag" => {
            if !(1..=3).contains(&arg_count) {
                return wrong();
            }
            WindowKind::Lag
        }
        "lead" => {
            if !(1..=3).contains(&arg_count) {
                return wrong();
            }
            WindowKind::Lead
        }
        "first_value" => {
            if arg_count != 1 {
                return wrong();
            }
            WindowKind::FirstValue
        }
        "last_value" => {
            if arg_count != 1 {
                return wrong();
            }
            WindowKind::LastValue
        }
        "nth_value" => {
            if arg_count != 2 {
                return wrong();
            }
            WindowKind::NthValue
        }
        _ => {
            if eval::is_aggregate(name, arg_count) {
                let valid = match lower.as_str() {
                    "count" => arg_count <= 1,
                    "group_concat" => (1..=2).contains(&arg_count),
                    _ => arg_count == 1,
                };
                if !valid {
                    return wrong();
                }
                WindowKind::Aggregate
            } else if is_scalar_function(name) {
                return Err(Error::Message(format!(
                    "{lower}() may not be used as a window function"
                )));
            } else {
                return Err(Error::Function(name.to_owned()));
            }
        }
    };
    if has_filter && kind != WindowKind::Aggregate {
        return Err(Error::Message(
            "FILTER clause may only be used with aggregate window functions".to_owned(),
        ));
    }
    Ok(kind)
}

/// Resolves a window specification against a `WINDOW` clause.
///
/// When `over` is set (`OVER name` or `OVER (name ...)`), a missing base name
/// is an error; inside a definition it is silently ignored, matching SQLite
/// where only earlier definitions are visible.
fn resolve_window_spec(spec: &WindowSpec, defs: &[WindowDef], over: bool) -> Result<WindowSpec> {
    let mut resolved = spec.clone();
    let Some(base) = spec.base.clone() else {
        return Ok(resolved);
    };
    resolved.base = None;
    let Some(index) = defs
        .iter()
        .rposition(|def| def.name.eq_ignore_ascii_case(&base))
    else {
        if over {
            return Err(Error::Message(format!("no such window: {base}")));
        }
        return Ok(resolved);
    };
    let base_spec = resolve_window_def(index, defs)?;
    merge_windows(&base_spec, &mut resolved, &base)?;
    Ok(resolved)
}

/// Resolves one named definition, which only sees earlier definitions.
fn resolve_window_def(index: usize, defs: &[WindowDef]) -> Result<WindowSpec> {
    let mut spec = defs[index].spec.clone();
    let Some(base) = spec.base.clone() else {
        return Ok(spec);
    };
    spec.base = None;
    let Some(base_index) = defs[..index]
        .iter()
        .rposition(|other| other.name.eq_ignore_ascii_case(&base))
    else {
        // Only the first definition may silently reference a later window.
        if index == 0 {
            return Ok(spec);
        }
        return Err(Error::Message(format!("no such window: {base}")));
    };
    let base_spec = resolve_window_def(base_index, defs)?;
    merge_windows(&base_spec, &mut spec, &base)?;
    Ok(spec)
}

/// Applies a base window's partition and ordering to a derived window.
fn merge_windows(base: &WindowSpec, derived: &mut WindowSpec, name: &str) -> Result<()> {
    if !derived.partition_by.is_empty() {
        return Err(Error::Message(format!(
            "cannot override PARTITION clause of window: {name}"
        )));
    }
    if !base.order_by.is_empty() && !derived.order_by.is_empty() {
        return Err(Error::Message(format!(
            "cannot override ORDER BY clause of window: {name}"
        )));
    }
    if base.frame.is_some() {
        return Err(Error::Message(format!(
            "cannot override frame specification of window: {name}"
        )));
    }
    derived.partition_by.clone_from(&base.partition_by);
    if derived.order_by.is_empty() {
        derived.order_by.clone_from(&base.order_by);
    }
    Ok(())
}

/// A frame bound with its offset already evaluated and checked.
#[derive(Clone)]
enum CompiledBound {
    UnboundedPreceding,
    Preceding(Value),
    CurrentRow,
    Following(Value),
    UnboundedFollowing,
}

/// A frame ready to be applied to a sorted partition.
struct CompiledFrame {
    units: FrameUnits,
    start: CompiledBound,
    end: CompiledBound,
    exclude: FrameExclude,
}

fn compile_frame(frame: &FrameSpec, order_count: usize) -> Result<CompiledFrame> {
    let uses_range_offset = frame.units == FrameUnits::Range
        && (matches!(
            frame.start,
            FrameBound::Preceding(_) | FrameBound::Following(_)
        ) || matches!(
            frame.end,
            FrameBound::Preceding(_) | FrameBound::Following(_)
        ));
    if uses_range_offset && order_count != 1 {
        return Err(Error::Message(
            "RANGE with offset PRECEDING/FOLLOWING requires one ORDER BY expression".to_owned(),
        ));
    }
    Ok(CompiledFrame {
        units: frame.units,
        start: compile_bound(&frame.start, "frame starting offset", frame.units)?,
        end: compile_bound(&frame.end, "frame ending offset", frame.units)?,
        exclude: frame.exclude,
    })
}

fn compile_bound(bound: &FrameBound, what: &str, units: FrameUnits) -> Result<CompiledBound> {
    match bound {
        FrameBound::UnboundedPreceding => Ok(CompiledBound::UnboundedPreceding),
        FrameBound::CurrentRow => Ok(CompiledBound::CurrentRow),
        FrameBound::UnboundedFollowing => Ok(CompiledBound::UnboundedFollowing),
        FrameBound::Preceding(expr) | FrameBound::Following(expr) => {
            let following = matches!(bound, FrameBound::Following(_));
            let value = eval_constant(expr).map_err(|_| offset_error(what, units))?;
            let value = value.apply_affinity(Affinity::Numeric);
            let valid = match (&value, units) {
                (Value::Integer(value), _) => *value >= 0,
                (Value::Real(value), FrameUnits::Range) => *value >= 0.0,
                _ => false,
            };
            if !valid {
                return Err(offset_error(what, units));
            }
            Ok(if following {
                CompiledBound::Following(value)
            } else {
                CompiledBound::Preceding(value)
            })
        }
    }
}

fn offset_error(what: &str, units: FrameUnits) -> Error {
    Error::Message(match units {
        FrameUnits::Range => format!("{what} must be a non-negative number"),
        FrameUnits::Rows | FrameUnits::Groups => {
            format!("{what} must be a non-negative integer")
        }
    })
}

/// The per-window state used while filling in values for each partition.
struct WindowRun<'a> {
    kind: WindowKind,
    name: &'a str,
    args: &'a [Expr],
    filter: Option<&'a Expr>,
    spec: &'a WindowSpec,
    frame: Option<CompiledFrame>,
    order_keys: &'a [Vec<Value>],
    order_collations: &'a [Collation],
    eval_rows: &'a [EvalRow],
    source: &'a Source,
    outer: Option<&'a RowContext<'a>>,
    pager: &'a mut Pager,
}

impl WindowRun<'_> {
    fn compute_partition(&mut self, partition: &[usize], values: &mut [Value]) -> Result<()> {
        let mut sorted: Vec<usize> = partition.to_vec();
        if !self.spec.order_by.is_empty() {
            sorted.sort_by(|&left, &right| {
                compare_window_keys(
                    &self.order_keys[left],
                    &self.order_keys[right],
                    self.order_collations,
                    &self.spec.order_by,
                )
            });
        }
        let n = sorted.len();
        let (groups, group_of) = peer_groups(
            &sorted,
            self.order_keys,
            self.order_collations,
            self.spec.order_by.is_empty(),
        );
        for position in 0..n {
            let row_index = sorted[position];
            let (group_start, group_end) = groups[group_of[position]];
            let value = match self.kind {
                WindowKind::RowNumber => Value::Integer(position as i64 + 1),
                WindowKind::Rank => Value::Integer(group_start as i64 + 1),
                WindowKind::DenseRank => Value::Integer(group_of[position] as i64 + 1),
                WindowKind::PercentRank => {
                    if n == 1 {
                        Value::Real(0.0)
                    } else {
                        Value::Real(group_start as f64 / (n - 1) as f64)
                    }
                }
                WindowKind::CumeDist => Value::Real(group_end as f64 / n as f64),
                WindowKind::Ntile => self.ntile(position, n, &sorted)?,
                WindowKind::Lag | WindowKind::Lead => self.lag_lead(position, &sorted)?,
                WindowKind::FirstValue
                | WindowKind::LastValue
                | WindowKind::NthValue
                | WindowKind::Aggregate => {
                    let frame = self.frame_positions(position, &sorted, &groups, &group_of);
                    self.frame_value(&frame, &sorted, position)?
                }
            };
            values[row_index] = value;
        }
        Ok(())
    }

    fn ntile(&mut self, position: usize, n: usize, sorted: &[usize]) -> Result<Value> {
        // SQLite reads N once, from the first row of the partition.
        let value = eval_eval_row(
            &self.args[0],
            &self.eval_rows[sorted[0]],
            self.source,
            self.outer,
            &mut *self.pager,
        )?;
        let buckets = eval::numeric(&value).map_or(0, |number| number.to_i64());
        if buckets <= 0 {
            return Err(Error::Message(
                "argument of ntile must be a positive integer".to_owned(),
            ));
        }
        let n = n as i64;
        let index = position as i64;
        let base = n / buckets;
        let remainder = n % buckets;
        let bucket = if index < remainder * (base + 1) {
            index / (base + 1)
        } else if base > 0 {
            remainder + (index - remainder * (base + 1)) / base
        } else {
            index
        };
        Ok(Value::Integer(bucket + 1))
    }

    fn lag_lead(&mut self, position: usize, sorted: &[usize]) -> Result<Value> {
        let current = &self.eval_rows[sorted[position]];
        let offset = if self.args.len() >= 2 {
            let value = eval_eval_row(
                &self.args[1],
                current,
                self.source,
                self.outer,
                &mut *self.pager,
            )?;
            match eval::numeric(&value) {
                Some(number) => {
                    let truncated = number.to_i64();
                    if (number.to_f64() - truncated as f64).abs() < f64::EPSILON {
                        truncated
                    } else {
                        return self.default_value(current);
                    }
                }
                None => return self.default_value(current),
            }
        } else {
            1
        };
        let target = if self.kind == WindowKind::Lag {
            (position as i64).saturating_sub(offset)
        } else {
            (position as i64).saturating_add(offset)
        };
        if let Ok(target) = usize::try_from(target)
            && target < sorted.len()
        {
            return eval_eval_row(
                &self.args[0],
                &self.eval_rows[sorted[target]],
                self.source,
                self.outer,
                &mut *self.pager,
            );
        }
        self.default_value(current)
    }

    fn default_value(&mut self, current: &EvalRow) -> Result<Value> {
        match self.args.get(2) {
            Some(default) => {
                eval_eval_row(default, current, self.source, self.outer, &mut *self.pager)
            }
            None => Ok(Value::Null),
        }
    }

    fn frame_value(&mut self, frame: &[usize], sorted: &[usize], position: usize) -> Result<Value> {
        match self.kind {
            WindowKind::FirstValue => match frame.first() {
                Some(&first) => eval_eval_row(
                    &self.args[0],
                    &self.eval_rows[sorted[first]],
                    self.source,
                    self.outer,
                    &mut *self.pager,
                ),
                None => Ok(Value::Null),
            },
            WindowKind::LastValue => match frame.last() {
                Some(&last) => eval_eval_row(
                    &self.args[0],
                    &self.eval_rows[sorted[last]],
                    self.source,
                    self.outer,
                    &mut *self.pager,
                ),
                None => Ok(Value::Null),
            },
            WindowKind::NthValue => {
                let value = eval_eval_row(
                    &self.args[1],
                    &self.eval_rows[sorted[position]],
                    self.source,
                    self.outer,
                    &mut *self.pager,
                )?;
                let nth = match eval::numeric(&value) {
                    Some(number) => {
                        let truncated = number.to_i64();
                        if truncated <= 0
                            || (number.to_f64() - truncated as f64).abs() >= f64::EPSILON
                        {
                            return Err(Error::Message(
                                "second argument to nth_value must be a positive integer"
                                    .to_owned(),
                            ));
                        }
                        usize::try_from(truncated).unwrap_or(usize::MAX)
                    }
                    None => {
                        return Err(Error::Message(
                            "second argument to nth_value must be a positive integer".to_owned(),
                        ));
                    }
                };
                match frame.get(nth - 1) {
                    Some(&row) => eval_eval_row(
                        &self.args[0],
                        &self.eval_rows[sorted[row]],
                        self.source,
                        self.outer,
                        &mut *self.pager,
                    ),
                    None => Ok(Value::Null),
                }
            }
            WindowKind::Aggregate => self.aggregate_window(frame, sorted),
            _ => Err(Error::Message(
                "window function has no frame value".to_owned(),
            )),
        }
    }

    fn aggregate_window(&mut self, frame: &[usize], sorted: &[usize]) -> Result<Value> {
        let lower = self.name.to_ascii_lowercase();
        let count_star = lower == "count"
            && (self.args.is_empty()
                || matches!(&self.args[0], Expr::Column { table: None, name } if name == "*"));
        let mut values = Vec::with_capacity(frame.len());
        for &position in frame {
            let eval_row = &self.eval_rows[sorted[position]];
            if let Some(filter) = self.filter
                && !eval::is_truthy(&eval_eval_row(
                    filter,
                    eval_row,
                    self.source,
                    self.outer,
                    &mut *self.pager,
                )?)
            {
                continue;
            }
            if count_star {
                values.push(Value::Integer(1));
            } else {
                values.push(eval_eval_row(
                    &self.args[0],
                    eval_row,
                    self.source,
                    self.outer,
                    &mut *self.pager,
                )?);
            }
        }
        let separator = if self.args.len() == 2 {
            match frame.first() {
                Some(&position) => Some(
                    eval_eval_row(
                        &self.args[1],
                        &self.eval_rows[sorted[position]],
                        self.source,
                        self.outer,
                        &mut *self.pager,
                    )?
                    .to_cli_string(),
                ),
                None => Some(",".to_owned()),
            }
        } else {
            None
        };
        aggregate_values(self.name, &values, separator)
    }

    #[allow(clippy::too_many_lines)]
    fn frame_positions(
        &self,
        position: usize,
        sorted: &[usize],
        groups: &[(usize, usize)],
        group_of: &[usize],
    ) -> Vec<usize> {
        let n = sorted.len();
        let (group_start, group_end) = groups[group_of[position]];
        let Some(frame) = &self.frame else {
            // Implicit frame: RANGE UNBOUNDED PRECEDING AND CURRENT ROW with
            // ORDER BY, the whole partition without.
            let end = if self.spec.order_by.is_empty() {
                n
            } else {
                group_end
            };
            return (0..end).collect();
        };
        let (start, end) = match frame.units {
            FrameUnits::Rows => {
                let n_i64 = n as i64;
                let start = rows_bound(&frame.start, position).clamp(0, n_i64) as usize;
                let end = match &frame.end {
                    CompiledBound::UnboundedFollowing => n,
                    bound => rows_bound(bound, position)
                        .saturating_add(1)
                        .clamp(0, n_i64) as usize,
                };
                (start, end)
            }
            FrameUnits::Groups => {
                let group_count = groups.len();
                let current = group_of[position];
                let start_group = groups_bound(&frame.start, current);
                let start = if start_group < 0 {
                    0
                } else if start_group as usize >= group_count {
                    n
                } else {
                    groups[start_group as usize].0
                };
                let end_group = groups_bound(&frame.end, current);
                let end = if end_group < 0 {
                    0
                } else if end_group as usize >= group_count {
                    n
                } else {
                    groups[end_group as usize].1
                };
                (start, end)
            }
            FrameUnits::Range => {
                let start = match &frame.start {
                    CompiledBound::UnboundedPreceding => 0,
                    CompiledBound::CurrentRow => group_start,
                    CompiledBound::UnboundedFollowing => n,
                    CompiledBound::Preceding(offset) => self.range_position(
                        position,
                        sorted,
                        offset,
                        false,
                        true,
                        group_start,
                        group_end,
                    ),
                    CompiledBound::Following(offset) => self.range_position(
                        position,
                        sorted,
                        offset,
                        true,
                        true,
                        group_start,
                        group_end,
                    ),
                };
                let end = match &frame.end {
                    CompiledBound::UnboundedFollowing => n,
                    CompiledBound::CurrentRow => group_end,
                    CompiledBound::UnboundedPreceding => 0,
                    CompiledBound::Preceding(offset) => self.range_position(
                        position,
                        sorted,
                        offset,
                        false,
                        false,
                        group_start,
                        group_end,
                    ),
                    CompiledBound::Following(offset) => self.range_position(
                        position,
                        sorted,
                        offset,
                        true,
                        false,
                        group_start,
                        group_end,
                    ),
                };
                (start, end)
            }
        };
        if start >= end {
            return Vec::new();
        }
        let mut positions: Vec<usize> = (start..end).collect();
        match frame.exclude {
            FrameExclude::NoOthers => {}
            FrameExclude::CurrentRow => positions.retain(|&row| row != position),
            FrameExclude::Group => {
                positions.retain(|&row| !(group_start..group_end).contains(&row));
            }
            FrameExclude::Ties => {
                positions
                    .retain(|&row| row == position || !(group_start..group_end).contains(&row));
            }
        }
        positions
    }

    #[allow(clippy::too_many_arguments)]
    fn range_position(
        &self,
        position: usize,
        sorted: &[usize],
        offset: &Value,
        following: bool,
        is_start: bool,
        group_start: usize,
        group_end: usize,
    ) -> usize {
        let collation = self.order_collations.first().copied().unwrap_or_default();
        let descending = self
            .spec
            .order_by
            .first()
            .is_some_and(|term| term.descending);
        let Some(current) = self.order_keys[sorted[position]].first() else {
            return if is_start { group_start } else { group_end };
        };
        if !matches!(current, Value::Integer(_) | Value::Real(_)) {
            return if is_start { group_start } else { group_end };
        }
        let boundary = range_boundary(current, offset, following, descending);
        if is_start {
            let mut position = 0;
            while position < sorted.len() {
                let value = &self.order_keys[sorted[position]][0];
                let ordering = value.sort_cmp_with(&boundary, collation);
                let ordering = if descending {
                    ordering.reverse()
                } else {
                    ordering
                };
                if ordering != Ordering::Less {
                    break;
                }
                position += 1;
            }
            position
        } else {
            let mut position = sorted.len();
            while position > 0 {
                let value = &self.order_keys[sorted[position - 1]][0];
                let ordering = value.sort_cmp_with(&boundary, collation);
                let ordering = if descending {
                    ordering.reverse()
                } else {
                    ordering
                };
                if ordering != Ordering::Greater {
                    break;
                }
                position -= 1;
            }
            position
        }
    }
}

fn rows_bound(bound: &CompiledBound, position: usize) -> i64 {
    match bound {
        CompiledBound::UnboundedPreceding => 0,
        CompiledBound::Preceding(offset) => {
            (position as i64).saturating_sub_unsigned(frame_offset(offset) as u64)
        }
        CompiledBound::CurrentRow => position as i64,
        CompiledBound::Following(offset) => {
            (position as i64).saturating_add_unsigned(frame_offset(offset) as u64)
        }
        CompiledBound::UnboundedFollowing => i64::MAX,
    }
}

fn groups_bound(bound: &CompiledBound, group: usize) -> i64 {
    match bound {
        CompiledBound::UnboundedPreceding => 0,
        CompiledBound::Preceding(offset) => {
            (group as i64).saturating_sub_unsigned(frame_offset(offset) as u64)
        }
        CompiledBound::CurrentRow => group as i64,
        CompiledBound::Following(offset) => {
            (group as i64).saturating_add_unsigned(frame_offset(offset) as u64)
        }
        CompiledBound::UnboundedFollowing => i64::MAX,
    }
}

fn frame_offset(value: &Value) -> usize {
    match value {
        Value::Integer(value) => usize::try_from(*value).unwrap_or(usize::MAX),
        _ => 0,
    }
}

/// The ORDER BY value a RANGE bound compares against.
fn range_boundary(current: &Value, offset: &Value, following: bool, descending: bool) -> Value {
    let add = following != descending;
    if let (Value::Integer(current), Value::Integer(offset)) = (current, offset) {
        let result = if add {
            current.checked_add(*offset)
        } else {
            current.checked_sub(*offset)
        };
        if let Some(result) = result {
            return Value::Integer(result);
        }
    }
    let current = eval::numeric(current).map_or(0.0, |number| number.to_f64());
    let offset = eval::numeric(offset).map_or(0.0, |number| number.to_f64());
    Value::Real(if add {
        current + offset
    } else {
        current - offset
    })
}

/// Peer groups of a sorted partition: half-open position ranges and the
/// group index of each position.
fn peer_groups(
    sorted: &[usize],
    order_keys: &[Vec<Value>],
    collations: &[Collation],
    no_order: bool,
) -> (Vec<(usize, usize)>, Vec<usize>) {
    let n = sorted.len();
    if no_order {
        return (vec![(0, n)], vec![0; n]);
    }
    let mut groups = Vec::new();
    let mut group_of = vec![0; n];
    let mut start = 0;
    for position in 1..=n {
        let boundary = position == n
            || !keys_equal_with(
                &order_keys[sorted[position - 1]],
                &order_keys[sorted[position]],
                collations,
            );
        if boundary {
            groups.push((start, position));
            let group = groups.len() - 1;
            for slot in &mut group_of[start..position] {
                *slot = group;
            }
            start = position;
        }
    }
    (groups, group_of)
}

fn keys_equal_with(left: &[Value], right: &[Value], collations: &[Collation]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .enumerate()
            .all(|(index, (left, right))| {
                left.sort_cmp_with(right, collations.get(index).copied().unwrap_or_default())
                    == Ordering::Equal
            })
}

fn compare_window_keys(
    left: &[Value],
    right: &[Value],
    collations: &[Collation],
    terms: &[OrderTerm],
) -> Ordering {
    for (index, term) in terms.iter().enumerate() {
        let collation = collations.get(index).copied().unwrap_or_default();
        let ordering = left[index].sort_cmp_with(&right[index], collation);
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
}

/// Computes the values of every window in `expr`, one vector per occurrence.
fn compute_expr_windows(
    expr: &Expr,
    select: &Select,
    eval_rows: &[EvalRow],
    source: &Source,
    outer: Option<&RowContext<'_>>,
    pager: &mut Pager,
) -> Result<Vec<Vec<Value>>> {
    let mut windows = Vec::new();
    collect_windows(expr, &mut windows);
    windows
        .into_iter()
        .map(|window| compute_window(window, select, eval_rows, source, outer, pager))
        .collect()
}

fn compute_window(
    expr: &Expr,
    select: &Select,
    eval_rows: &[EvalRow],
    source: &Source,
    outer: Option<&RowContext<'_>>,
    pager: &mut Pager,
) -> Result<Vec<Value>> {
    let Expr::Window {
        function,
        filter,
        window,
    } = expr
    else {
        return Err(Error::Message("expected a window function".to_owned()));
    };
    let spec = resolve_window_spec(window, &select.window_defs, true)?;
    let Expr::Function {
        name,
        args,
        distinct,
    } = &**function
    else {
        return Err(Error::Message(
            "expected a function call in a window".to_owned(),
        ));
    };
    let kind = window_kind(name, args.len(), *distinct, filter.is_some())?;
    check_no_nested_windows(function, filter.as_deref(), &spec)?;
    let frame = spec
        .frame
        .as_ref()
        .map(|frame| compile_frame(frame, spec.order_by.len()))
        .transpose()?;

    let mut values = vec![Value::Null; eval_rows.len()];
    if eval_rows.is_empty() {
        return Ok(values);
    }

    let partition_collations: Vec<Collation> = spec
        .partition_by
        .iter()
        .map(|expr| scope_collation(expr, &source.tables, outer))
        .collect();
    let order_collations: Vec<Collation> = spec
        .order_by
        .iter()
        .map(|term| scope_collation(&term.expr, &source.tables, outer))
        .collect();

    let mut partition_keys: Vec<Vec<Value>> = Vec::with_capacity(eval_rows.len());
    let mut order_keys: Vec<Vec<Value>> = Vec::with_capacity(eval_rows.len());
    for eval_row in eval_rows {
        partition_keys.push(
            spec.partition_by
                .iter()
                .map(|expr| eval_eval_row(expr, eval_row, source, outer, &mut *pager))
                .collect::<Result<_>>()?,
        );
        order_keys.push(
            spec.order_by
                .iter()
                .map(|term| eval_eval_row(&term.expr, eval_row, source, outer, &mut *pager))
                .collect::<Result<_>>()?,
        );
    }

    let mut partitions: Vec<Vec<usize>> = Vec::new();
    let mut partition_reprs: Vec<Vec<Value>> = Vec::new();
    for (index, key) in partition_keys.iter().enumerate() {
        if let Some(position) = partition_reprs
            .iter()
            .position(|repr| keys_equal_with(repr, key, &partition_collations))
        {
            partitions[position].push(index);
        } else {
            partition_reprs.push(key.clone());
            partitions.push(vec![index]);
        }
    }

    let mut run = WindowRun {
        kind,
        name,
        args,
        filter: filter.as_deref(),
        spec: &spec,
        frame,
        order_keys: &order_keys,
        order_collations: &order_collations,
        eval_rows,
        source,
        outer,
        pager,
    };
    for partition in &partitions {
        run.compute_partition(partition, &mut values)?;
    }
    Ok(values)
}

fn check_no_nested_windows(
    function: &Expr,
    filter: Option<&Expr>,
    spec: &WindowSpec,
) -> Result<()> {
    let mut candidates: Vec<&Expr> = vec![function];
    if let Some(filter) = filter {
        candidates.push(filter);
    }
    candidates.extend(spec.partition_by.iter());
    candidates.extend(spec.order_by.iter().map(|term| &term.expr));
    if let Some(frame) = &spec.frame {
        for bound in [&frame.start, &frame.end] {
            match bound {
                FrameBound::Preceding(expr) | FrameBound::Following(expr) => candidates.push(expr),
                FrameBound::UnboundedPreceding
                | FrameBound::CurrentRow
                | FrameBound::UnboundedFollowing => {}
            }
        }
    }
    for candidate in candidates {
        if let Some(inner) = find_window(candidate) {
            return Err(misuse_window(inner));
        }
    }
    Ok(())
}

fn misuse_window(window: &Expr) -> Error {
    let name = match window {
        Expr::Window { function, .. } => match &**function {
            Expr::Function { name, .. } => name.as_str(),
            _ => "window",
        },
        _ => "window",
    };
    Error::Message(format!("misuse of window function {name}()"))
}

/// Finds the first window in an expression, not looking into subqueries.
fn find_window(expr: &Expr) -> Option<&Expr> {
    match expr {
        Expr::Window { .. } => Some(expr),
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::InSubquery { expr, .. }
        | Expr::Cast { expr, .. } => find_window(expr),
        Expr::Binary { left, right, .. } => find_window(left).or_else(|| find_window(right)),
        Expr::Between {
            expr, low, high, ..
        } => find_window(expr)
            .or_else(|| find_window(low))
            .or_else(|| find_window(high)),
        Expr::InList { expr, list, .. } => {
            find_window(expr).or_else(|| list.iter().find_map(find_window))
        }
        Expr::Row(items) => items.iter().find_map(find_window),
        Expr::Function { args, .. } => args.iter().find_map(find_window),
        Expr::Like {
            expr,
            pattern,
            escape,
        } => find_window(expr)
            .or_else(|| find_window(pattern))
            .or_else(|| escape.as_deref().and_then(find_window)),
        Expr::Case {
            base,
            whens,
            else_expr,
        } => base
            .as_deref()
            .and_then(find_window)
            .or_else(|| {
                whens
                    .iter()
                    .find_map(|(when, then)| find_window(when).or_else(|| find_window(then)))
            })
            .or_else(|| else_expr.as_deref().and_then(find_window)),
        Expr::Raise { message, .. } => message.as_deref().and_then(find_window),
        Expr::Literal(_)
        | Expr::TriggerValue { .. }
        | Expr::Parameter(_)
        | Expr::Column { .. }
        | Expr::Subquery(_)
        | Expr::Exists { .. } => None,
    }
}

/// Rejects windows where SQLite does not allow them, and window-only
/// functions used without `OVER`.
fn validate_select_windows(select: &Select) -> Result<()> {
    if let Some(filter) = &select.filter {
        reject_windows(filter)?;
    }
    for group in &select.group_by {
        reject_windows(group)?;
    }
    if let Some(having) = &select.having {
        reject_windows(having)?;
    }
    if let Some(limit) = &select.limit {
        reject_windows(limit)?;
    }
    if let Some(offset) = &select.offset {
        reject_windows(offset)?;
    }
    for table in &select.from {
        if let Some(on) = &table.on {
            reject_windows(on)?;
        }
    }
    for item in &select.items {
        if let SelectItem::Expr { expr, .. } = item {
            check_bare_window_functions(expr)?;
        }
    }
    for term in &select.order_by {
        check_bare_window_functions(&term.expr)?;
    }
    // Definitions are resolved eagerly so errors in unused named windows are
    // still reported.
    for index in 0..select.window_defs.len() {
        resolve_window_def(index, &select.window_defs)?;
    }
    Ok(())
}

fn reject_windows(expr: &Expr) -> Result<()> {
    if let Some(window) = find_window(expr) {
        return Err(misuse_window(window));
    }
    check_bare_window_functions(expr)
}

/// Rejects window-only functions that are not attached to an `OVER`, and
/// windows nested inside aggregate arguments.
fn check_bare_window_functions(expr: &Expr) -> Result<()> {
    check_window_placement(expr, false)
}

#[allow(clippy::too_many_lines)]
fn check_window_placement(expr: &Expr, inside_aggregate: bool) -> Result<()> {
    match expr {
        Expr::Function { name, args, .. } => {
            if is_window_only_function(name) {
                return Err(Error::Message(format!(
                    "misuse of window function {name}()"
                )));
            }
            let nested = inside_aggregate || eval::is_aggregate(name, args.len());
            for arg in args {
                check_window_placement(arg, nested)?;
            }
            Ok(())
        }
        Expr::Window {
            function,
            filter,
            window,
        } => {
            if inside_aggregate {
                return Err(misuse_window(expr));
            }
            match &**function {
                Expr::Function { args, .. } => {
                    for arg in args {
                        check_window_placement(arg, false)?;
                    }
                }
                other => check_window_placement(other, false)?,
            }
            if let Some(filter) = filter {
                check_window_placement(filter, false)?;
            }
            for expr in &window.partition_by {
                check_window_placement(expr, false)?;
            }
            for term in &window.order_by {
                check_window_placement(&term.expr, false)?;
            }
            if let Some(frame) = &window.frame {
                for bound in [&frame.start, &frame.end] {
                    match bound {
                        FrameBound::Preceding(expr) | FrameBound::Following(expr) => {
                            check_window_placement(expr, false)?;
                        }
                        FrameBound::UnboundedPreceding
                        | FrameBound::CurrentRow
                        | FrameBound::UnboundedFollowing => {}
                    }
                }
            }
            Ok(())
        }
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::InSubquery { expr, .. }
        | Expr::Cast { expr, .. } => check_window_placement(expr, inside_aggregate),
        Expr::Binary { left, right, .. } => {
            check_window_placement(left, inside_aggregate)?;
            check_window_placement(right, inside_aggregate)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            check_window_placement(expr, inside_aggregate)?;
            check_window_placement(low, inside_aggregate)?;
            check_window_placement(high, inside_aggregate)
        }
        Expr::InList { expr, list, .. } => {
            check_window_placement(expr, inside_aggregate)?;
            for item in list {
                check_window_placement(item, inside_aggregate)?;
            }
            Ok(())
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            check_window_placement(expr, inside_aggregate)?;
            check_window_placement(pattern, inside_aggregate)?;
            if let Some(escape) = escape {
                check_window_placement(escape, inside_aggregate)?;
            }
            Ok(())
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            if let Some(base) = base {
                check_window_placement(base, inside_aggregate)?;
            }
            for (when, then) in whens {
                check_window_placement(when, inside_aggregate)?;
                check_window_placement(then, inside_aggregate)?;
            }
            if let Some(else_expr) = else_expr {
                check_window_placement(else_expr, inside_aggregate)?;
            }
            Ok(())
        }
        Expr::Raise { message, .. } => match message {
            Some(message) => check_window_placement(message, inside_aggregate),
            None => Ok(()),
        },
        Expr::Row(items) => {
            for item in items {
                check_window_placement(item, inside_aggregate)?;
            }
            Ok(())
        }
        Expr::Literal(_)
        | Expr::TriggerValue { .. }
        | Expr::Parameter(_)
        | Expr::Column { .. }
        | Expr::Subquery(_)
        | Expr::Exists { .. } => Ok(()),
    }
}

/// Collects windows in evaluation order (outermost first).
fn collect_windows<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    match expr {
        Expr::Window { .. } => out.push(expr),
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::InSubquery { expr, .. }
        | Expr::Cast { expr, .. } => collect_windows(expr, out),
        Expr::Binary { left, right, .. } => {
            collect_windows(left, out);
            collect_windows(right, out);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_windows(expr, out);
            collect_windows(low, out);
            collect_windows(high, out);
        }
        Expr::InList { expr, list, .. } => {
            collect_windows(expr, out);
            for item in list {
                collect_windows(item, out);
            }
        }
        Expr::Row(items) => {
            for item in items {
                collect_windows(item, out);
            }
        }
        Expr::Function { args, .. } => {
            for arg in args {
                collect_windows(arg, out);
            }
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            collect_windows(expr, out);
            collect_windows(pattern, out);
            if let Some(escape) = escape {
                collect_windows(escape, out);
            }
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            if let Some(base) = base {
                collect_windows(base, out);
            }
            for (when, then) in whens {
                collect_windows(when, out);
                collect_windows(then, out);
            }
            if let Some(else_expr) = else_expr {
                collect_windows(else_expr, out);
            }
        }
        Expr::Raise { message, .. } => {
            if let Some(message) = message {
                collect_windows(message, out);
            }
        }
        Expr::Literal(_)
        | Expr::TriggerValue { .. }
        | Expr::Parameter(_)
        | Expr::Column { .. }
        | Expr::Subquery(_)
        | Expr::Exists { .. } => {}
    }
}

/// Replaces each window in `expr` with its precomputed value for `row`.
#[allow(clippy::too_many_lines)]
fn substitute_window_values(
    expr: &Expr,
    values: &[Vec<Value>],
    counter: &mut usize,
    row: usize,
) -> Expr {
    let substitute =
        |expr: &Expr, counter: &mut usize| substitute_window_values(expr, values, counter, row);
    match expr {
        Expr::Window { .. } => {
            let value = values
                .get(*counter)
                .and_then(|window| window.get(row))
                .cloned()
                .unwrap_or(Value::Null);
            *counter += 1;
            Expr::Literal(value_to_literal(value))
        }
        Expr::Unary { op, expr } => Expr::Unary {
            op: *op,
            expr: Box::new(substitute(expr, counter)),
        },
        Expr::Binary { left, op, right } => Expr::Binary {
            left: Box::new(substitute(left, counter)),
            op: *op,
            right: Box::new(substitute(right, counter)),
        },
        Expr::Between {
            expr,
            low,
            high,
            not,
        } => Expr::Between {
            expr: Box::new(substitute(expr, counter)),
            low: Box::new(substitute(low, counter)),
            high: Box::new(substitute(high, counter)),
            not: *not,
        },
        Expr::InList { expr, list, not } => Expr::InList {
            expr: Box::new(substitute(expr, counter)),
            list: list.iter().map(|item| substitute(item, counter)).collect(),
            not: *not,
        },
        Expr::Function {
            name,
            args,
            distinct,
        } => Expr::Function {
            name: name.clone(),
            args: args.iter().map(|arg| substitute(arg, counter)).collect(),
            distinct: *distinct,
        },
        Expr::Like {
            expr,
            pattern,
            escape,
        } => Expr::Like {
            expr: Box::new(substitute(expr, counter)),
            pattern: Box::new(substitute(pattern, counter)),
            escape: escape
                .as_ref()
                .map(|escape| Box::new(substitute(escape, counter))),
        },
        Expr::Parenthesized(expr) => Expr::Parenthesized(Box::new(substitute(expr, counter))),
        Expr::Collate { expr, collation } => Expr::Collate {
            expr: Box::new(substitute(expr, counter)),
            collation: collation.clone(),
        },
        Expr::Cast { expr, type_name } => Expr::Cast {
            expr: Box::new(substitute(expr, counter)),
            type_name: type_name.clone(),
        },
        Expr::Case {
            base,
            whens,
            else_expr,
        } => Expr::Case {
            base: base
                .as_ref()
                .map(|base| Box::new(substitute(base, counter))),
            whens: whens
                .iter()
                .map(|(when, then)| (substitute(when, counter), substitute(then, counter)))
                .collect(),
            else_expr: else_expr
                .as_ref()
                .map(|expr| Box::new(substitute(expr, counter))),
        },
        Expr::InSubquery {
            expr,
            subquery,
            not,
        } => Expr::InSubquery {
            expr: Box::new(substitute(expr, counter)),
            subquery: subquery.clone(),
            not: *not,
        },
        Expr::Raise { action, message } => Expr::Raise {
            action: *action,
            message: message
                .as_ref()
                .map(|message| Box::new(substitute(message, counter))),
        },
        Expr::Row(items) => Expr::Row(items.iter().map(|item| substitute(item, counter)).collect()),
        Expr::Literal(_)
        | Expr::TriggerValue { .. }
        | Expr::Parameter(_)
        | Expr::Column { .. }
        | Expr::Subquery(_)
        | Expr::Exists { .. } => expr.clone(),
    }
}

/// Rewrites an expression, running any subquery it contains. Correlated
/// subqueries are not supported: they fail when their outer columns are
/// resolved against the subquery alone.
///
/// Statement paths evaluate expressions lazily with [`eval::eval_with`]
/// instead; this eager resolver remains for a trigger's `WHEN` clause, which
/// has a fixed scope (only `NEW`/`OLD` values are substituted, with no row
/// context for subqueries to correlate against).
#[allow(clippy::too_many_lines)]
pub(super) fn resolve_subqueries(expr: &Expr, pager: &mut Pager) -> Result<Expr> {
    Ok(match expr {
        Expr::Subquery(query) => {
            let result = execute_query(pager, query)?;
            if result.columns.len() > 1 {
                return Err(Error::Unsupported("multi-column scalar subqueries"));
            }
            let value = result
                .rows
                .into_iter()
                .next()
                .and_then(|row| row.into_iter().next())
                .unwrap_or(Value::Null);
            Expr::Literal(subquery_literal(value, ColumnMeta::default()))
        }
        Expr::Exists { subquery, not } => {
            let exists = !execute_query(pager, subquery)?.rows.is_empty();
            let value = i64::from(if *not { !exists } else { exists });
            Expr::Literal(Literal::Integer(value))
        }
        Expr::InSubquery {
            expr,
            subquery,
            not,
        } => {
            let expr = resolve_subqueries(expr, pager)?;
            let result = execute_query(pager, subquery)?;
            if result.columns.len() != 1 {
                return Err(Error::Unsupported("multi-column IN subqueries"));
            }
            let mut list = Vec::with_capacity(result.rows.len());
            for row in result.rows {
                if let Some(value) = row.into_iter().next() {
                    list.push(Expr::Literal(subquery_literal(
                        value,
                        ColumnMeta::default(),
                    )));
                }
            }
            Expr::InList {
                expr: Box::new(expr),
                list,
                not: *not,
            }
        }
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
        Expr::Unary { op, expr } => Expr::Unary {
            op: *op,
            expr: Box::new(resolve_subqueries(expr, pager)?),
        },
        Expr::Binary { left, op, right } => Expr::Binary {
            left: Box::new(resolve_subqueries(left, pager)?),
            op: *op,
            right: Box::new(resolve_subqueries(right, pager)?),
        },
        Expr::Between {
            expr,
            low,
            high,
            not,
        } => Expr::Between {
            expr: Box::new(resolve_subqueries(expr, pager)?),
            low: Box::new(resolve_subqueries(low, pager)?),
            high: Box::new(resolve_subqueries(high, pager)?),
            not: *not,
        },
        Expr::InList { expr, list, not } => Expr::InList {
            expr: Box::new(resolve_subqueries(expr, pager)?),
            list: list
                .iter()
                .map(|item| resolve_subqueries(item, pager))
                .collect::<Result<_>>()?,
            not: *not,
        },
        Expr::Function {
            name,
            args,
            distinct,
        } => Expr::Function {
            name: name.clone(),
            args: args
                .iter()
                .map(|arg| resolve_subqueries(arg, pager))
                .collect::<Result<_>>()?,
            distinct: *distinct,
        },
        Expr::Like {
            expr,
            pattern,
            escape,
        } => Expr::Like {
            expr: Box::new(resolve_subqueries(expr, pager)?),
            pattern: Box::new(resolve_subqueries(pattern, pager)?),
            escape: escape
                .as_ref()
                .map(|escape| resolve_subqueries(escape, pager).map(Box::new))
                .transpose()?,
        },
        Expr::Parenthesized(expr) => {
            Expr::Parenthesized(Box::new(resolve_subqueries(expr, pager)?))
        }
        Expr::Collate { expr, collation } => Expr::Collate {
            expr: Box::new(resolve_subqueries(expr, pager)?),
            collation: collation.clone(),
        },
        Expr::Cast { expr, type_name } => Expr::Cast {
            expr: Box::new(resolve_subqueries(expr, pager)?),
            type_name: type_name.clone(),
        },
        Expr::Case {
            base,
            whens,
            else_expr,
        } => Expr::Case {
            base: base
                .as_ref()
                .map(|base| resolve_subqueries(base, pager).map(Box::new))
                .transpose()?,
            whens: whens
                .iter()
                .map(|(when, then)| {
                    Ok((
                        resolve_subqueries(when, pager)?,
                        resolve_subqueries(then, pager)?,
                    ))
                })
                .collect::<Result<_>>()?,
            else_expr: else_expr
                .as_ref()
                .map(|expr| resolve_subqueries(expr, pager).map(Box::new))
                .transpose()?,
        },
        Expr::Raise { action, message } => Expr::Raise {
            action: *action,
            message: message
                .as_ref()
                .map(|message| resolve_subqueries(message, pager).map(Box::new))
                .transpose()?,
        },
        Expr::Window {
            function,
            filter,
            window,
        } => Expr::Window {
            function: Box::new(resolve_subqueries(function, pager)?),
            filter: filter
                .as_ref()
                .map(|filter| resolve_subqueries(filter, pager).map(Box::new))
                .transpose()?,
            window: resolve_window_subqueries(window, pager)?,
        },
        Expr::Row(items) => Expr::Row(
            items
                .iter()
                .map(|item| resolve_subqueries(item, pager))
                .collect::<Result<_>>()?,
        ),
    })
}

/// Wraps a subquery result so it keeps the result column's affinity and
/// collation. It is always annotated, even without metadata, so an integer
/// result is never mistaken for an ORDER BY / GROUP BY ordinal.
fn subquery_literal(value: Value, meta: ColumnMeta) -> Literal {
    Literal::SubqueryValue {
        value: Box::new(value_to_literal(value)),
        affinity: meta
            .affinity
            .filter(|affinity| *affinity != Affinity::Blob)
            .map(|affinity| affinity_name(affinity).to_owned()),
        collation: meta
            .collation
            .filter(|collation| *collation != Collation::Binary)
            .map(|collation| collation_name(collation).to_owned()),
    }
}

fn affinity_name(affinity: Affinity) -> &'static str {
    match affinity {
        Affinity::Blob => "BLOB",
        Affinity::Text => "TEXT",
        Affinity::Numeric => "NUMERIC",
        Affinity::Integer => "INTEGER",
        Affinity::Real => "REAL",
    }
}

fn collation_name(collation: Collation) -> &'static str {
    match collation {
        Collation::Binary => "BINARY",
        Collation::NoCase => "NOCASE",
        Collation::RTrim => "RTRIM",
    }
}

/// Runs uncorrelated subqueries inside a window specification.
fn resolve_window_subqueries(window: &WindowSpec, pager: &mut Pager) -> Result<WindowSpec> {
    let mut window = window.clone();
    for expr in &mut window.partition_by {
        *expr = resolve_subqueries(expr, pager)?;
    }
    for term in &mut window.order_by {
        term.expr = resolve_subqueries(&term.expr, pager)?;
    }
    if let Some(frame) = &mut window.frame {
        for bound in [&mut frame.start, &mut frame.end] {
            match bound {
                FrameBound::Preceding(expr) | FrameBound::Following(expr) => {
                    **expr = resolve_subqueries(expr, pager)?;
                }
                FrameBound::UnboundedPreceding
                | FrameBound::CurrentRow
                | FrameBound::UnboundedFollowing => {}
            }
        }
    }
    Ok(window)
}

/// Replaces references to select-list aliases with their expressions.
#[allow(clippy::too_many_lines)]
fn resolve_aliases(expr: &Expr, select: &Select) -> Result<Expr> {
    Ok(match expr {
        Expr::Column { table: None, name } => {
            let mut resolved = None;
            for item in &select.items {
                if let SelectItem::Expr {
                    expr,
                    alias: Some(alias),
                } = item
                    && alias.eq_ignore_ascii_case(name)
                {
                    resolved = Some(expr.clone());
                    break;
                }
            }
            resolved.unwrap_or_else(|| expr.clone())
        }
        Expr::Unary { op, expr } => Expr::Unary {
            op: *op,
            expr: Box::new(resolve_aliases(expr, select)?),
        },
        Expr::Binary { left, op, right } => Expr::Binary {
            left: Box::new(resolve_aliases(left, select)?),
            op: *op,
            right: Box::new(resolve_aliases(right, select)?),
        },
        Expr::Between {
            expr,
            low,
            high,
            not,
        } => Expr::Between {
            expr: Box::new(resolve_aliases(expr, select)?),
            low: Box::new(resolve_aliases(low, select)?),
            high: Box::new(resolve_aliases(high, select)?),
            not: *not,
        },
        Expr::InList { expr, list, not } => Expr::InList {
            expr: Box::new(resolve_aliases(expr, select)?),
            list: list
                .iter()
                .map(|item| resolve_aliases(item, select))
                .collect::<Result<_>>()?,
            not: *not,
        },
        Expr::Function {
            name,
            args,
            distinct,
        } => Expr::Function {
            name: name.clone(),
            args: args
                .iter()
                .map(|arg| resolve_aliases(arg, select))
                .collect::<Result<_>>()?,
            distinct: *distinct,
        },
        Expr::Like {
            expr,
            pattern,
            escape,
        } => Expr::Like {
            expr: Box::new(resolve_aliases(expr, select)?),
            pattern: Box::new(resolve_aliases(pattern, select)?),
            escape: escape
                .as_ref()
                .map(|escape| resolve_aliases(escape, select).map(Box::new))
                .transpose()?,
        },
        Expr::Parenthesized(expr) => Expr::Parenthesized(Box::new(resolve_aliases(expr, select)?)),
        Expr::Cast { expr, type_name } => Expr::Cast {
            expr: Box::new(resolve_aliases(expr, select)?),
            type_name: type_name.clone(),
        },
        Expr::Collate { expr, collation } => Expr::Collate {
            expr: Box::new(resolve_aliases(expr, select)?),
            collation: collation.clone(),
        },
        Expr::Case {
            base,
            whens,
            else_expr,
        } => Expr::Case {
            base: base
                .as_ref()
                .map(|base| resolve_aliases(base, select).map(Box::new))
                .transpose()?,
            whens: whens
                .iter()
                .map(|(when, then)| {
                    Ok((
                        resolve_aliases(when, select)?,
                        resolve_aliases(then, select)?,
                    ))
                })
                .collect::<Result<_>>()?,
            else_expr: else_expr
                .as_ref()
                .map(|expr| resolve_aliases(expr, select).map(Box::new))
                .transpose()?,
        },
        Expr::InSubquery {
            expr,
            subquery,
            not,
        } => Expr::InSubquery {
            expr: Box::new(resolve_aliases(expr, select)?),
            subquery: subquery.clone(),
            not: *not,
        },
        Expr::Raise { action, message } => Expr::Raise {
            action: *action,
            message: message
                .as_ref()
                .map(|message| resolve_aliases(message, select).map(Box::new))
                .transpose()?,
        },
        Expr::Subquery(query) => match trivial_scalar_query(query) {
            // `(SELECT x)` with no FROM is just `x`, so it can be inlined and
            // its column references resolved against the outer select. Keep
            // the parentheses so an integer result is not read as an ordinal.
            Some(inner) => Expr::Parenthesized(Box::new(resolve_aliases(inner, select)?)),
            None => Expr::Subquery(query.clone()),
        },
        Expr::Column { table: Some(_), .. }
        | Expr::Exists { .. }
        | Expr::Row(_)
        | Expr::Window { .. }
        | Expr::TriggerValue { .. }
        | Expr::Parameter(_)
        | Expr::Literal(_) => expr.clone(),
    })
}

/// Resolves select-list aliases in a WHERE clause.
///
/// Unlike GROUP BY, HAVING and ORDER BY, WHERE prefers a real column over a
/// select alias of the same name, so aliases shadowed by a column in the FROM
/// scope are left out of the alias scope (including inside inlined
/// subqueries).
fn resolve_where_aliases(expr: &Expr, select: &Select, tables: &[SourceTable]) -> Result<Expr> {
    let shadowed: Vec<&str> = select
        .items
        .iter()
        .filter_map(|item| match item {
            SelectItem::Expr {
                alias: Some(alias), ..
            } if scope_has_column(tables, alias) => Some(alias.as_str()),
            _ => None,
        })
        .collect();
    if shadowed.is_empty() {
        return resolve_aliases(expr, select);
    }
    let mut scope = select.clone();
    scope.items.retain(|item| match item {
        SelectItem::Expr {
            alias: Some(alias), ..
        } => !shadowed
            .iter()
            .any(|shadowed| shadowed.eq_ignore_ascii_case(alias)),
        _ => true,
    });
    resolve_aliases(expr, &scope)
}

/// Whether an unqualified name resolves to a column in `tables`.
fn scope_has_column(tables: &[SourceTable], name: &str) -> bool {
    tables.iter().any(|table| {
        (0..table.columns.len())
            .any(|index| table.is_visible(index) && table.columns[index].eq_ignore_ascii_case(name))
    }) || (eval::is_rowid_name(name) && !tables.is_empty())
}

/// The expression of a `(SELECT expr)` subquery that has no FROM and nothing
/// that would make inlining it change its meaning.
fn trivial_scalar_query(query: &Query) -> Option<&Expr> {
    let Query::Select(select) = query else {
        return None;
    };
    trivial_scalar_select(select)
}

fn trivial_scalar_select(select: &Select) -> Option<&Expr> {
    if select.with.is_some()
        || !select.from.is_empty()
        || select.filter.is_some()
        || !select.group_by.is_empty()
        || select.having.is_some()
        || !select.window_defs.is_empty()
        || !select.order_by.is_empty()
        || select.limit.is_some()
        || select.offset.is_some()
    {
        return None;
    }
    let [SelectItem::Expr { expr, .. }] = select.items.as_slice() else {
        return None;
    };
    if contains_aggregate(expr) || contains_window(expr) {
        return None;
    }
    Some(expr)
}

fn execute_compound(pager: &mut Pager, compound: &Compound) -> Result<QueryResult> {
    execute_compound_with_outer(pager, compound, None)
}

fn execute_compound_with_outer(
    pager: &mut Pager,
    compound: &Compound,
    outer: Option<&RowContext<'_>>,
) -> Result<QueryResult> {
    let mut compound = compound.clone();
    normalize_compound(pager, &mut compound)?;
    let compound = &compound;

    let mut result = execute_select_with_outer(pager, &compound.parts[0], outer)?;
    for (op, part) in compound.ops.iter().zip(&compound.parts[1..]) {
        let next = execute_select_with_outer(pager, part, outer)?;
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

    let (limit, offset) = compound_limits(pager, compound)?;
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

fn compound_limits(pager: &mut Pager, compound: &Compound) -> Result<(Option<usize>, usize)> {
    let limit = match &compound.limit {
        Some(expr) => limit_value(&eval_constant_query(pager, expr)?)?,
        None => None,
    };
    let offset = match &compound.offset {
        Some(expr) => offset_value(&eval_constant_query(pager, expr)?)?,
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
                    columns.extend(
                        table
                            .columns
                            .iter()
                            .enumerate()
                            .filter(|(index, _)| table.is_visible(*index))
                            .map(|(_, column)| column.clone()),
                    );
                }
            }
            SelectItem::Expr { expr, alias } => {
                columns.push(alias.clone().unwrap_or_else(|| output_name(expr)));
            }
        }
    }
    Ok(columns)
}

/// Metadata for each output column, parallel to [`output_columns`].
fn output_column_metas(
    source: &Source,
    select: &Select,
    outer: Option<&RowContext<'_>>,
) -> Vec<ColumnMeta> {
    let scope = metadata_scope(&source.tables);
    let context = RowContext::nested(&scope, outer);
    let mut metas = Vec::new();
    for item in &select.items {
        match item {
            SelectItem::Wildcard => {
                for table in &source.tables {
                    for index in 0..table.columns.len() {
                        if table.is_visible(index) {
                            metas.push(ColumnMeta {
                                affinity: table.affinities.get(index).copied(),
                                collation: table.collations.get(index).copied(),
                            });
                        }
                    }
                }
            }
            SelectItem::Expr { expr, .. } => metas.push(ColumnMeta {
                affinity: eval::expression_affinity(expr, &context),
                collation: Some(eval::sort_collation(expr, &context)),
            }),
        }
    }
    metas
}

struct TableInfo {
    name: String,
    root: u32,
    columns: Vec<String>,
    collations: Vec<Collation>,
    affinities: Vec<Affinity>,
    alias_indices: Vec<usize>,
    indexes: Vec<IndexInfo>,
    without_rowid: bool,
    /// Declared defaults, used to pad records written before ADD COLUMN.
    defaults: Vec<(usize, Expr)>,
    /// Table definition, for generated columns and `STRICT` metadata.
    def: Option<Rc<TableDef>>,
}

fn table_info(pager: &mut Pager, table_ref: &TableRef) -> Result<TableInfo> {
    let Some(table_name) = table_ref.table_name() else {
        return Err(Error::Unsupported("table metadata for a derived table"));
    };
    if table_name.eq_ignore_ascii_case("sqlite_schema")
        || table_name.eq_ignore_ascii_case("sqlite_master")
    {
        return Ok(TableInfo {
            name: table_ref
                .alias
                .clone()
                .unwrap_or_else(|| "sqlite_schema".to_owned()),
            root: 1,
            columns: ["type", "name", "tbl_name", "rootpage", "sql"]
                .map(str::to_owned)
                .to_vec(),
            collations: vec![Collation::Binary; 5],
            affinities: vec![
                Affinity::Text,
                Affinity::Text,
                Affinity::Text,
                Affinity::Integer,
                Affinity::Text,
            ],
            alias_indices: Vec::new(),
            indexes: Vec::new(),
            without_rowid: false,
            defaults: Vec::new(),
            def: None,
        });
    }

    let entries = schema::load(pager)?;
    let entry = entries
        .iter()
        .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(table_name))
        .ok_or_else(|| Error::TableNotFound(table_name.to_owned()))?;

    let def = pager
        .table_def(&entry.name)?
        .ok_or(Error::Unsupported("virtual tables"))?;

    let columns: Vec<String> = def
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();
    let collations = column_collations(&def)?;
    let affinities = column_affinities(&def);
    let alias_indices: Vec<usize> = def
        .columns
        .iter()
        .enumerate()
        .filter(|(_, column)| column.rowid_alias)
        .map(|(index, _)| index)
        .collect();
    let indexes = if def.without_rowid {
        // Secondary indexes on WITHOUT ROWID tables end with primary key
        // columns instead of a rowid, which the read path does not model yet.
        Vec::new()
    } else {
        readable_indexes(&entries, table_name, &def)
    };

    Ok(TableInfo {
        name: table_ref
            .alias
            .clone()
            .unwrap_or_else(|| table_name.to_owned()),
        root: entry.root_page,
        columns,
        collations,
        affinities,
        alias_indices,
        indexes,
        without_rowid: def.without_rowid,
        defaults: def.defaults.clone(),
        def: Some(def),
    })
}

/// Maps each record field of a WITHOUT ROWID table to its declared column.
///
/// Fields are the primary key columns (deduplicated by column and collation)
/// followed by the remaining columns in declared order.
/// Whether two collation names mean the same collation.
fn same_collation(left: Option<&str>, right: Option<&str>) -> bool {
    left.unwrap_or("BINARY")
        .eq_ignore_ascii_case(right.unwrap_or("BINARY"))
}

fn without_rowid_pk_columns(def: &TableDef) -> Vec<usize> {
    let mut columns: Vec<usize> = Vec::new();
    let mut seen: Vec<(usize, Option<String>)> = Vec::new();
    for pk in &def.primary_key {
        let collation = pk.collation.clone().or_else(|| {
            def.columns
                .get(pk.column)
                .and_then(|column| column.collation.clone())
        });
        if seen.iter().any(|(column, existing)| {
            *column == pk.column && same_collation(existing.as_deref(), collation.as_deref())
        }) {
            continue;
        }
        seen.push((pk.column, collation));
        columns.push(pk.column);
    }
    columns
}

fn without_rowid_layout(def: &TableDef) -> Vec<usize> {
    let mut layout = without_rowid_pk_columns(def);
    for index in 0..def.columns.len() {
        if !def.is_virtual(index) && !layout.contains(&index) {
            layout.push(index);
        }
    }
    layout
}

/// Resolves each column's declared collation, defaulting to BINARY.
fn column_collations(def: &TableDef) -> Result<Vec<Collation>> {
    def.columns
        .iter()
        .map(|column| match column.collation.as_deref() {
            Some(name) => {
                Collation::from_name(name).ok_or_else(|| Error::Collation(name.to_owned()))
            }
            None => Ok(Collation::default()),
        })
        .collect()
}

/// Resolves each column's affinity from its declared type.
fn column_affinities(def: &TableDef) -> Vec<Affinity> {
    def.columns
        .iter()
        .map(|column| {
            // `ANY` has no affinity in a STRICT table, but keeps NUMERIC
            // affinity elsewhere.
            if def.strict
                && column
                    .type_name
                    .as_deref()
                    .is_some_and(|name| name.eq_ignore_ascii_case("ANY"))
            {
                Affinity::Blob
            } else {
                Affinity::of_type(column.type_name.as_deref())
            }
        })
        .collect()
}

/// Record field position -> declared column index.
fn stored_layout(def: &TableDef) -> Vec<usize> {
    if def.without_rowid {
        without_rowid_layout(def)
    } else {
        def.stored_columns()
    }
}

/// Encodes the stored columns of a row, dropping virtual generated columns.
fn encode_stored(def: &TableDef, values: &[Value]) -> Vec<u8> {
    let record: Vec<Value> = stored_layout(def)
        .iter()
        .map(|&column| values.get(column).cloned().unwrap_or(Value::Null))
        .collect();
    record::encode(&record)
}

/// Rebuilds a full row (all declared columns) from a stored record.
fn decode_row(def: &TableDef, fields: &[Value], rowid: Option<i64>) -> Result<Vec<Value>> {
    let layout = stored_layout(def);
    let mut values = vec![Value::Null; def.columns.len()];
    let mut seen = vec![false; def.columns.len()];
    for (position, field) in fields.iter().enumerate() {
        let Some(&column) = layout.get(position) else {
            break;
        };
        // A repeated primary key column keeps its first occurrence.
        if !seen[column] {
            values[column] = field.clone();
            seen[column] = true;
        }
    }
    let affinities = column_affinities(def);
    for &column in layout.iter().skip(fields.len()) {
        if let Some((_, expr)) = def.defaults.iter().find(|(target, _)| *target == column) {
            values[column] = eval_constant(expr)?.apply_affinity(affinities[column]);
        }
    }
    if let Some(rowid) = rowid
        && let Some(index) = def.columns.iter().position(|column| column.rowid_alias)
    {
        values[index] = Value::Integer(rowid);
    }
    // SQLite stores integral reals as integers and restores them for
    // REAL-affinity columns on read.
    for (index, affinity) in affinities.iter().enumerate() {
        if *affinity == Affinity::Real
            && let Value::Integer(integer) = values[index]
        {
            values[index] = Value::Real(integer as f64);
        }
    }
    compute_generated(def, &mut values, rowid, true)?;
    Ok(values)
}

/// Computes generated columns in dependency order.
///
/// With `virtual_only`, stored generated columns are left as read from the
/// record; otherwise every generated column is (re)computed, as on a write.
fn compute_generated(
    def: &TableDef,
    values: &mut [Value],
    rowid: Option<i64>,
    virtual_only: bool,
) -> Result<()> {
    if !def.columns.iter().any(|column| column.generated.is_some()) {
        return Ok(());
    }
    let order = def
        .generated_order()
        .map_err(|column| Error::Message(format!("generated column loop on \"{column}\"")))?;
    let columns: Vec<String> = def
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();
    let collations = column_collations(def)?;
    let affinities = column_affinities(def);
    let alias = def.columns.iter().position(|column| column.rowid_alias);
    let saved_alias = alias.and_then(|index| values.get(index).cloned());
    if let (Some(index), Some(rowid)) = (alias, rowid)
        && values[index].is_null()
    {
        values[index] = Value::Integer(rowid);
    }
    for index in order {
        if virtual_only && !def.is_virtual(index) {
            continue;
        }
        let Some(generated) = def.columns[index].generated.as_ref() else {
            continue;
        };
        let value = {
            let scope = [TableRow {
                name: "",
                columns: &columns,
                values,
                collations: &collations,
                affinities: &affinities,
                rowid,
                hidden: &[],
                merged: Vec::new(),
            }];
            eval::eval(&generated.expr, &RowContext::new(&scope))?
        };
        values[index] = value.apply_affinity(affinities[index]);
    }
    if let (Some(index), Some(value)) = (alias, saved_alias) {
        values[index] = value;
    }
    Ok(())
}

/// Enforces `STRICT` column datatypes on one row.
fn check_strict_types(table: &str, def: &TableDef, values: &[Value]) -> Result<()> {
    if !def.strict {
        return Ok(());
    }
    for (index, column) in def.columns.iter().enumerate() {
        let value = values.get(index).unwrap_or(&Value::Null);
        if value.is_null() {
            continue;
        }
        let Some(type_name) = column.type_name.as_deref() else {
            continue;
        };
        let declared = type_name.to_ascii_uppercase();
        let accepted = match declared.as_str() {
            "INT" | "INTEGER" => matches!(value, Value::Integer(_)),
            "REAL" => matches!(value, Value::Real(_)),
            "TEXT" => matches!(value, Value::Text(_)),
            "BLOB" => matches!(value, Value::Blob(_)),
            _ => true,
        };
        if !accepted {
            return Err(Error::Message(format!(
                "cannot store {} value in {} column {}.{}",
                storage_class(value),
                declared,
                table,
                column.name
            )));
        }
    }
    Ok(())
}

/// Storage class name used by `STRICT` table errors.
fn storage_class(value: &Value) -> &'static str {
    match value {
        Value::Null => "NULL",
        Value::Integer(_) => "INT",
        Value::Real(_) => "REAL",
        Value::Text(_) => "TEXT",
        Value::Blob(_) => "BLOB",
    }
}

/// Column values before an INSERT fills them: declared defaults or NULL.
fn default_values(def: &TableDef) -> Result<Vec<Value>> {
    let mut values = vec![Value::Null; def.columns.len()];
    for (index, expr) in &def.defaults {
        if let Some(slot) = values.get_mut(*index) {
            *slot = eval_constant(expr)?;
        }
    }
    Ok(values)
}

/// Enforces NOT NULL and CHECK constraints for one row.
#[allow(clippy::float_cmp)]
fn check_constraints(
    table: &str,
    def: &TableDef,
    values: &[Value],
    rowid: Option<i64>,
) -> Result<()> {
    for &index in &def.not_null {
        let column = &def.columns[index];
        if !column.rowid_alias && values.get(index).is_none_or(Value::is_null) {
            return Err(Error::Constraint(format!(
                "NOT NULL constraint failed: {table}.{}",
                column.name
            )));
        }
    }
    if def.checks.is_empty() {
        return Ok(());
    }

    let columns: Vec<String> = def
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();
    let affinities = column_affinities(def);
    let collations = column_collations(def)?;
    let scope = [TableRow {
        name: table,
        columns: &columns,
        values,
        collations: &collations,
        affinities: &affinities,
        rowid,
        hidden: &[],
        merged: Vec::new(),
    }];
    let context = RowContext::new(&scope);
    for check in &def.checks {
        let failed = match eval::eval(check, &context)? {
            Value::Integer(value) => value == 0,
            Value::Real(value) => value == 0.0,
            _ => false,
        };
        if failed {
            return Err(Error::Constraint("CHECK constraint failed".to_owned()));
        }
    }
    Ok(())
}

fn scan_table(pager: &mut Pager, info: &TableInfo, filter: Option<&Expr>) -> Result<Source> {
    let mut rows = Vec::new();

    if info.without_rowid {
        // A WITHOUT ROWID table is an index b-tree whose records hold the
        // primary key columns first, then the remaining columns.
        let mut cursor = IndexCursor::seek(pager, info.root, &[])?;
        while let Some(entry) = cursor.next_row() {
            let fields = record::parse(&entry?)?;
            let values = match info.def.as_ref() {
                Some(def) => decode_row(def, &fields, None)?,
                None => fields,
            };
            rows.push(SourceRow {
                values,
                rowids: vec![None],
            });
        }
        return Ok(Source {
            tables: vec![SourceTable::new(
                info.name.clone(),
                info.columns.clone(),
                info.collations.clone(),
                info.affinities.clone(),
            )],
            rows,
        });
    }

    let scanned = if let Some((start, end)) = filter.and_then(|filter| rowid_bounds(filter, info)) {
        table::scan_range(pager, info.root, start, end)?
    } else if let Some((index, probe)) = filter
        .and_then(|filter| equality_probe(filter, &info.columns, &info.collations, &info.indexes))
    {
        // The index stores values after column affinity, so the probe needs
        // the same conversion.
        let affinity = index
            .column_indices
            .first()
            .and_then(|&index| info.affinities.get(index))
            .copied()
            .unwrap_or_default();
        index_lookup(pager, index, &probe.apply_affinity(affinity), info.root)?
    } else {
        table::scan(pager, info.root)?
    };

    for (rowid, fields) in scanned {
        let values = match info.def.as_ref() {
            Some(def) => decode_row(def, &fields, Some(rowid))?,
            None => fields,
        };
        rows.push(SourceRow {
            values,
            rowids: vec![Some(rowid)],
        });
    }

    Ok(Source {
        tables: vec![SourceTable::new(
            info.name.clone(),
            info.columns.clone(),
            info.collations.clone(),
            info.affinities.clone(),
        )],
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
    outer: Option<&RowContext<'_>>,
) -> Result<Source> {
    let right_width = info.columns.len();
    let mut rows = Vec::new();

    for left_row in &left.rows {
        let scope = row_scope(&left.tables, left_row);
        let context = RowContext::nested(&scope, outer);
        let mut hooks = ExecutorHooks { pager: &mut *pager };
        let key = eval::eval_with(left_expr, &context, &mut hooks)?;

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

    left.tables.push(SourceTable::new(
        info.name.clone(),
        info.columns.clone(),
        info.collations.clone(),
        info.affinities.clone(),
    ));
    left.rows = rows;
    Ok(left)
}

/// Splits a WHERE clause into AND-ed conjuncts.
fn split_conjuncts(expr: &Expr) -> Vec<&Expr> {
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
fn only_references(expr: &Expr, table: &str) -> bool {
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
        Expr::Column { table: None, .. }
        | Expr::Row(_)
        | Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::Window { .. }
        | Expr::InSubquery { .. } => false,
    }
}

fn combine_conjuncts(conjuncts: &[&Expr]) -> Option<Expr> {
    let mut iter = conjuncts.iter();
    let first = (*iter.next()?).clone();
    Some(iter.fold(first, |left, right| Expr::Binary {
        left: Box::new(left),
        op: BinaryOp::And,
        right: Box::new((*right).clone()),
    }))
}

/// Expands CTEs and views in a query before it runs.
fn normalize_select(pager: &mut Pager, select: &mut Select) -> Result<()> {
    let mut resolver = CteResolver::default();
    resolver.resolve_select(select)?;
    resolve_views(pager, select)
}

fn normalize_compound(pager: &mut Pager, compound: &mut Compound) -> Result<()> {
    let mut resolver = CteResolver::default();
    let pushed = match compound.with.take() {
        Some(with) => {
            resolver.push(&with)?;
            true
        }
        None => false,
    };
    for part in &mut compound.parts {
        resolver.resolve_select(part)?;
    }
    for term in &mut compound.order_by {
        resolver.resolve_expr(&mut term.expr)?;
    }
    if let Some(limit) = &mut compound.limit {
        resolver.resolve_expr(limit)?;
    }
    if let Some(offset) = &mut compound.offset {
        resolver.resolve_expr(offset)?;
    }
    if pushed {
        resolver.pop();
    }
    for part in &mut compound.parts {
        resolve_views(pager, part)?;
    }
    Ok(())
}

/// One `WITH` scope during expansion.
struct CteScope {
    defs: Vec<CteDef>,
}

struct CteDef {
    name: String,
    columns: Vec<String>,
    body: Option<Query>,
    expanded: Option<TableSource>,
    expanding: bool,
}

/// Expands common table expressions, respecting scoping and shadowing.
#[derive(Default)]
struct CteResolver {
    scopes: Vec<CteScope>,
}

impl CteResolver {
    fn push(&mut self, with: &With) -> Result<()> {
        let mut defs: Vec<CteDef> = Vec::with_capacity(with.ctes.len());
        for cte in &with.ctes {
            if defs
                .iter()
                .any(|def| def.name.eq_ignore_ascii_case(&cte.name))
            {
                return Err(Error::Message(format!(
                    "duplicate WITH table name: {}",
                    cte.name
                )));
            }
            defs.push(CteDef {
                name: cte.name.clone(),
                columns: cte.columns.clone(),
                body: Some((*cte.body).clone()),
                expanded: None,
                expanding: false,
            });
        }
        self.scopes.push(CteScope { defs });
        Ok(())
    }

    fn pop(&mut self) {
        self.scopes.pop();
    }

    fn resolve_select(&mut self, select: &mut Select) -> Result<()> {
        let pushed = match select.with.take() {
            Some(with) => {
                self.push(&with)?;
                true
            }
            None => false,
        };
        self.resolve_from(&mut select.from)?;
        for item in &mut select.items {
            if let SelectItem::Expr { expr, .. } = item {
                self.resolve_expr(expr)?;
            }
        }
        if let Some(filter) = &mut select.filter {
            self.resolve_expr(filter)?;
        }
        for group in &mut select.group_by {
            self.resolve_expr(group)?;
        }
        if let Some(having) = &mut select.having {
            self.resolve_expr(having)?;
        }
        for def in &mut select.window_defs {
            self.resolve_window_spec(&mut def.spec)?;
        }
        for term in &mut select.order_by {
            self.resolve_expr(&mut term.expr)?;
        }
        if let Some(limit) = &mut select.limit {
            self.resolve_expr(limit)?;
        }
        if let Some(offset) = &mut select.offset {
            self.resolve_expr(offset)?;
        }
        if pushed {
            self.pop();
        }
        Ok(())
    }

    fn resolve_from(&mut self, from: &mut [TableRef]) -> Result<()> {
        for table_ref in from {
            if let Some(on) = &mut table_ref.on {
                self.resolve_expr(on)?;
            }
            match &mut table_ref.source {
                TableSource::Table(name) => {
                    if let Some((scope, index)) = self.lookup(name) {
                        let expanded = self.expand(scope, index)?;
                        let def = &self.scopes[scope].defs[index];
                        table_ref.column_aliases = def.columns.clone();
                        if table_ref.alias.is_none() {
                            table_ref.alias = Some(def.name.clone());
                        }
                        table_ref.source = expanded;
                    }
                }
                TableSource::Subquery(query) => self.resolve_query(query)?,
                TableSource::RecursiveCte(cte) => {
                    self.resolve_query(&mut cte.initial)?;
                    self.resolve_query(&mut cte.term)?;
                    for term in &mut cte.order_by {
                        self.resolve_expr(&mut term.expr)?;
                    }
                    if let Some(limit) = &mut cte.limit {
                        self.resolve_expr(limit)?;
                    }
                    if let Some(offset) = &mut cte.offset {
                        self.resolve_expr(offset)?;
                    }
                }
                TableSource::CteRef(_) => {}
            }
        }
        Ok(())
    }

    fn resolve_query(&mut self, query: &mut Query) -> Result<()> {
        match query {
            Query::Select(select) => self.resolve_select(select),
            Query::Compound(compound) => {
                let pushed = match compound.with.take() {
                    Some(with) => {
                        self.push(&with)?;
                        true
                    }
                    None => false,
                };
                for part in &mut compound.parts {
                    self.resolve_select(part)?;
                }
                for term in &mut compound.order_by {
                    self.resolve_expr(&mut term.expr)?;
                }
                if let Some(limit) = &mut compound.limit {
                    self.resolve_expr(limit)?;
                }
                if let Some(offset) = &mut compound.offset {
                    self.resolve_expr(offset)?;
                }
                if pushed {
                    self.pop();
                }
                Ok(())
            }
        }
    }

    fn lookup(&self, name: &str) -> Option<(usize, usize)> {
        for (scope_index, scope) in self.scopes.iter().enumerate().rev() {
            if let Some(index) = scope
                .defs
                .iter()
                .position(|def| def.name.eq_ignore_ascii_case(name))
            {
                return Some((scope_index, index));
            }
        }
        None
    }

    fn expand(&mut self, scope: usize, index: usize) -> Result<TableSource> {
        {
            let def = &mut self.scopes[scope].defs[index];
            if def.expanding {
                // SQLite accepts recursive CTEs with or without the
                // RECURSIVE keyword; the body decides whether it is valid.
                return Ok(TableSource::CteRef(def.name.clone()));
            }
            if let Some(expanded) = &def.expanded {
                return Ok(expanded.clone());
            }
            def.expanding = true;
        }

        // The body only sees its own scope and the outer ones.
        let inner = self.scopes.split_off(scope + 1);
        let mut body = self.scopes[scope].defs[index]
            .body
            .take()
            .ok_or_else(|| Error::Message("CTE body is missing".to_owned()))?;
        let result = self.resolve_query(&mut body);
        self.scopes.extend(inner);

        let def = &mut self.scopes[scope].defs[index];
        def.expanding = false;
        match result {
            Ok(()) => {
                let name = def.name.clone();
                let columns = def.columns.clone();
                match build_cte_expansion(&name, &columns, &body) {
                    Ok(expanded) => {
                        let def = &mut self.scopes[scope].defs[index];
                        def.expanded = Some(expanded.clone());
                        Ok(expanded)
                    }
                    Err(err) => {
                        let def = &mut self.scopes[scope].defs[index];
                        def.body = Some(body);
                        Err(err)
                    }
                }
            }
            Err(err) => {
                def.body = Some(body);
                Err(err)
            }
        }
    }

    fn resolve_expr(&mut self, expr: &mut Expr) -> Result<()> {
        match expr {
            Expr::Subquery(query) => self.resolve_query(query)?,
            Expr::Exists { subquery, .. } => self.resolve_query(subquery)?,
            Expr::InSubquery { expr, subquery, .. } => {
                self.resolve_expr(expr)?;
                self.resolve_query(subquery)?;
            }
            Expr::Row(items) => {
                for item in items {
                    self.resolve_expr(item)?;
                }
            }
            Expr::Unary { expr, .. }
            | Expr::Parenthesized(expr)
            | Expr::Collate { expr, .. }
            | Expr::Cast { expr, .. } => self.resolve_expr(expr)?,
            Expr::Binary { left, right, .. } => {
                self.resolve_expr(left)?;
                self.resolve_expr(right)?;
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                self.resolve_expr(expr)?;
                self.resolve_expr(low)?;
                self.resolve_expr(high)?;
            }
            Expr::InList { expr, list, .. } => {
                self.resolve_expr(expr)?;
                for item in list {
                    self.resolve_expr(item)?;
                }
            }
            Expr::Function { args, .. } => {
                for arg in args {
                    self.resolve_expr(arg)?;
                }
            }
            Expr::Case {
                base,
                whens,
                else_expr,
            } => {
                if let Some(base) = base {
                    self.resolve_expr(base)?;
                }
                for (when, then) in whens {
                    self.resolve_expr(when)?;
                    self.resolve_expr(then)?;
                }
                if let Some(else_expr) = else_expr {
                    self.resolve_expr(else_expr)?;
                }
            }
            Expr::Like {
                expr,
                pattern,
                escape,
            } => {
                self.resolve_expr(expr)?;
                self.resolve_expr(pattern)?;
                if let Some(escape) = escape {
                    self.resolve_expr(escape)?;
                }
            }
            Expr::Raise { message, .. } => {
                if let Some(message) = message {
                    self.resolve_expr(message)?;
                }
            }
            Expr::Window {
                function,
                filter,
                window,
            } => {
                self.resolve_expr(function)?;
                if let Some(filter) = filter {
                    self.resolve_expr(filter)?;
                }
                self.resolve_window_spec(window)?;
            }
            Expr::Literal(_)
            | Expr::TriggerValue { .. }
            | Expr::Parameter(_)
            | Expr::Column { .. } => {}
        }
        Ok(())
    }

    fn resolve_window_spec(&mut self, window: &mut WindowSpec) -> Result<()> {
        for expr in &mut window.partition_by {
            self.resolve_expr(expr)?;
        }
        for term in &mut window.order_by {
            self.resolve_expr(&mut term.expr)?;
        }
        if let Some(frame) = &mut window.frame {
            for bound in [&mut frame.start, &mut frame.end] {
                match bound {
                    FrameBound::Preceding(expr) | FrameBound::Following(expr) => {
                        self.resolve_expr(expr)?;
                    }
                    FrameBound::UnboundedPreceding
                    | FrameBound::CurrentRow
                    | FrameBound::UnboundedFollowing => {}
                }
            }
        }
        Ok(())
    }
}

/// How many times a recursive table is referenced from one query.
#[derive(Debug, Default, Clone, Copy)]
struct RefCount {
    /// References in a FROM clause of the query itself.
    direct: usize,
    /// References inside subqueries, CTE bodies or expressions.
    nested: usize,
}

impl RefCount {
    fn total(self) -> usize {
        self.direct + self.nested
    }

    fn add(&mut self, other: Self) {
        self.direct += other.direct;
        self.nested += other.nested;
    }
}

fn cte_refs_query(query: &Query, name: &str) -> RefCount {
    match query {
        Query::Select(select) => cte_refs_select(select, name),
        Query::Compound(compound) => {
            let mut count = RefCount::default();
            if let Some(with) = &compound.with {
                for cte in &with.ctes {
                    let refs = cte_refs_query(&cte.body, name);
                    count.nested += refs.total();
                }
            }
            for part in &compound.parts {
                count.add(cte_refs_select(part, name));
            }
            for term in &compound.order_by {
                count.nested += cte_refs_expr(&term.expr, name);
            }
            for expr in [&compound.limit, &compound.offset].into_iter().flatten() {
                count.nested += cte_refs_expr(expr, name);
            }
            count
        }
    }
}

fn cte_refs_select(select: &Select, name: &str) -> RefCount {
    let mut count = RefCount::default();
    if let Some(with) = &select.with {
        for cte in &with.ctes {
            let refs = cte_refs_query(&cte.body, name);
            count.nested += refs.total();
        }
    }
    for table in &select.from {
        match &table.source {
            TableSource::CteRef(cte) if cte.eq_ignore_ascii_case(name) => count.direct += 1,
            TableSource::CteRef(_) | TableSource::Table(_) => {}
            TableSource::Subquery(query) => {
                let refs = cte_refs_query(query, name);
                count.nested += refs.total();
            }
            TableSource::RecursiveCte(cte) => {
                let refs = cte_refs_query(&cte.initial, name);
                count.nested += refs.total();
                let refs = cte_refs_query(&cte.term, name);
                count.nested += refs.total();
            }
        }
        if let Some(on) = &table.on {
            count.nested += cte_refs_expr(on, name);
        }
    }
    for item in &select.items {
        if let SelectItem::Expr { expr, .. } = item {
            count.nested += cte_refs_expr(expr, name);
        }
    }
    for expr in select
        .filter
        .iter()
        .chain(&select.group_by)
        .chain(select.having.iter())
    {
        count.nested += cte_refs_expr(expr, name);
    }
    for def in &select.window_defs {
        count.nested += cte_refs_window(&def.spec, name);
    }
    for term in &select.order_by {
        count.nested += cte_refs_expr(&term.expr, name);
    }
    for expr in [&select.limit, &select.offset].into_iter().flatten() {
        count.nested += cte_refs_expr(expr, name);
    }
    count
}

fn cte_refs_window(window: &WindowSpec, name: &str) -> usize {
    let mut count: usize = window
        .partition_by
        .iter()
        .map(|expr| cte_refs_expr(expr, name))
        .sum();
    for term in &window.order_by {
        count += cte_refs_expr(&term.expr, name);
    }
    if let Some(frame) = &window.frame {
        for bound in [&frame.start, &frame.end] {
            if let FrameBound::Preceding(expr) | FrameBound::Following(expr) = bound {
                count += cte_refs_expr(expr, name);
            }
        }
    }
    count
}

fn cte_refs_expr(expr: &Expr, name: &str) -> usize {
    let recurse = |expr: &Expr| cte_refs_expr(expr, name);
    match expr {
        Expr::Subquery(query)
        | Expr::Exists {
            subquery: query, ..
        } => cte_refs_query(query, name).total(),
        Expr::InSubquery { expr, subquery, .. } => {
            recurse(expr) + cte_refs_query(subquery, name).total()
        }
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => recurse(expr),
        Expr::Binary { left, right, .. } => recurse(left) + recurse(right),
        Expr::Between {
            expr, low, high, ..
        } => recurse(expr) + recurse(low) + recurse(high),
        Expr::InList { expr, list, .. } => recurse(expr) + list.iter().map(recurse).sum::<usize>(),
        Expr::Row(items) => items.iter().map(recurse).sum(),
        Expr::Function { args, .. } => args.iter().map(recurse).sum(),
        Expr::Like {
            expr,
            pattern,
            escape,
        } => recurse(expr) + recurse(pattern) + escape.as_deref().map_or(0, recurse),
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            base.as_deref().map_or(0, recurse)
                + whens
                    .iter()
                    .map(|(when, then)| recurse(when) + recurse(then))
                    .sum::<usize>()
                + else_expr.as_deref().map_or(0, recurse)
        }
        Expr::Raise { message, .. } => message.as_deref().map_or(0, recurse),
        Expr::Window {
            function,
            filter,
            window,
        } => {
            recurse(function) + filter.as_deref().map_or(0, recurse) + cte_refs_window(window, name)
        }
        Expr::Literal(_) | Expr::TriggerValue { .. } | Expr::Parameter(_) | Expr::Column { .. } => {
            0
        }
    }
}

fn circular_reference(name: &str) -> Error {
    Error::Message(format!("circular reference: {name}"))
}

fn multiple_references(name: &str) -> Error {
    Error::Message(format!("multiple references to recursive table: {name}"))
}

fn multiple_recursive_references(name: &str) -> Error {
    Error::Message(format!("multiple recursive references: {name}"))
}

/// Turns a resolved CTE body into the FROM source that materializes it: a
/// plain derived table, or a recursive CTE when the body refers to itself.
fn build_cte_expansion(name: &str, columns: &[String], body: &Query) -> Result<TableSource> {
    let refs = cte_refs_query(body, name);
    if refs.total() == 0 {
        return Ok(TableSource::Subquery(Box::new(body.clone())));
    }
    let Query::Compound(compound) = body else {
        return Err(circular_reference(name));
    };
    let parts = &compound.parts;
    let ops = &compound.ops;
    let n = parts.len();
    if n < 2 {
        return Err(circular_reference(name));
    }
    let suffix_op = ops[n - 2];
    if !matches!(suffix_op, CompoundOp::Union | CompoundOp::UnionAll) {
        return Err(circular_reference(name));
    }
    let last = cte_refs_select(&parts[n - 1], name);
    if last.direct == 0 {
        return Err(circular_reference(name));
    }
    // The recursive part is the maximal suffix where every arm reads the
    // recursive table directly and the arm's own operator (the one joining it
    // to the arm on its left) is the rightmost arm's operator.
    let mut start = n - 1;
    while start > 0 {
        let candidate = start - 1;
        if candidate == 0 || ops[candidate - 1] != suffix_op {
            break;
        }
        if cte_refs_select(&parts[candidate], name).direct == 0 {
            break;
        }
        start = candidate;
    }
    if start == 0 {
        return Err(circular_reference(name));
    }
    for part in &parts[..start] {
        if cte_refs_select(part, name).total() > 0 {
            return Err(circular_reference(name));
        }
    }
    for part in &parts[start..] {
        let refs = cte_refs_select(part, name);
        if refs.direct > 1 {
            return Err(multiple_references(name));
        }
        if refs.nested > 0 {
            return Err(multiple_recursive_references(name));
        }
        validate_recursive_arm(part)?;
    }
    let make_query = |arms: &[Select], ops: &[CompoundOp]| -> Query {
        if arms.len() == 1 {
            Query::Select(arms[0].clone())
        } else {
            Query::Compound(Compound {
                with: None,
                parts: arms.to_vec(),
                ops: ops.to_vec(),
                order_by: Vec::new(),
                limit: None,
                offset: None,
            })
        }
    };
    let initial = make_query(&parts[..start], &ops[..start - 1]);
    let term = make_query(&parts[start..], &ops[start..n - 1]);
    Ok(TableSource::RecursiveCte(Box::new(RecursiveCte {
        name: name.to_owned(),
        columns: columns.to_vec(),
        initial: Box::new(initial),
        term: Box::new(term),
        union_all: suffix_op == CompoundOp::UnionAll,
        order_by: compound.order_by.clone(),
        limit: compound.limit.clone(),
        offset: compound.offset.clone(),
    })))
}

fn validate_recursive_arm(part: &Select) -> Result<()> {
    if !part.group_by.is_empty() || is_aggregate_query(part, &[]) {
        return Err(Error::Message(
            "recursive aggregate queries not supported".to_owned(),
        ));
    }
    let has_window = !part.window_defs.is_empty()
        || part
            .items
            .iter()
            .any(|item| matches!(item, SelectItem::Expr { expr, .. } if contains_window(expr)))
        || part.order_by.iter().any(|term| contains_window(&term.expr))
        || part.filter.as_ref().is_some_and(contains_window)
        || part.group_by.iter().any(contains_window)
        || part.having.as_ref().is_some_and(contains_window);
    if has_window {
        return Err(Error::Message(
            "cannot use window functions in recursive queries".to_owned(),
        ));
    }
    Ok(())
}

fn resolve_views_query(pager: &mut Pager, query: &mut Query) -> Result<()> {
    match query {
        Query::Select(select) => resolve_views(pager, select),
        Query::Compound(compound) => {
            for part in &mut compound.parts {
                resolve_views(pager, part)?;
            }
            Ok(())
        }
    }
}

/// Replaces views in the FROM clause with their definitions.
fn resolve_views(pager: &mut Pager, select: &mut Select) -> Result<()> {
    // One schema read per invocation, shared by every FROM item.
    let entries = schema::load(pager)?;
    for table_ref in &mut select.from {
        match &mut table_ref.source {
            TableSource::Subquery(inner) => {
                // Resolve views inside a derived table while the enclosing
                // view is still on the stack, so cycles through subqueries are
                // caught instead of recursing forever at execution time.
                resolve_views_query(pager, inner)?;
                continue;
            }
            TableSource::RecursiveCte(cte) => {
                resolve_views_query(pager, &mut cte.initial)?;
                resolve_views_query(pager, &mut cte.term)?;
                continue;
            }
            TableSource::Table(_) | TableSource::CteRef(_) => {}
        }
        if table_ref.schema.is_some() {
            // A qualified name is resolved against that database directly;
            // view expansion is only wired for main in this phase.
            continue;
        }
        let TableSource::Table(name) = &table_ref.source else {
            continue;
        };
        let name = name.clone();
        let Some(entry) = entries
            .iter()
            .find(|entry| entry.kind == "view" && entry.name.eq_ignore_ascii_case(&name))
        else {
            continue;
        };
        if pager.view_active(&entry.name) {
            return Err(Error::Message(format!(
                "view {} is circularly defined",
                entry.name
            )));
        }
        let Some(sql) = entry.sql.as_deref() else {
            continue;
        };
        let view = parser::parse_view_def(sql)?;

        let mut body = *view.select;
        pager.push_view(entry.name.clone());
        let result = normalize_select(pager, &mut body);
        pager.pop_view();
        result?;

        if table_ref.alias.is_none() {
            table_ref.alias = Some(view.name.clone());
        }
        table_ref.column_aliases = view.columns;
        table_ref.source = TableSource::Subquery(Box::new(Query::Select(body)));
    }
    Ok(())
}

/// Loads one FROM item, named table or derived subquery.
fn load_source(
    pager: &mut Pager,
    table_ref: &TableRef,
    filter: Option<&Expr>,
    outer: Option<&RowContext<'_>>,
    row_cap: Option<usize>,
) -> Result<Source> {
    match &table_ref.source {
        TableSource::Table(_) => {
            let name = table_ref.table_name().unwrap_or_default();
            let target = resolve_table_database(pager, table_ref.schema.as_deref(), name)?;
            with_database(pager, target, |sub| load_table(sub, table_ref, filter))
        }
        // The outer query applies WHERE after the FROM clause; pushing it
        // into the subquery could change LIMIT semantics.
        TableSource::Subquery(query) => load_derived(
            pager,
            query,
            table_ref.alias.as_deref(),
            &table_ref.column_aliases,
            outer,
        ),
        TableSource::RecursiveCte(cte) => {
            materialize_recursive(pager, cte, table_ref.alias.as_deref(), outer, row_cap)
        }
        TableSource::CteRef(name) => load_cte_ref(name, table_ref.alias.as_deref()),
    }
}

/// The current one-row binding of a recursive table as a FROM source.
fn load_cte_ref(name: &str, alias: Option<&str>) -> Result<Source> {
    RECURSIVE_BINDINGS.with(|bindings| {
        let bindings = bindings.borrow();
        let Some(binding) = bindings
            .iter()
            .rev()
            .find(|binding| binding.name.eq_ignore_ascii_case(name))
        else {
            return Err(Error::Message(format!("no such table: {name}")));
        };
        Ok(Source {
            tables: vec![SourceTable::new(
                alias.unwrap_or(&binding.name).to_owned(),
                binding.columns.clone(),
                binding.collations.clone(),
                binding.affinities.clone(),
            )],
            rows: vec![SourceRow {
                values: binding.values.clone(),
                rowids: vec![None],
            }],
        })
    })
}

/// A key that compares rows the way SQLite's UNION deduplication does: NULLs
/// are equal to each other, numeric values compare by value, and text uses
/// each column's collation.
#[derive(Clone)]
struct RowKey {
    values: Vec<Value>,
    collations: Vec<Collation>,
}

impl RowKey {
    fn new(values: Vec<Value>, collations: &[Collation]) -> Self {
        Self {
            values,
            collations: collations.to_vec(),
        }
    }
}

impl PartialEq for RowKey {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for RowKey {}

impl PartialOrd for RowKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for RowKey {
    fn cmp(&self, other: &Self) -> Ordering {
        for (index, (left, right)) in self.values.iter().zip(&other.values).enumerate() {
            let collation = self.collations.get(index).copied().unwrap_or_default();
            let ordering = left.sort_cmp_with(right, collation);
            if ordering != Ordering::Equal {
                return ordering;
            }
        }
        self.values.len().cmp(&other.values.len())
    }
}

/// One queued row of a recursive CTE, ordered by the CTE's ORDER BY terms.
struct QueueEntry {
    keys: Vec<(Value, Collation, bool)>,
    sequence: u64,
    row: Vec<Value>,
}

fn compare_queue_keys(
    left: &[(Value, Collation, bool)],
    right: &[(Value, Collation, bool)],
) -> Ordering {
    for ((left, left_collation, descending), (right, _, _)) in left.iter().zip(right) {
        let ordering = left.sort_cmp_with(right, *left_collation);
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

impl Ord for QueueEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        match compare_queue_keys(&self.keys, &other.keys) {
            // A max-heap pops the greatest, so reverse the sort order; ties
            // pop the earliest row first, making the queue stable.
            Ordering::Equal => other.sequence.cmp(&self.sequence),
            ordering => ordering.reverse(),
        }
    }
}

impl PartialOrd for QueueEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for QueueEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for QueueEntry {}

/// The queue of rows a recursive CTE still has to expand: FIFO, or a stable
/// priority queue when the CTE has an ORDER BY.
struct RecQueue {
    fifo: VecDeque<Vec<Value>>,
    ordered: Option<BinaryHeap<QueueEntry>>,
    order_terms: Vec<(usize, bool, Collation)>,
    sequence: u64,
}

impl RecQueue {
    fn new(order_terms: Vec<(usize, bool, Collation)>) -> Self {
        let ordered = (!order_terms.is_empty()).then(BinaryHeap::new);
        Self {
            fifo: VecDeque::new(),
            ordered,
            order_terms,
            sequence: 0,
        }
    }

    fn push(&mut self, row: Vec<Value>) {
        if let Some(heap) = &mut self.ordered {
            let keys = self
                .order_terms
                .iter()
                .map(|(index, descending, collation)| {
                    (
                        row.get(*index).cloned().unwrap_or(Value::Null),
                        *collation,
                        *descending,
                    )
                })
                .collect();
            heap.push(QueueEntry {
                keys,
                sequence: self.sequence,
                row,
            });
            self.sequence += 1;
        } else {
            self.fifo.push_back(row);
        }
    }

    fn pop(&mut self) -> Option<Vec<Value>> {
        match &mut self.ordered {
            Some(heap) => heap.pop().map(|entry| entry.row),
            None => self.fifo.pop_front(),
        }
    }
}

/// Materializes a recursive CTE following SQLite's queue algorithm: the setup
/// arms seed the queue, then one row at a time is bound to the recursive table
/// and the recursive arms are appended.
#[allow(clippy::too_many_lines)]
fn materialize_recursive(
    pager: &mut Pager,
    cte: &RecursiveCte,
    alias: Option<&str>,
    outer: Option<&RowContext<'_>>,
    row_cap: Option<usize>,
) -> Result<Source> {
    let (initial, metas) = run_cte_initial(pager, &cte.initial, outer)?;
    let body_columns = initial.columns;
    let mut columns = body_columns.clone();
    if !cte.columns.is_empty() {
        if cte.columns.len() != columns.len() {
            return Err(Error::Message(format!(
                "table {} has {} values for {} columns",
                cte.name,
                columns.len(),
                cte.columns.len()
            )));
        }
        columns.clone_from(&cte.columns);
    }
    let width = columns.len();
    let collations: Vec<Collation> = (0..width)
        .map(|index| {
            metas
                .get(index)
                .and_then(|meta| meta.collation)
                .unwrap_or_default()
        })
        .collect();
    let affinities: Vec<Affinity> = (0..width)
        .map(|index| {
            metas
                .get(index)
                .and_then(|meta| meta.affinity)
                .unwrap_or(Affinity::Blob)
        })
        .collect();

    let mut order_terms = Vec::new();
    for (position, term) in cte.order_by.iter().enumerate() {
        let index = order_column_index(&term.expr, &body_columns).map_err(|_| {
            Error::Message(format!(
                "{} ORDER BY term does not match any column in the result set",
                ordinal_name(position + 1)
            ))
        })?;
        order_terms.push((
            index,
            term.descending,
            collations.get(index).copied().unwrap_or_default(),
        ));
    }

    let limit = match &cte.limit {
        Some(expr) => limit_value(&eval_constant_query(pager, expr)?)?,
        None => None,
    };
    let mut offset = match &cte.offset {
        Some(expr) => offset_value(&eval_constant_query(pager, expr)?)?,
        None => 0,
    };

    let mut queue = RecQueue::new(order_terms);
    let mut seen = if cte.union_all {
        None
    } else {
        Some(BTreeSet::new())
    };
    let mut output: Vec<Vec<Value>> = Vec::new();

    for row in initial.rows {
        if let Some(seen) = &mut seen
            && !seen.insert(RowKey::new(row.clone(), &collations))
        {
            continue;
        }
        queue.push(row);
    }

    while let Some(row) = queue.pop() {
        // OFFSET rows are expanded but never output.
        if offset > 0 {
            offset -= 1;
            expand_recursive_row(
                pager,
                cte,
                &columns,
                &collations,
                &affinities,
                &row,
                outer,
                &mut queue,
                &mut seen,
            )?;
            continue;
        }
        if limit.is_some_and(|limit| output.len() >= limit)
            || row_cap.is_some_and(|cap| output.len() >= cap)
        {
            break;
        }
        output.push(row.clone());
        // The row that reaches LIMIT is not expanded.
        if limit.is_some_and(|limit| output.len() >= limit)
            || row_cap.is_some_and(|cap| output.len() >= cap)
        {
            break;
        }
        expand_recursive_row(
            pager,
            cte,
            &columns,
            &collations,
            &affinities,
            &row,
            outer,
            &mut queue,
            &mut seen,
        )?;
    }

    let rows = output
        .into_iter()
        .map(|values| SourceRow {
            values,
            rowids: vec![None],
        })
        .collect();
    Ok(Source {
        tables: vec![SourceTable::new(
            alias.unwrap_or(&cte.name).to_owned(),
            columns,
            collations,
            affinities,
        )],
        rows,
    })
}

/// Runs one row through the recursive arms, appending their output to the
/// queue.
#[allow(clippy::too_many_arguments)]
fn expand_recursive_row(
    pager: &mut Pager,
    cte: &RecursiveCte,
    columns: &[String],
    collations: &[Collation],
    affinities: &[Affinity],
    row: &[Value],
    outer: Option<&RowContext<'_>>,
    queue: &mut RecQueue,
    seen: &mut Option<BTreeSet<RowKey>>,
) -> Result<()> {
    let guard = push_binding(RecursiveBinding {
        name: cte.name.clone(),
        columns: columns.to_vec(),
        collations: collations.to_vec(),
        affinities: affinities.to_vec(),
        values: row.to_vec(),
    });
    let term = match cte.term.as_ref() {
        Query::Select(select) => execute_select_scalar(pager, select, outer).map(|out| out.result),
        Query::Compound(compound) => execute_compound_with_outer(pager, compound, outer),
    };
    drop(guard);
    let term = term?;
    let op_name = if cte.union_all { "UNION ALL" } else { "UNION" };
    for new_row in term.rows {
        if new_row.len() != columns.len() {
            return Err(Error::Message(format!(
                "SELECTs to the left and right of {op_name} do not have the same number of result columns"
            )));
        }
        if let Some(seen) = seen
            && !seen.insert(RowKey::new(new_row.clone(), collations))
        {
            continue;
        }
        queue.push(new_row);
    }
    Ok(())
}

/// Runs the setup arms and returns their rows plus the output column metadata
/// of the leftmost setup arm.
fn run_cte_initial(
    pager: &mut Pager,
    query: &Query,
    outer: Option<&RowContext<'_>>,
) -> Result<(QueryResult, Vec<ColumnMeta>)> {
    match query {
        Query::Select(select) => {
            let output = execute_select_scalar(pager, select, outer)?;
            Ok((output.result, output.columns))
        }
        Query::Compound(compound) => {
            let result = execute_compound_with_outer(pager, compound, outer)?;
            let metas = match compound.parts.first() {
                Some(part) => execute_select_scalar(pager, part, outer)?.columns,
                None => Vec::new(),
            };
            Ok((result, metas))
        }
    }
}

fn ordinal_name(position: usize) -> String {
    let suffix = match position % 10 {
        1 if position % 100 != 11 => "st",
        2 if position % 100 != 12 => "nd",
        3 if position % 100 != 13 => "rd",
        _ => "th",
    };
    format!("{position}{suffix}")
}

/// Materializes a derived table: the subquery's result as one source table
/// without rowids.
fn load_derived(
    pager: &mut Pager,
    query: &Query,
    alias: Option<&str>,
    column_aliases: &[String],
    outer: Option<&RowContext<'_>>,
) -> Result<Source> {
    let result = match query {
        Query::Select(select) => execute_select_with_outer(pager, select, outer)?,
        Query::Compound(compound) => execute_compound_with_outer(pager, compound, outer)?,
    };
    let mut columns = result.columns;
    if !column_aliases.is_empty() {
        if column_aliases.len() != columns.len() {
            return Err(Error::Message(format!(
                "table {} has {} values for {} columns",
                alias.unwrap_or(""),
                columns.len(),
                column_aliases.len()
            )));
        }
        columns = column_aliases.to_vec();
    }
    let width = columns.len();
    let rows = result
        .rows
        .into_iter()
        .map(|values| SourceRow {
            values,
            rowids: vec![None],
        })
        .collect();
    Ok(Source {
        tables: vec![SourceTable::new(
            // An unaliased derived table cannot be qualified.
            alias.unwrap_or("").to_owned(),
            columns,
            vec![Collation::Binary; width],
            vec![Affinity::Blob; width],
        )],
        rows,
    })
}

/// Loads the FROM clause, joining tables left to right.
fn load_from(
    pager: &mut Pager,
    from: &[TableRef],
    filter: Option<&Expr>,
    outer: Option<&RowContext<'_>>,
    row_cap: Option<usize>,
) -> Result<Source> {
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
        return load_source(pager, &from[0], filter, outer, row_cap);
    }

    // Push WHERE conjuncts that only touch the first table into its scan.
    // RIGHT and FULL joins can keep first-table rows that the WHERE clause
    // later rejects, so the pushdown would change which rows are NULL-extended.
    let has_right_or_full = from
        .iter()
        .skip(1)
        .any(|table| matches!(table.join, JoinKind::Right | JoinKind::Full));
    let first_filter = if !has_right_or_full && from[0].table_name().is_some() {
        let first_name = from[0].display_name();
        let pushed: Vec<&Expr> = filter
            .map(split_conjuncts)
            .unwrap_or_default()
            .into_iter()
            .filter(|conjunct| only_references(conjunct, first_name))
            .collect();
        combine_conjuncts(&pushed)
    } else {
        None
    };

    let mut source = Source {
        tables: Vec::new(),
        rows: vec![SourceRow {
            values: Vec::new(),
            rowids: Vec::new(),
        }],
    };
    for table_ref in from {
        if source.tables.is_empty() {
            source = load_source(pager, table_ref, first_filter.as_ref(), outer, None)?;
            continue;
        }
        if table_ref.table_name().is_some() {
            let name = table_ref.table_name().unwrap_or_default();
            let target = resolve_table_database(pager, table_ref.schema.as_deref(), name)?;
            let info = with_database(pager, target, |sub| table_info(sub, table_ref))?;
            let probe_safe = target.is_main()
                && matches!(
                    table_ref.join,
                    JoinKind::Plain | JoinKind::Inner | JoinKind::Left | JoinKind::Cross
                );
            let left_width = column_count(&source.tables);
            let right_meta = SourceTable::new(
                info.name.clone(),
                info.columns.clone(),
                info.collations.clone(),
                info.affinities.clone(),
            );
            let pairs = using_pairs(table_ref, &source.tables, &right_meta, left_width)?;
            let probe = if probe_safe {
                probe_for_join(table_ref, &info, &source.tables, &pairs, left_width)
            } else {
                None
            };
            if let Some((left_expr, column_index)) = probe
                && let Some(lookup) = lookup_kind(&info, column_index)
                && match &lookup {
                    Lookup::Rowid => true,
                    Lookup::Index(index) => {
                        index.key_info.field(0).collation
                            == join_probe_collation(&left_expr, column_index, &info, &source.tables)
                    }
                }
            {
                source = join_with_lookup(
                    pager,
                    source,
                    &info,
                    &lookup,
                    &left_expr,
                    table_ref.join == JoinKind::Left,
                    outer,
                )?;
                apply_merges(&mut source.tables, &pairs, table_ref.join);
                continue;
            }
            let right = with_database(pager, target, |sub| scan_table(sub, &info, None))?;
            source = join(source, right, table_ref, outer, pager)?;
        } else {
            let right = load_source(pager, table_ref, None, outer, None)?;
            source = join(source, right, table_ref, outer, pager)?;
        }
    }
    Ok(source)
}

/// One `USING`/`NATURAL` column pair: global left index, global right index
/// and the collation used to compare them.
struct UsingPair {
    left: usize,
    right: usize,
    collation: Collation,
}

/// The (table, local column) holding a global column index.
fn locate_column(tables: &[SourceTable], mut global: usize) -> (usize, usize) {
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
fn visible_value(tables: &[SourceTable], values: &[Value], global: usize) -> Value {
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
fn visible_column(tables: &[SourceTable], name: &str) -> Option<usize> {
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

/// Builds the `USING` column pairs for a join, verifying both sides.
fn using_pairs(
    table_ref: &TableRef,
    left_tables: &[SourceTable],
    right_table: &SourceTable,
    right_offset: usize,
) -> Result<Vec<UsingPair>> {
    let mut pairs = Vec::new();
    let mut push = |left: usize, right: usize| {
        let (table, column) = locate_column(left_tables, left);
        let collation = left_tables[table]
            .collations
            .get(column)
            .copied()
            .unwrap_or_default();
        pairs.push(UsingPair {
            left,
            right: right_offset + right,
            collation,
        });
    };

    match (&table_ref.constraint, table_ref.natural) {
        (_, true) => {
            let mut used_right = vec![false; right_table.columns.len()];
            let mut offset = 0;
            for table in left_tables {
                for (index, column) in table.columns.iter().enumerate() {
                    if !table.is_visible(index) {
                        continue;
                    }
                    if let Some(right) =
                        right_table
                            .columns
                            .iter()
                            .enumerate()
                            .position(|(right, other)| {
                                !used_right[right] && other.eq_ignore_ascii_case(column)
                            })
                    {
                        used_right[right] = true;
                        push(offset + index, right);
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
                let right = right_table
                    .columns
                    .iter()
                    .position(|column| column.eq_ignore_ascii_case(name))
                    .ok_or_else(|| {
                        Error::Message(format!(
                            "cannot join using column {name} - column not present in both tables"
                        ))
                    })?;
                push(left, right);
            }
        }
        (JoinConstraint::None | JoinConstraint::On(_), false) => {}
    }
    Ok(pairs)
}

/// Updates the merged/hidden metadata after a `USING`/`NATURAL` join.
fn apply_merges(tables: &mut [SourceTable], pairs: &[UsingPair], kind: JoinKind) {
    for pair in pairs {
        let (left_table, left_column) = locate_column(tables, pair.left);
        let (right_table, right_column) = locate_column(tables, pair.right);
        tables[right_table].hidden[right_column] = true;
        let existing = tables[left_table].merged[left_column].clone();
        let merged = match kind {
            JoinKind::Right => {
                // The merged value comes from the right column, so its
                // comparison rules do too.
                let collation = tables[right_table].collations[right_column];
                let affinity = tables[right_table].affinities[right_column];
                tables[left_table].collations[left_column] = collation;
                tables[left_table].affinities[left_column] = affinity;
                Some(MergeExpr::Column(pair.right))
            }
            JoinKind::Full => Some(MergeExpr::Coalesce(
                Box::new(existing.unwrap_or(MergeExpr::Column(pair.left))),
                Box::new(MergeExpr::Column(pair.right)),
            )),
            JoinKind::Plain | JoinKind::Inner | JoinKind::Left | JoinKind::Cross => existing,
        };
        tables[left_table].merged[left_column] = merged;
    }
}

/// Whether a candidate row satisfies the join's `USING` pairs.
fn pairs_match(pairs: &[UsingPair], tables: &[SourceTable], values: &[Value]) -> bool {
    pairs.iter().all(|pair| {
        let left = visible_value(tables, values, pair.left);
        let right = values.get(pair.right).cloned().unwrap_or(Value::Null);
        left.compare_with(&right, pair.collation) == Some(Ordering::Equal)
    })
}

/// The `ON` expression of a join, preferring the mirrored field so trigger
/// substitution stays effective.
fn join_on(table_ref: &TableRef) -> Option<&Expr> {
    table_ref.on.as_ref().or_else(|| table_ref.join_on())
}

/// The column and expression a join can probe an index with, if any. Besides
/// `ON left = right.col`, a single BINARY, unmerged `USING` column qualifies.
fn probe_for_join(
    table_ref: &TableRef,
    info: &TableInfo,
    tables: &[SourceTable],
    pairs: &[UsingPair],
    left_width: usize,
) -> Option<(Expr, usize)> {
    if let Some((left_expr, column_index)) = join_equality(join_on(table_ref), info) {
        return Some((left_expr.clone(), column_index));
    }
    let [pair] = pairs else {
        return None;
    };
    let (table, column) = locate_column(tables, pair.left);
    let source = &tables[table];
    let usable = source.is_visible(column)
        && source.merged[column].is_none()
        && !source.name.is_empty()
        && pair.collation == Collation::Binary;
    usable.then(|| {
        (
            Expr::Column {
                table: Some(source.name.clone()),
                name: source.columns[column].clone(),
            },
            pair.right - left_width,
        )
    })
}

/// Declared collation of a column expression over source tables.
fn table_column_collation(expr: &Expr, tables: &[SourceTable]) -> Option<Collation> {
    let Expr::Column { table, name } = expr else {
        return None;
    };
    let find = |source: &SourceTable| {
        source
            .columns
            .iter()
            .position(|column| column.eq_ignore_ascii_case(name))
            .and_then(|index| source.collations.get(index).copied())
    };
    if let Some(qualifier) = table {
        return tables
            .iter()
            .find(|source| source.name.eq_ignore_ascii_case(qualifier))
            .and_then(find);
    }
    tables.iter().find_map(find)
}

/// Collation of the equality used to probe a join index.
fn join_probe_collation(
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
fn join(
    mut left: Source,
    right: Source,
    table_ref: &TableRef,
    outer: Option<&RowContext<'_>>,
    pager: &mut Pager,
) -> Result<Source> {
    let right_table = right
        .tables
        .into_iter()
        .next()
        .ok_or(Error::InvalidDatabase("join without a table"))?;
    let right_width = right_table.columns.len();
    let left_table_count = left.tables.len();
    let left_width = column_count(&left.tables);
    let pairs = using_pairs(table_ref, &left.tables, &right_table, left_width)?;
    let on = join_on(table_ref).cloned();

    let mut tables = left.tables;
    tables.push(right_table);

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
            rowids.push(None);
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

/// Resolves a collation name, defaulting to BINARY.
fn resolve_collation(name: Option<&str>) -> Result<Collation> {
    match name {
        Some(name) => Collation::from_name(name).ok_or_else(|| Error::Collation(name.to_owned())),
        None => Ok(Collation::default()),
    }
}

/// Key rules of one index term, using its `COLLATE` or the column's.
fn term_key_field(
    def: &TableDef,
    column: usize,
    collation: Option<&str>,
    descending: bool,
) -> Result<KeyField> {
    let name = collation.or_else(|| {
        def.columns
            .get(column)
            .and_then(|column| column.collation.as_deref())
    });
    Ok(KeyField::new(resolve_collation(name)?, descending))
}

/// Primary key fields appended to a WITHOUT ROWID index, inheriting the
/// primary key's collation and sort order.
fn pk_suffix_fields(
    def: &TableDef,
    key: &[(usize, Option<String>)],
) -> Result<Vec<(usize, KeyField)>> {
    if !def.without_rowid {
        return Ok(Vec::new());
    }
    let mut suffix = Vec::new();
    for pk in &def.primary_key {
        let collation = column_collation(def, pk);
        if key.iter().any(|(column, existing)| {
            *column == pk.column && same_collation(existing.as_deref(), collation.as_deref())
        }) {
            continue;
        }
        let field = KeyField::new(resolve_collation(collation.as_deref())?, pk.descending);
        suffix.push((pk.column, field));
    }
    Ok(suffix)
}

/// Key rules for an index record: its terms, then the rowid or the primary
/// key suffix. Also returns the suffix columns, in record order.
fn index_key_info(
    def: &TableDef,
    terms: &[(usize, Option<String>, bool)],
) -> Result<(KeyInfo, Vec<usize>)> {
    let key: Vec<(usize, Option<String>)> = terms
        .iter()
        .map(|(column, collation, _)| {
            let effective = collation.clone().or_else(|| {
                def.columns
                    .get(*column)
                    .and_then(|column| column.collation.clone())
            });
            (*column, effective)
        })
        .collect();
    let mut fields = Vec::with_capacity(terms.len() + def.primary_key.len() + 1);
    for (column, collation, descending) in terms {
        fields.push(term_key_field(
            def,
            *column,
            collation.as_deref(),
            *descending,
        )?);
    }
    let suffix = pk_suffix_fields(def, &key)?;
    for (_, field) in &suffix {
        fields.push(*field);
    }
    if !def.without_rowid {
        fields.push(KeyField::ASC_BINARY);
    }
    Ok((
        KeyInfo::new(fields),
        suffix.iter().map(|(column, _)| *column).collect(),
    ))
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
        let mut terms = Vec::with_capacity(create.columns.len());
        let mut resolved = true;
        for term in &create.columns {
            if let Some(index) = def
                .columns
                .iter()
                .position(|column| column.name.eq_ignore_ascii_case(&term.name))
            {
                column_indices.push(index);
                terms.push((index, term.collation.clone(), term.descending));
            } else {
                resolved = false;
                break;
            }
        }
        if resolved && let Ok((key_info, pk_suffix)) = index_key_info(def, &terms) {
            indexes.push(IndexInfo {
                root: entry.root_page,
                column_indices,
                key_info,
                unique: false,
                pk_suffix,
            });
        }
    }
    indexes
}

/// Explicit `COLLATE` on an expression, looking through parentheses.
fn explicit_collation(expr: &Expr) -> Option<Collation> {
    match expr {
        Expr::Collate { collation, .. } => Collation::from_name(collation),
        Expr::Parenthesized(inner) => explicit_collation(inner),
        _ => None,
    }
}

/// Declared collation of a column expression.
fn column_declared_collation(
    expr: &Expr,
    columns: &[String],
    collations: &[Collation],
) -> Option<Collation> {
    let Expr::Column { name, .. } = expr else {
        return None;
    };
    columns
        .iter()
        .position(|candidate| candidate.eq_ignore_ascii_case(name))
        .and_then(|index| collations.get(index).copied())
}

/// Collation of a binary comparison, matching the evaluator's precedence.
fn comparison_collation(
    left: &Expr,
    right: &Expr,
    columns: &[String],
    collations: &[Collation],
) -> Collation {
    explicit_collation(left)
        .or_else(|| explicit_collation(right))
        .or_else(|| column_declared_collation(left, columns, collations))
        .or_else(|| column_declared_collation(right, columns, collations))
        .unwrap_or_default()
}

/// Matches `column = constant` against the first column of an index whose
/// first field uses the predicate's collation.
fn equality_probe<'a>(
    filter: &Expr,
    columns: &[String],
    collations: &[Collation],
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
    let predicate_collation = comparison_collation(left, right, columns, collations);
    let index = indexes.iter().find(|index| {
        index.column_indices.first() == Some(&column_index)
            && index.key_info.field(0).collation == predicate_collation
    })?;
    Some((index, value))
}

/// Extracts rowid bounds from `rowid BETWEEN ..`, comparisons and their
/// AND combinations. Bounds are inclusive; anything unrecognized is None.
fn rowid_bounds(expr: &Expr, info: &TableInfo) -> Option<(Option<i64>, Option<i64>)> {
    match expr {
        Expr::Binary {
            left,
            op: BinaryOp::And,
            right,
        } => match (rowid_bounds(left, info), rowid_bounds(right, info)) {
            (Some((left_start, left_end)), Some((right_start, right_end))) => Some((
                max_bound(left_start, right_start),
                min_bound(left_end, right_end),
            )),
            (Some(bounds), None) | (None, Some(bounds)) => Some(bounds),
            (None, None) => None,
        },
        Expr::Between {
            expr,
            low,
            high,
            not: false,
        } if is_rowid_column(expr, info) => {
            Some((Some(integer_constant(low)?), Some(integer_constant(high)?)))
        }
        Expr::Binary { left, op, right } => {
            if is_rowid_column(left, info) {
                let value = integer_constant(right)?;
                match op {
                    BinaryOp::Eq => Some((Some(value), Some(value))),
                    BinaryOp::Gt => Some((Some(value.saturating_add(1)), None)),
                    BinaryOp::GtEq => Some((Some(value), None)),
                    BinaryOp::Lt => Some((None, Some(value.saturating_sub(1)))),
                    BinaryOp::LtEq => Some((None, Some(value))),
                    _ => None,
                }
            } else if is_rowid_column(right, info) {
                let value = integer_constant(left)?;
                match op {
                    BinaryOp::Eq => Some((Some(value), Some(value))),
                    BinaryOp::Lt => Some((Some(value.saturating_add(1)), None)),
                    BinaryOp::LtEq => Some((Some(value), None)),
                    BinaryOp::Gt => Some((None, Some(value.saturating_sub(1)))),
                    BinaryOp::GtEq => Some((None, Some(value))),
                    _ => None,
                }
            } else {
                None
            }
        }
        _ => None,
    }
}

fn is_rowid_column(expr: &Expr, info: &TableInfo) -> bool {
    if info.without_rowid {
        return false;
    }
    let Expr::Column { name, .. } = expr else {
        return false;
    };
    if info
        .columns
        .iter()
        .any(|column| column.eq_ignore_ascii_case(name))
    {
        // A real column shadows the rowid, unless it is the rowid alias.
        return info.alias_indices.iter().any(|&index| {
            info.columns
                .get(index)
                .is_some_and(|column| column.eq_ignore_ascii_case(name))
        });
    }
    ["rowid", "_rowid_", "oid"]
        .iter()
        .any(|alias| name.eq_ignore_ascii_case(alias))
}

fn integer_constant(expr: &Expr) -> Option<i64> {
    match eval_constant(expr).ok()? {
        Value::Integer(value) => Some(value),
        _ => None,
    }
}

fn max_bound(left: Option<i64>, right: Option<i64>) -> Option<i64> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.max(right)),
        (left, right) => left.or(right),
    }
}

fn min_bound(left: Option<i64>, right: Option<i64>) -> Option<i64> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.min(right)),
        (left, right) => left.or(right),
    }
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
        let prefix = std::slice::from_ref(probe);
        let mut cursor =
            IndexCursor::seek_with_key_info(pager, index.root, prefix, &index.key_info)?;
        while let Some(entry) = cursor.next_row() {
            let values = record::parse(&entry?)?;
            if index.key_info.compare_prefix(prefix, &values) != Ordering::Equal {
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

fn compare_order_keys(left: &[SortKey], right: &[SortKey], terms: &[(Expr, bool)]) -> Ordering {
    for (index, (_, descending)) in terms.iter().enumerate() {
        let (left_value, collation) = &left[index];
        let ordering = left_value.sort_cmp_with(&right[index].0, *collation);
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

fn sort_rows_by_keys(rows: &mut [KeyedRow], terms: &[(Expr, bool)]) {
    rows.sort_by(|(left, _), (right, _)| compare_order_keys(left, right, terms));
}

/// A row scope holding table metadata but no values.
fn metadata_scope(tables: &[SourceTable]) -> Vec<TableRow<'_>> {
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
            merged: Vec::new(),
        })
        .collect()
}

/// Collation of an expression given only table metadata.
fn scope_collation(
    expr: &Expr,
    tables: &[SourceTable],
    outer: Option<&RowContext<'_>>,
) -> Collation {
    let scope = metadata_scope(tables);
    eval::sort_collation(expr, &RowContext::nested(&scope, outer))
}

/// Resolves an ORDER BY term, expanding ordinals that point into a
/// wildcard to a column reference.
fn resolve_order_term(expr: &Expr, select: &Select, source: &Source) -> Result<Expr> {
    if let Expr::Literal(Literal::Integer(ordinal)) = expr
        && let Ok(index) = usize::try_from(*ordinal)
    {
        let mut position = 0usize;
        for item in &select.items {
            match item {
                SelectItem::Wildcard => {
                    let width = visible_column_count(&source.tables);
                    if index > position && index <= position + width {
                        let target = index - 1 - position;
                        return order_column_expr(&source.tables, target);
                    }
                    position += width;
                }
                SelectItem::Expr { expr, .. } => {
                    if index == position + 1 {
                        return Ok(expr.clone());
                    }
                    position += 1;
                }
            }
        }
        return Err(Error::Constraint(format!(
            "ORDER BY term out of range: {index}"
        )));
    }
    resolve_order_expr(expr, select)
}

/// Expression reading the `target`-th column visible to `*`. Merged columns
/// are read through their merge so the ordinal sees the merged value.
fn order_column_expr(tables: &[SourceTable], mut target: usize) -> Result<Expr> {
    for table in tables {
        for index in 0..table.columns.len() {
            if !table.is_visible(index) {
                continue;
            }
            if target == 0 {
                return match table.merged.get(index).and_then(Option::as_ref) {
                    Some(merge) => Ok(merge_to_expr(tables, merge)),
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
fn merge_to_expr(tables: &[SourceTable], merge: &MergeExpr) -> Expr {
    match merge {
        MergeExpr::Column(global) => {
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
        },
    }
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

/// The name SQLite gives an output column.
fn output_name(expr: &Expr) -> String {
    match expr {
        Expr::Column { name, .. } => name.clone(),
        _ => expr.to_string(),
    }
}

fn is_aggregate_query(select: &Select, order_terms: &[(Expr, bool)]) -> bool {
    !select.group_by.is_empty()
        || select.having.is_some()
        || select.items.iter().any(|item| {
            matches!(item, SelectItem::Expr { expr, .. } if contains_aggregate_through_windows(expr))
        })
        || order_terms.iter().any(|(expr, _)| contains_aggregate(expr))
}

/// Whether an expression contains a window function.
fn contains_window(expr: &Expr) -> bool {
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
        Expr::Literal(_)
        | Expr::TriggerValue { .. }
        | Expr::Parameter(_)
        | Expr::Column { .. }
        | Expr::Subquery(_)
        | Expr::Exists { .. } => false,
    }
}

/// Whether an expression contains an aggregate outside any window.
fn contains_aggregate(expr: &Expr) -> bool {
    contains_aggregate_inner(expr, false)
}

/// Whether an expression contains an aggregate, including inside the
/// arguments of a window function (which are evaluated after grouping).
fn contains_aggregate_through_windows(expr: &Expr) -> bool {
    contains_aggregate_inner(expr, true)
}

fn contains_aggregate_inner(expr: &Expr, through_windows: bool) -> bool {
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
        Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::TriggerValue { .. }
        | Expr::Parameter(_)
        | Expr::Literal(_)
        | Expr::Column { .. } => false,
    }
}

fn frame_contains_aggregate(frame: &FrameSpec) -> bool {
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

/// Row indexes grouped by the GROUP BY keys, in first-seen order.
/// Without GROUP BY there is a single group, even when it is empty.
fn group_indices(
    source: &Source,
    group_by: &[Expr],
    outer: Option<&RowContext<'_>>,
    pager: &mut Pager,
) -> Result<Vec<Vec<usize>>> {
    if group_by.is_empty() {
        return Ok(vec![(0..source.rows.len()).collect()]);
    }
    let mut buckets: HashMap<u64, Vec<usize>> = HashMap::new();
    let mut groups: Vec<(Vec<Value>, Vec<usize>)> = Vec::new();
    for (index, row) in source.rows.iter().enumerate() {
        let scope = row_scope(&source.tables, row);
        let context = RowContext::nested(&scope, outer);
        let mut hooks = ExecutorHooks { pager: &mut *pager };
        let key = group_by
            .iter()
            .map(|expr| eval::eval_with(expr, &context, &mut hooks))
            .collect::<Result<Vec<_>>>()?;

        let hash = hash_values(&key);
        let candidates = buckets.entry(hash).or_default();
        let existing = candidates
            .iter()
            .copied()
            .find(|&group| values_equal(&groups[group].0, &key));
        if let Some(group) = existing {
            groups[group].1.push(index);
        } else {
            candidates.push(groups.len());
            groups.push((key, vec![index]));
        }
    }
    Ok(groups.into_iter().map(|(_, indices)| indices).collect())
}

/// Evaluates an expression that may contain aggregate functions over a
/// group of rows. Bare columns come from the group's first row.
fn eval_group(
    expr: &Expr,
    rows: &[&SourceRow],
    source: &Source,
    outer: Option<&RowContext<'_>>,
    pager: &mut Pager,
) -> Result<Value> {
    let substituted = substitute_aggregates(expr, rows, source, outer, pager)?;
    let empty_values: Vec<Value> = Vec::new();
    let empty_scope: Vec<TableRow<'_>> = source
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
            merged: Vec::new(),
        })
        .collect();
    let scope = match rows.first() {
        Some(row) => row_scope(&source.tables, row),
        None => empty_scope,
    };
    let context = RowContext::nested(&scope, outer);
    let mut hooks = ExecutorHooks { pager };
    eval::eval_with(&substituted, &context, &mut hooks)
}

/// Replaces aggregate calls with their computed values.
#[allow(clippy::too_many_lines)]
fn substitute_aggregates(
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
        } if eval::is_aggregate(name, args.len()) => Expr::Literal(value_to_literal(aggregate(
            name, args, *distinct, rows, source, outer, pager,
        )?)),
        Expr::Function {
            name,
            args,
            distinct,
        } => Expr::Function {
            name: name.clone(),
            args: args
                .iter()
                .map(|arg| substitute_aggregates(arg, rows, source, outer, pager))
                .collect::<Result<_>>()?,
            distinct: *distinct,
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
fn aggregate(
    name: &str,
    args: &[Expr],
    distinct: bool,
    rows: &[&SourceRow],
    source: &Source,
    outer: Option<&RowContext<'_>>,
    pager: &mut Pager,
) -> Result<Value> {
    let lower = name.to_ascii_lowercase();

    if lower == "count"
        && args.len() == 1
        && matches!(&args[0], Expr::Column { table: None, name } if name == "*")
    {
        return Ok(Value::Integer(rows.len() as i64));
    }
    if distinct && args.len() != 1 {
        return Err(Error::Message(
            "DISTINCT aggregates must have exactly one argument".to_owned(),
        ));
    }
    if args.len() != 1 && !(lower == "group_concat" && args.len() == 2) {
        return Err(Error::Function(name.to_owned()));
    }

    let mut values = Vec::with_capacity(rows.len());
    for row in rows {
        let scope = row_scope(&source.tables, row);
        let context = RowContext::nested(&scope, outer);
        let mut hooks = ExecutorHooks { pager: &mut *pager };
        values.push(eval::eval_with(&args[0], &context, &mut hooks)?);
    }

    if distinct {
        let mut unique: Vec<Value> = Vec::with_capacity(values.len());
        for value in values {
            if !unique
                .iter()
                .any(|seen| seen.sort_cmp(&value) == Ordering::Equal)
            {
                unique.push(value);
            }
        }
        values = unique;
    }

    let separator = if args.len() == 2 {
        match rows.first() {
            Some(row) => {
                let scope = row_scope(&source.tables, row);
                let context = RowContext::nested(&scope, outer);
                let mut hooks = ExecutorHooks { pager };
                Some(eval::eval_with(&args[1], &context, &mut hooks)?.to_cli_string())
            }
            None => Some(",".to_owned()),
        }
    } else {
        None
    };
    aggregate_values(name, &values, separator)
}

/// Folds already-evaluated argument values into an aggregate result.
fn aggregate_values(name: &str, values: &[Value], separator: Option<String>) -> Result<Value> {
    let mut accumulator = Accumulator::new(name, separator)?;
    for value in values {
        accumulator.step(value);
    }
    accumulator.finish()
}

fn dedupe(rows: Vec<KeyedRow>) -> Vec<KeyedRow> {
    let mut out: Vec<KeyedRow> = Vec::new();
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

/// Whether an outer `SELECT ... FROM c LIMIT n [OFFSET m]` is a plain scan
/// that cannot discard rows, so the recursion can stop early.
fn outer_cap_applies(select: &Select) -> bool {
    select.from.len() == 1
        && select.filter.is_none()
        && select.group_by.is_empty()
        && select.having.is_none()
        && select.order_by.is_empty()
        && !select.distinct
        && select.window_defs.is_empty()
        && !is_aggregate_query(select, &[])
        && !select
            .items
            .iter()
            .any(|item| matches!(item, SelectItem::Expr { expr, .. } if contains_window(expr)))
        && matches!(select.from[0].source, TableSource::RecursiveCte(_))
}

fn row_limits(pager: &mut Pager, select: &Select) -> Result<(Option<usize>, usize)> {
    let limit = match &select.limit {
        Some(expr) => limit_value(&eval_constant_query(pager, expr)?)?,
        None => None,
    };
    let offset = match &select.offset {
        Some(expr) => offset_value(&eval_constant_query(pager, expr)?)?,
        None => 0,
    };
    Ok((limit, offset))
}

fn eval_constant(expr: &Expr) -> Result<Value> {
    let context = RowContext::new(&[]);
    eval::eval(expr, &context)
}

/// Evaluates a constant expression that may contain an uncorrelated
/// subquery (LIMIT and OFFSET have no enclosing scope).
fn eval_constant_query(pager: &mut Pager, expr: &Expr) -> Result<Value> {
    let context = RowContext::new(&[]);
    let mut hooks = ExecutorHooks { pager };
    eval::eval_with(expr, &context, &mut hooks)
}

fn limit_value(value: &Value) -> Result<Option<usize>> {
    // SQLite's OP_MustBeInt: the value must be an integer number.
    match value.apply_affinity(Affinity::Numeric) {
        Value::Integer(value) if value >= 0 => Ok(usize::try_from(value).ok()),
        Value::Integer(_) => Ok(None),
        _ => Err(Error::Message("datatype mismatch".to_owned())),
    }
}

fn offset_value(value: &Value) -> Result<usize> {
    match value.apply_affinity(Affinity::Numeric) {
        Value::Integer(value) if value > 0 => Ok(usize::try_from(value).unwrap_or(usize::MAX)),
        Value::Integer(_) => Ok(0),
        _ => Err(Error::Message("datatype mismatch".to_owned())),
    }
}

fn max_rowid(pager: &mut Pager, root: u32) -> Result<i64> {
    Ok(btree::max_rowid(pager, root)?.unwrap_or(0))
}

fn load_table_for_write(pager: &mut Pager, name: &str) -> Result<(u32, Rc<TableDef>, String)> {
    // `sqlite_sequence` is a normal table for user statements; internal
    // maintenance bypasses this path.
    if name.to_ascii_lowercase().starts_with("sqlite_")
        && !name.eq_ignore_ascii_case(sequence::TABLE)
    {
        return Err(Error::Unsupported("system tables"));
    }
    let entries = schema::load(pager)?;
    if entries
        .iter()
        .any(|entry| entry.kind == "view" && entry.name.eq_ignore_ascii_case(name))
    {
        return Err(Error::Message(format!(
            "cannot modify {name} because it is a view"
        )));
    }
    let entry = entries
        .iter()
        .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| Error::TableNotFound(name.to_owned()))?;
    let def = pager
        .table_def(&entry.name)?
        .ok_or(Error::Unsupported("virtual tables"))?;
    if def.without_rowid {
        // The b-tree orders by the primary key, so DESC or non-BINARY key
        // columns would be written in the wrong order.
        validate_without_rowid_primary_key(&entry.name, &def)?;
    }
    Ok((entry.root_page, def, entry.name.clone()))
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
    let mut rows = Vec::new();
    for (rowid, fields) in table::scan(pager, root)? {
        rows.push((rowid, decode_row(def, &fields, Some(rowid))?));
    }
    Ok((columns, rows))
}

/// Fetches one row by rowid, filling in the rowid alias column like
/// [`load_rows_with_alias`]. Returns `None` when the row is gone.
fn lookup_aliased(
    pager: &mut Pager,
    root: u32,
    _columns: &[String],
    _alias_index: Option<usize>,
    rowid: i64,
    def: &TableDef,
) -> Result<Option<Vec<Value>>> {
    let Some(fields) = table::lookup(pager, root, rowid)? else {
        return Ok(None);
    };
    Ok(Some(decode_row(def, &fields, Some(rowid))?))
}

/// Encodes one row of a WITHOUT ROWID table: primary key fields first, then
/// the remaining columns in declared order.
fn without_rowid_payload(def: &TableDef, values: &[Value]) -> Vec<u8> {
    encode_stored(def, values)
}

/// Loads every row of a WITHOUT ROWID table in declared column order.
fn load_without_rowid_rows(
    pager: &mut Pager,
    root: u32,
    def: &TableDef,
) -> Result<(Vec<String>, Vec<Vec<Value>>)> {
    let columns: Vec<String> = def
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();
    let mut rows = Vec::new();
    let mut cursor = IndexCursor::seek(pager, root, &[])?;
    while let Some(entry) = cursor.next_row() {
        let fields = record::parse(&entry?)?;
        rows.push(without_rowid_row_values(def, &fields)?);
    }
    Ok((columns, rows))
}

/// Rebuilds a row in declared column order from a stored record's fields.
fn without_rowid_row_values(def: &TableDef, fields: &[Value]) -> Result<Vec<Value>> {
    decode_row(def, fields, None)
}

/// Finds a WITHOUT ROWID row by its primary key, returning its current values.
fn without_rowid_lookup(
    pager: &mut Pager,
    root: u32,
    def: &TableDef,
    values: &[Value],
) -> Result<Option<Vec<Value>>> {
    let key_info = without_rowid_key_info(def)?;
    let probe: Vec<Value> = without_rowid_pk_columns(def)
        .iter()
        .map(|&column| values.get(column).cloned().unwrap_or(Value::Null))
        .collect();
    let mut cursor = IndexCursor::seek_with_key_info(pager, root, &probe, &key_info)?;
    while let Some(entry) = cursor.next_row() {
        let fields = record::parse(&entry?)?;
        match key_info.compare_prefix(&probe, &fields) {
            Ordering::Equal => return Ok(Some(without_rowid_row_values(def, &fields)?)),
            // The key sorts after this entry: keep scanning.
            Ordering::Greater => {}
            // The key sorts before this entry: it cannot appear later.
            Ordering::Less => return Ok(None),
        }
    }
    Ok(None)
}

/// Inserts one row into a WITHOUT ROWID table and its secondary indexes.
fn insert_without_rowid_row(
    pager: &mut Pager,
    root: u32,
    def: &TableDef,
    indexes: &[IndexInfo],
    values: &[Value],
) -> Result<()> {
    let payload = without_rowid_payload(def, values);
    BtreeWriter::index_with_key_info(pager, root, without_rowid_key_info(def)?)
        .insert_entry(&payload)?;
    insert_index_entries(pager, indexes, values, None)
}

/// Deletes one row from a WITHOUT ROWID table and its secondary indexes.
fn delete_without_rowid_row(
    pager: &mut Pager,
    root: u32,
    def: &TableDef,
    indexes: &[IndexInfo],
    values: &[Value],
) -> Result<()> {
    delete_index_entries(pager, indexes, values, None)?;
    let payload = without_rowid_payload(def, values);
    if !BtreeWriter::index_with_key_info(pager, root, without_rowid_key_info(def)?)
        .delete_entry(&payload)?
    {
        return Err(Error::InvalidDatabase("row not found"));
    }
    Ok(())
}

/// Key rules of a WITHOUT ROWID table b-tree: primary key fields (deduped by
/// column and collation, inheriting the PK's collation and sort order) then
/// the remaining payload columns ascending BINARY.
fn without_rowid_key_info(def: &TableDef) -> Result<KeyInfo> {
    let mut fields = Vec::new();
    let mut seen: Vec<(usize, Option<String>)> = Vec::new();
    for pk in &def.primary_key {
        let collation = column_collation(def, pk);
        if seen.iter().any(|(column, existing)| {
            *column == pk.column && same_collation(existing.as_deref(), collation.as_deref())
        }) {
            continue;
        }
        seen.push((pk.column, collation.clone()));
        fields.push(KeyField::new(
            resolve_collation(collation.as_deref())?,
            pk.descending,
        ));
    }
    let pk_columns: Vec<usize> = seen.iter().map(|(column, _)| *column).collect();
    for column in 0..def.columns.len() {
        if !pk_columns.contains(&column) {
            fields.push(KeyField::ASC_BINARY);
        }
    }
    Ok(KeyInfo::new(fields))
}

/// Enforces the implicit NOT NULL and uniqueness of a WITHOUT ROWID
/// primary key.
fn check_without_rowid_pk(
    pager: &mut Pager,
    root: u32,
    def: &TableDef,
    values: &[Value],
    table: &str,
) -> Result<()> {
    let mut key = Vec::with_capacity(def.primary_key.len());
    for pk in &def.primary_key {
        let value = values.get(pk.column).cloned().unwrap_or(Value::Null);
        if value.is_null() {
            let column = def
                .columns
                .get(pk.column)
                .map_or("", |column| column.name.as_str());
            return Err(Error::Constraint(format!(
                "NOT NULL constraint failed: {table}.{column}"
            )));
        }
        key.push(value);
    }
    if key.iter().any(Value::is_nan) {
        return Ok(());
    }
    if key_exists(pager, root, &key, &without_rowid_key_info(def)?)? {
        let columns: Vec<String> = def
            .primary_key
            .iter()
            .map(|pk| def.columns[pk.column].name.clone())
            .collect();
        return Err(unique_constraint_error(table, &columns));
    }
    Ok(())
}

#[derive(Clone)]
struct IndexInfo {
    root: u32,
    column_indices: Vec<usize>,
    /// Comparison rules for the whole index record, including its suffix.
    key_info: KeyInfo,
    unique: bool,
    /// Primary key columns appended after the key on WITHOUT ROWID tables.
    pk_suffix: Vec<usize>,
}

/// Resolves a column's effective collation for index ordering.
fn column_collation(def: &TableDef, indexed: &IndexedColumn) -> Option<String> {
    indexed.collation.clone().or_else(|| {
        def.columns
            .get(indexed.column)
            .and_then(|c| c.collation.clone())
    })
}

fn load_indexes(pager: &mut Pager, table_name: &str, def: &TableDef) -> Result<Vec<IndexInfo>> {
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
            let (key_info, pk_suffix) = index_key_info(def, &terms)?;
            indexes.push(IndexInfo {
                root: entry.root_page,
                column_indices,
                key_info,
                unique: true,
                pk_suffix,
            });
            continue;
        };
        let create = parser::parse_index_def(sql)?;
        if create.unique {
            return Err(Error::Unsupported("UNIQUE indexes"));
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
        let (key_info, pk_suffix) = index_key_info(def, &terms)?;
        indexes.push(IndexInfo {
            root: entry.root_page,
            column_indices,
            key_info,
            unique: false,
            pk_suffix,
        });
    }
    Ok(indexes)
}

/// Finds the constraint that created `sqlite_autoindex_<table>_<N>`.
fn auto_index_constraint<'a>(def: &'a TableDef, name: &str) -> Result<&'a AutoIndex> {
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

fn index_record(column_indices: &[usize], values: &[Value], rowid: i64) -> Vec<Value> {
    let mut record: Vec<Value> = column_indices
        .iter()
        .map(|&index| values[index].clone())
        .collect();
    record.push(Value::Integer(rowid));
    record
}

/// Encodes one secondary index entry. WITHOUT ROWID indexes end with the
/// primary key columns instead of a rowid.
fn index_record_for(index: &IndexInfo, values: &[Value], rowid: Option<i64>) -> Vec<Value> {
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

fn insert_index_entries(
    pager: &mut Pager,
    indexes: &[IndexInfo],
    values: &[Value],
    rowid: Option<i64>,
) -> Result<()> {
    for index in indexes {
        let payload = record::encode(&index_record_for(index, values, rowid));
        BtreeWriter::index_with_key_info(pager, index.root, index.key_info.clone())
            .insert_entry(&payload)?;
    }
    Ok(())
}

fn delete_index_entries(
    pager: &mut Pager,
    indexes: &[IndexInfo],
    values: &[Value],
    rowid: Option<i64>,
) -> Result<()> {
    for index in indexes {
        let payload = record::encode(&index_record_for(index, values, rowid));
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
fn index_key(values: &[Value], column_indices: &[usize]) -> Option<Vec<Value>> {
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

fn key_exists(pager: &mut Pager, root: u32, key: &[Value], key_info: &KeyInfo) -> Result<bool> {
    let mut cursor = IndexCursor::seek_with_key_info(pager, root, key, key_info)?;
    while let Some(entry) = cursor.next_row() {
        let values = record::parse(&entry?)?;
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

fn index_key_exists(pager: &mut Pager, index: &IndexInfo, key: &[Value]) -> Result<bool> {
    key_exists(pager, index.root, key, &index.key_info)
}

fn unique_constraint_error(table: &str, columns: &[String]) -> Error {
    let list = columns
        .iter()
        .map(|column| format!("{table}.{column}"))
        .collect::<Vec<_>>()
        .join(", ");
    Error::Constraint(format!("UNIQUE constraint failed: {list}"))
}

/// Checks the rowid alias first, then the unique indexes newest-first.
fn check_rowid_conflict(
    pager: &mut Pager,
    root: u32,
    rowid: i64,
    table: &str,
    alias_index: Option<usize>,
    def: &TableDef,
) -> Result<()> {
    if table::lookup(pager, root, rowid)?.is_some() {
        let column = alias_index.map_or_else(
            || "rowid".to_owned(),
            |index| def.columns[index].name.clone(),
        );
        return Err(unique_constraint_error(table, &[column]));
    }
    Ok(())
}

fn check_index_conflicts(
    pager: &mut Pager,
    indexes: &[IndexInfo],
    values: &[Value],
    table: &str,
    def: &TableDef,
) -> Result<()> {
    for index in indexes.iter().rev().filter(|index| index.unique) {
        let Some(key) = index_key(values, &index.column_indices) else {
            continue;
        };
        if index_key_exists(pager, index, &key)? {
            let columns: Vec<String> = index
                .column_indices
                .iter()
                .map(|&column| def.columns[column].name.clone())
                .collect();
            return Err(unique_constraint_error(table, &columns));
        }
    }
    Ok(())
}

fn execute_create_index(pager: &mut Pager, create: &CreateIndex) -> Result<()> {
    ensure_writable_schema(pager, create.schema.as_deref())?;
    if create.unique {
        return Err(Error::Unsupported("UNIQUE indexes"));
    }
    let (table_root, def, _) =
        load_table_for_write(pager, &create.table).map_err(|err| match err {
            Error::TableNotFound(name) => Error::TableNotFound(format!("main.{name}")),
            other => other,
        })?;
    let entries = schema::load(pager)?;
    if entries
        .iter()
        .any(|entry| entry.kind != "trigger" && entry.name.eq_ignore_ascii_case(&create.name))
    {
        if create.if_not_exists {
            return Ok(());
        }
        return Err(Error::Constraint(format!(
            "index {} already exists",
            create.name
        )));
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
    let (key_info, pk_suffix) = index_key_info(&def, &terms)?;

    let index_root = btree_write::create_empty_tree(pager, btree_write::TreeKind::Index)?;
    if def.without_rowid {
        for values in load_without_rowid_rows(pager, table_root, &def)?.1 {
            let mut entry: Vec<Value> = column_indices
                .iter()
                .map(|&index| values[index].clone())
                .collect();
            entry.extend(pk_suffix.iter().map(|&index| values[index].clone()));
            BtreeWriter::index_with_key_info(pager, index_root, key_info.clone())
                .insert_entry(&record::encode(&entry))?;
        }
    } else {
        for (rowid, values) in load_rows_with_alias(pager, table_root, &def)?.1 {
            let payload = record::encode(&index_record(&column_indices, &values, rowid));
            BtreeWriter::index_with_key_info(pager, index_root, key_info.clone())
                .insert_entry(&payload)?;
        }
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

#[allow(clippy::too_many_lines)]
fn execute_delete(pager: &mut Pager, delete: &Delete) -> Result<QueryResult> {
    ensure_writable_target(pager, delete.schema.as_deref(), &delete.table)?;
    if is_view(pager, &delete.table)? {
        execute_delete_view(pager, delete)?;
        return Ok(empty_result());
    }
    let (root, def, _) = load_table_for_write(pager, &delete.table)?;
    if def.without_rowid {
        execute_delete_without_rowid(pager, delete, root, &def)?;
        return Ok(empty_result());
    }
    let (columns, rows) = load_rows_with_alias(pager, root, &def)?;
    let filter = delete.filter.as_ref();

    let indexes = load_indexes(pager, &delete.table, &def)?;
    let collations = column_collations(&def)?;
    let affinities = column_affinities(&def);
    let alias_index = def.columns.iter().position(|column| column.rowid_alias);
    let event = TriggerEvent::Delete;
    let before = trigger::has(pager, &delete.table, TriggerTiming::Before, &event)?;
    let after = trigger::has(pager, &delete.table, TriggerTiming::After, &event)?;
    // SQLite evaluates WHERE once, while building the rowid list, and never
    // re-tests it. Triggers may still delete or rewrite a later row, so the
    // list only holds rowids: each row is re-read (existence) but not filtered.
    let mut doomed = Vec::new();
    for (rowid, values) in rows {
        let matches = match filter {
            Some(filter) => {
                let scope = [TableRow {
                    name: &delete.table,
                    columns: &columns,
                    values: &values,
                    collations: &collations,
                    affinities: &affinities,
                    rowid: Some(rowid),
                    hidden: &[],
                    merged: Vec::new(),
                }];
                let context = RowContext::new(&scope);
                let mut hooks = ExecutorHooks { pager: &mut *pager };
                eval::is_truthy(&eval::eval_with(filter, &context, &mut hooks)?)
            }
            None => true,
        };
        if matches {
            doomed.push(rowid);
        }
    }
    let mut returned = Vec::new();
    for rowid in doomed {
        // Triggers fired for earlier rows may have deleted this one.
        let Some(values) = lookup_aliased(pager, root, &columns, alias_index, rowid, &def)? else {
            continue;
        };
        // OLD is loaded before the BEFORE triggers and never reloaded: the
        // AFTER image and RETURNING use these values.
        let old_image = RowImage::collated(
            columns.clone(),
            values.clone(),
            Some(rowid),
            collations.clone(),
        )
        .with_alias_index(alias_index);
        if before
            && matches!(
                trigger::fire(
                    pager,
                    &delete.table,
                    TriggerTiming::Before,
                    &event,
                    Some(&old_image),
                    None,
                )?,
                TriggerOutcome::Ignore
            )
        {
            continue;
        }
        // A BEFORE trigger may have deleted the row or changed columns that
        // indexes cover; delete what is actually there now.
        let Some(current) = lookup_aliased(pager, root, &columns, alias_index, rowid, &def)? else {
            continue;
        };
        delete_index_entries(pager, &indexes, &current, Some(rowid))?;
        BtreeWriter::table(pager, root).delete_row(rowid)?;
        parent_foreign_key_actions(pager, &delete.table, &def, &current, None)?;
        if !delete.returning.is_empty() {
            returned.push(eval_returning(
                pager,
                &delete.returning,
                &delete.table,
                &columns,
                &values,
                Some(rowid),
                &collations,
                &affinities,
            )?);
        }
        if after {
            trigger::fire(
                pager,
                &delete.table,
                TriggerTiming::After,
                &event,
                Some(&old_image),
                None,
            )?;
        }
    }
    finish(pager)?;
    Ok(QueryResult {
        columns: returning_columns(&delete.returning, &columns),
        rows: returned,
    })
}

#[allow(clippy::too_many_lines)]
fn execute_delete_without_rowid(
    pager: &mut Pager,
    delete: &Delete,
    root: u32,
    def: &TableDef,
) -> Result<()> {
    let (columns, rows) = load_without_rowid_rows(pager, root, def)?;
    let filter = delete.filter.as_ref();
    let collations = column_collations(def)?;
    let affinities = column_affinities(def);
    // WHERE is evaluated once against the snapshot; the primary keys it
    // selects are then processed against the live tree one at a time.
    let mut doomed = Vec::new();
    for values in rows {
        let matches = match filter {
            Some(filter) => {
                let scope = [TableRow {
                    name: &delete.table,
                    columns: &columns,
                    values: &values,
                    collations: &collations,
                    affinities: &affinities,
                    rowid: None,
                    hidden: &[],
                    merged: Vec::new(),
                }];
                let context = RowContext::new(&scope);
                let mut hooks = ExecutorHooks { pager: &mut *pager };
                eval::is_truthy(&eval::eval_with(filter, &context, &mut hooks)?)
            }
            None => true,
        };
        if matches {
            doomed.push(values);
        }
    }

    let indexes = load_indexes(pager, &delete.table, def)?;
    let event = TriggerEvent::Delete;
    let before = trigger::has(pager, &delete.table, TriggerTiming::Before, &event)?;
    let after = trigger::has(pager, &delete.table, TriggerTiming::After, &event)?;
    for snapshot in doomed {
        // A trigger on an earlier row may have deleted this one or changed
        // its key; re-read it from the live tree.
        let Some(values) = without_rowid_lookup(pager, root, def, &snapshot)? else {
            continue;
        };
        let old_image =
            RowImage::collated(columns.clone(), values.clone(), None, collations.clone());
        if before
            && matches!(
                trigger::fire(
                    pager,
                    &delete.table,
                    TriggerTiming::Before,
                    &event,
                    Some(&old_image),
                    None,
                )?,
                TriggerOutcome::Ignore
            )
        {
            continue;
        }
        // A BEFORE trigger may have rewritten the row; delete what is live.
        let Some(current) = without_rowid_lookup(pager, root, def, &values)? else {
            continue;
        };
        delete_without_rowid_row(pager, root, def, &indexes, &current)?;
        parent_foreign_key_actions(pager, &delete.table, def, &current, None)?;
        if after {
            trigger::fire(
                pager,
                &delete.table,
                TriggerTiming::After,
                &event,
                Some(&old_image),
                None,
            )?;
        }
    }
    finish(pager)
}

#[allow(clippy::too_many_lines)]
fn execute_update(pager: &mut Pager, update: &Update) -> Result<QueryResult> {
    ensure_writable_target(pager, update.schema.as_deref(), &update.table)?;
    if is_view(pager, &update.table)? {
        execute_update_view(pager, update)?;
        return Ok(empty_result());
    }
    let (root, def, _) = load_table_for_write(pager, &update.table)?;
    if def.without_rowid {
        execute_update_without_rowid(pager, update, root, &def)?;
        return Ok(empty_result());
    }
    let (columns, rows) = load_rows_with_alias(pager, root, &def)?;
    let alias_index = def.columns.iter().position(|column| column.rowid_alias);
    let filter = update.filter.as_ref();

    let collations = column_collations(&def)?;
    let affinities = column_affinities(&def);
    let indexes = load_indexes(pager, &update.table, &def)?;
    let assigned: Vec<String> = update
        .assignments
        .iter()
        .map(|(column, _)| column.clone())
        .collect();
    let event = TriggerEvent::Update(&assigned);
    let before = trigger::has(pager, &update.table, TriggerTiming::Before, &event)?;
    let after = trigger::has(pager, &update.table, TriggerTiming::After, &event)?;
    let action = update.conflict.unwrap_or(ConflictAction::Abort);
    let mut returned = Vec::new();

    // SQLite evaluates WHERE once, while building the rowid list, and never
    // re-tests it. Triggers may still delete or rewrite a later row, so the
    // list only holds rowids: each row is re-read (existence) but not filtered.
    let mut doomed = Vec::new();
    for (rowid, values) in rows {
        let matches = match filter {
            Some(filter) => {
                let scope = [TableRow {
                    name: &update.table,
                    columns: &columns,
                    values: &values,
                    collations: &collations,
                    affinities: &affinities,
                    rowid: Some(rowid),
                    hidden: &[],
                    merged: Vec::new(),
                }];
                let context = RowContext::new(&scope);
                let mut hooks = ExecutorHooks { pager: &mut *pager };
                eval::is_truthy(&eval::eval_with(filter, &context, &mut hooks)?)
            }
            None => true,
        };
        if matches {
            doomed.push(rowid);
        }
    }

    for rowid in doomed {
        // Re-read: an earlier row's trigger may have rewritten or deleted it.
        let Some(values) = lookup_aliased(pager, root, &columns, alias_index, rowid, &def)? else {
            continue;
        };
        let scope = [TableRow {
            name: &update.table,
            columns: &columns,
            values: &values,
            collations: &collations,
            affinities: &affinities,
            rowid: Some(rowid),
            hidden: &[],
            merged: Vec::new(),
        }];
        let context = RowContext::new(&scope);

        let mut new_values = values.clone();
        let mut new_rowid = rowid;
        let mut assigned_indices = Vec::new();
        for (column, expr) in &update.assignments {
            let index = def
                .columns
                .iter()
                .position(|candidate| candidate.name.eq_ignore_ascii_case(column))
                .ok_or_else(|| Error::NoSuchColumn(column.clone()))?;
            if def.is_generated(index) {
                return Err(Error::Message(format!(
                    "cannot UPDATE generated column \"{}\"",
                    def.columns[index].name
                )));
            }
            let mut hooks = ExecutorHooks { pager: &mut *pager };
            let value = eval::eval_with(expr, &context, &mut hooks)?;
            if Some(index) == alias_index {
                match value.apply_affinity(Affinity::Integer) {
                    Value::Integer(rowid) => new_rowid = rowid,
                    _ => return Err(Error::Message("datatype mismatch".to_owned())),
                }
            } else {
                new_values[index] = value.apply_affinity(affinities[index]);
            }
            assigned_indices.push(index);
        }
        if let Some(index) = alias_index {
            // The alias column is stored as NULL; its value is the rowid.
            new_values[index] = Value::Null;
        }
        compute_generated(&def, &mut new_values, Some(new_rowid), false)?;
        check_strict_types(&update.table, &def, &new_values)?;
        let resolved = image_values(&new_values, alias_index, new_rowid);
        let old_image = RowImage::collated(
            columns.clone(),
            values.clone(),
            Some(rowid),
            collations.clone(),
        )
        .with_alias_index(alias_index);
        let new_image = RowImage::collated(
            columns.clone(),
            resolved.clone(),
            Some(new_rowid),
            collations.clone(),
        )
        .with_alias_index(alias_index);

        if before
            && matches!(
                trigger::fire(
                    pager,
                    &update.table,
                    TriggerTiming::Before,
                    &event,
                    Some(&old_image),
                    Some(&new_image),
                )?,
                TriggerOutcome::Ignore
            )
        {
            continue;
        }

        // A BEFORE trigger may have deleted the row or changed columns this
        // statement did not assign; skip it or reload those columns.
        let Some(current) = lookup_aliased(pager, root, &columns, alias_index, rowid, &def)? else {
            continue;
        };
        for (index, value) in current.iter().enumerate() {
            if Some(index) != alias_index && !assigned_indices.contains(&index) {
                new_values[index] = value.clone();
            }
        }
        if let Some(index) = alias_index {
            new_values[index] = Value::Null;
        }
        compute_generated(&def, &mut new_values, Some(new_rowid), false)?;
        let resolved = image_values(&new_values, alias_index, new_rowid);
        let new_image = RowImage::collated(
            columns.clone(),
            resolved.clone(),
            Some(new_rowid),
            collations.clone(),
        )
        .with_alias_index(alias_index);

        // SQLite checks constraints after BEFORE triggers, so RAISE(IGNORE)
        // can suppress a violation.
        let mut check_values = new_values.clone();
        if let Some(index) = alias_index {
            check_values[index] = Value::Integer(new_rowid);
        }
        if let Err(err) = check_constraints(&update.table, &def, &check_values, Some(new_rowid)) {
            match action {
                ConflictAction::Ignore => continue,
                ConflictAction::Replace => return Err(err),
                other => return Err(as_conflict(err, other)),
            }
        }

        if new_rowid != rowid
            && let Some((conflict_rowid, conflict_values)) = source_conflict(
                pager,
                root,
                ConflictSource::Rowid,
                &indexes,
                &resolved,
                new_rowid,
                &def,
            )?
        {
            match action {
                ConflictAction::Ignore => continue,
                ConflictAction::Replace => {
                    let fire = pager.recursive_triggers();
                    if !replace_delete_row(
                        pager,
                        &update.table,
                        root,
                        &indexes,
                        &columns,
                        conflict_rowid,
                        &conflict_values,
                        alias_index,
                        fire,
                    )? {
                        let message = ConflictSource::Rowid.message(
                            &update.table,
                            &def,
                            &indexes,
                            alias_index,
                        );
                        return Err(Error::Constraint(message));
                    }
                }
                other => {
                    let message =
                        ConflictSource::Rowid.message(&update.table, &def, &indexes, alias_index);
                    return Err(Error::Conflict {
                        action: other,
                        message,
                    });
                }
            }
        }

        delete_index_entries(pager, &indexes, &current, Some(rowid))?;
        let mut conflicted = false;
        loop {
            let mut hit = None;
            for position in (0..indexes.len()).rev() {
                if !indexes[position].unique {
                    continue;
                }
                let source = ConflictSource::Index(position);
                if let Some((conflict_rowid, conflict_values)) =
                    source_conflict(pager, root, source, &indexes, &resolved, new_rowid, &def)?
                {
                    hit = Some((position, conflict_rowid, conflict_values));
                    break;
                }
            }
            let Some((position, conflict_rowid, conflict_values)) = hit else {
                break;
            };
            match action {
                ConflictAction::Ignore => {
                    insert_index_entries(pager, &indexes, &current, Some(rowid))?;
                    conflicted = true;
                    break;
                }
                ConflictAction::Replace => {
                    let fire = pager.recursive_triggers();
                    if !replace_delete_row(
                        pager,
                        &update.table,
                        root,
                        &indexes,
                        &columns,
                        conflict_rowid,
                        &conflict_values,
                        alias_index,
                        fire,
                    )? {
                        insert_index_entries(pager, &indexes, &current, Some(rowid))?;
                        let message = ConflictSource::Index(position).message(
                            &update.table,
                            &def,
                            &indexes,
                            alias_index,
                        );
                        return Err(Error::Constraint(message));
                    }
                }
                other => {
                    // FAIL keeps this row unchanged, so restore the index
                    // entries deleted before the conflict check.
                    insert_index_entries(pager, &indexes, &current, Some(rowid))?;
                    let message = ConflictSource::Index(position).message(
                        &update.table,
                        &def,
                        &indexes,
                        alias_index,
                    );
                    return Err(Error::Conflict {
                        action: other,
                        message,
                    });
                }
            }
        }
        if conflicted {
            continue;
        }

        insert_index_entries(pager, &indexes, &resolved, Some(new_rowid))?;
        BtreeWriter::table(pager, root).delete_row(rowid)?;
        BtreeWriter::table(pager, root).insert_row(new_rowid, &encode_stored(&def, &new_values))?;
        check_child_foreign_keys(
            pager,
            &update.table,
            &def,
            &resolved,
            Some(&assigned_indices),
        )?;
        parent_foreign_key_actions(pager, &update.table, &def, &current, Some(&resolved))?;

        if !update.returning.is_empty() {
            returned.push(eval_returning(
                pager,
                &update.returning,
                &update.table,
                &columns,
                &resolved,
                Some(new_rowid),
                &collations,
                &affinities,
            )?);
        }
        if after {
            trigger::fire(
                pager,
                &update.table,
                TriggerTiming::After,
                &event,
                Some(&old_image),
                Some(&new_image),
            )?;
        }
    }
    finish(pager)?;
    Ok(QueryResult {
        columns: returning_columns(&update.returning, &columns),
        rows: returned,
    })
}

#[allow(clippy::too_many_lines)]
fn execute_update_without_rowid(
    pager: &mut Pager,
    update: &Update,
    root: u32,
    def: &TableDef,
) -> Result<()> {
    let (columns, rows) = load_without_rowid_rows(pager, root, def)?;
    let filter = update.filter.as_ref();
    let collations = column_collations(def)?;
    let affinities = column_affinities(def);
    let indexes = load_indexes(pager, &update.table, def)?;
    let assigned: Vec<String> = update
        .assignments
        .iter()
        .map(|(column, _)| column.clone())
        .collect();
    let event = TriggerEvent::Update(&assigned);
    let before = trigger::has(pager, &update.table, TriggerTiming::Before, &event)?;
    let after = trigger::has(pager, &update.table, TriggerTiming::After, &event)?;

    let key_info = without_rowid_key_info(def)?;
    let pk_columns = without_rowid_pk_columns(def);

    // WHERE is evaluated once against the snapshot; the primary keys it
    // selects are then processed against the live tree one at a time.
    let mut doomed = Vec::new();
    for values in rows {
        let matches = match filter {
            Some(filter) => {
                let scope = [TableRow {
                    name: &update.table,
                    columns: &columns,
                    values: &values,
                    collations: &collations,
                    affinities: &affinities,
                    rowid: None,
                    hidden: &[],
                    merged: Vec::new(),
                }];
                let context = RowContext::new(&scope);
                let mut hooks = ExecutorHooks { pager: &mut *pager };
                eval::is_truthy(&eval::eval_with(filter, &context, &mut hooks)?)
            }
            None => true,
        };
        if matches {
            doomed.push(values);
        }
    }

    for snapshot in doomed {
        // A trigger on an earlier row may have deleted this one or changed
        // its key; re-read it from the live tree.
        let Some(current) = without_rowid_lookup(pager, root, def, &snapshot)? else {
            continue;
        };
        let mut new_values = current.clone();
        let mut assigned_indices = Vec::new();
        {
            let scope = [TableRow {
                name: &update.table,
                columns: &columns,
                values: &current,
                collations: &collations,
                affinities: &affinities,
                rowid: None,
                hidden: &[],
                merged: Vec::new(),
            }];
            let context = RowContext::new(&scope);
            for (column, expr) in &update.assignments {
                let index = def
                    .columns
                    .iter()
                    .position(|candidate| candidate.name.eq_ignore_ascii_case(column))
                    .ok_or_else(|| Error::NoSuchColumn(column.clone()))?;
                if def.is_generated(index) {
                    return Err(Error::Message(format!(
                        "cannot UPDATE generated column \"{}\"",
                        def.columns[index].name
                    )));
                }
                let mut hooks = ExecutorHooks { pager: &mut *pager };
                new_values[index] =
                    eval::eval_with(expr, &context, &mut hooks)?.apply_affinity(affinities[index]);
                assigned_indices.push(index);
            }
        }
        compute_generated(def, &mut new_values, None, false)?;
        check_strict_types(&update.table, def, &new_values)?;
        let old_image =
            RowImage::collated(columns.clone(), current.clone(), None, collations.clone());
        let new_image = RowImage::collated(
            columns.clone(),
            new_values.clone(),
            None,
            collations.clone(),
        );
        if before
            && matches!(
                trigger::fire(
                    pager,
                    &update.table,
                    TriggerTiming::Before,
                    &event,
                    Some(&old_image),
                    Some(&new_image),
                )?,
                TriggerOutcome::Ignore
            )
        {
            continue;
        }
        // A BEFORE trigger may have rewritten the row: refresh the columns
        // this statement did not assign.
        let Some(after_before) = without_rowid_lookup(pager, root, def, &current)? else {
            continue;
        };
        for (index, value) in after_before.iter().enumerate() {
            if !assigned_indices.contains(&index) {
                new_values[index] = value.clone();
            }
        }
        compute_generated(def, &mut new_values, None, false)?;
        check_constraints(&update.table, def, &new_values, None)?;

        let old_key: Vec<Value> = pk_columns
            .iter()
            .map(|&column| after_before[column].clone())
            .collect();
        let new_key: Vec<Value> = pk_columns
            .iter()
            .map(|&column| new_values[column].clone())
            .collect();
        if key_info.compare_prefix(&old_key, &new_key) != Ordering::Equal {
            check_without_rowid_pk(pager, root, def, &new_values, &update.table)?;
        }
        for index in indexes.iter().rev().filter(|index| index.unique) {
            let Some(key) = index_key(&new_values, &index.column_indices) else {
                continue;
            };
            if !index_key_exists(pager, index, &key)? {
                continue;
            }
            // The old row is still indexed; it is not a conflict.
            let previous: Vec<Value> = index
                .column_indices
                .iter()
                .map(|&column| after_before[column].clone())
                .collect();
            if index.key_info.compare_prefix(&key, &previous) != Ordering::Equal {
                let columns: Vec<String> = index
                    .column_indices
                    .iter()
                    .map(|&column| def.columns[column].name.clone())
                    .collect();
                return Err(unique_constraint_error(&update.table, &columns));
            }
        }

        delete_without_rowid_row(pager, root, def, &indexes, &after_before)?;
        insert_without_rowid_row(pager, root, def, &indexes, &new_values)?;
        check_child_foreign_keys(
            pager,
            &update.table,
            def,
            &new_values,
            Some(&assigned_indices),
        )?;
        parent_foreign_key_actions(pager, &update.table, def, &after_before, Some(&new_values))?;

        if after {
            let new_image =
                RowImage::collated(columns.clone(), new_values, None, collations.clone());
            trigger::fire(
                pager,
                &update.table,
                TriggerTiming::After,
                &event,
                Some(&old_image),
                Some(&new_image),
            )?;
        }
    }
    finish(pager)
}

fn execute_delete_view(pager: &mut Pager, delete: &Delete) -> Result<()> {
    let event = TriggerEvent::Delete;
    if !trigger::has(pager, &delete.table, TriggerTiming::InsteadOf, &event)? {
        return Err(cannot_modify_view(&delete.table));
    }
    let columns = view_columns(pager, &delete.table)?;
    let rows = execute_select(
        pager,
        &view_select(&delete.table, delete.filter.as_ref(), false),
    )?
    .rows;
    for row in rows {
        let old_image = RowImage::new(columns.clone(), row, None);
        trigger::fire(
            pager,
            &delete.table,
            TriggerTiming::InsteadOf,
            &event,
            Some(&old_image),
            None,
        )?;
    }
    finish(pager)
}

fn execute_update_view(pager: &mut Pager, update: &Update) -> Result<()> {
    let assigned: Vec<String> = update
        .assignments
        .iter()
        .map(|(column, _)| column.clone())
        .collect();
    let event = TriggerEvent::Update(&assigned);
    if !trigger::has(pager, &update.table, TriggerTiming::InsteadOf, &event)? {
        return Err(cannot_modify_view(&update.table));
    }
    let columns = view_columns(pager, &update.table)?;
    for (column, _) in &update.assignments {
        if !columns
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(column))
        {
            return Err(Error::NoSuchColumn(column.clone()));
        }
    }
    let collations = vec![Collation::Binary; columns.len()];
    let affinities = vec![Affinity::Blob; columns.len()];
    let rows = execute_select(
        pager,
        &view_select(&update.table, update.filter.as_ref(), false),
    )?
    .rows;
    for row in rows {
        let old_image = RowImage::new(columns.clone(), row.clone(), None);
        let mut new_values = row.clone();
        {
            let scope = [TableRow {
                name: &update.table,
                columns: &columns,
                values: &row,
                collations: &collations,
                affinities: &affinities,
                rowid: None,
                hidden: &[],
                merged: Vec::new(),
            }];
            let context = RowContext::new(&scope);
            for (column, expr) in &update.assignments {
                let index = columns
                    .iter()
                    .position(|candidate| candidate.eq_ignore_ascii_case(column))
                    .ok_or_else(|| Error::NoSuchColumn(column.clone()))?;
                let mut hooks = ExecutorHooks { pager: &mut *pager };
                new_values[index] = eval::eval_with(expr, &context, &mut hooks)?;
            }
        }
        let new_image = RowImage::new(columns.clone(), new_values, None);
        trigger::fire(
            pager,
            &update.table,
            TriggerTiming::InsteadOf,
            &event,
            Some(&old_image),
            Some(&new_image),
        )?;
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

/// Rejects WITHOUT ROWID primary keys the current key comparison cannot
/// represent faithfully.
fn validate_without_rowid_primary_key(table: &str, def: &TableDef) -> Result<()> {
    if def.primary_key.is_empty() {
        return Err(Error::Constraint(format!(
            "PRIMARY KEY missing on table {table}"
        )));
    }
    let mut seen: Vec<usize> = Vec::new();
    for pk in &def.primary_key {
        // A repeated column with a different collation would need more than
        // one record field, which the layout does not model yet.
        if seen.contains(&pk.column) {
            return Err(Error::Unsupported(
                "repeated primary key columns on WITHOUT ROWID tables",
            ));
        }
        seen.push(pk.column);
    }
    Ok(())
}

fn execute_create_table(pager: &mut Pager, create: &CreateTable) -> Result<()> {
    ensure_writable_schema(pager, create.schema.as_deref())?;
    if create.def.without_rowid {
        validate_without_rowid_primary_key(&create.name, &create.def)?;
    }
    if create.name.to_ascii_lowercase().starts_with("sqlite_") {
        return Err(Error::Constraint(format!(
            "object name reserved for internal use: {}",
            create.name
        )));
    }
    let entries = schema::load(pager)?;
    if let Some(existing) = entries
        .iter()
        .find(|entry| entry.kind != "trigger" && entry.name.eq_ignore_ascii_case(&create.name))
    {
        if create.if_not_exists {
            return Ok(());
        }
        return Err(Error::Constraint(match existing.kind.as_str() {
            "view" => format!("view {} already exists", create.name),
            "index" => format!("there is already an index named {}", create.name),
            _ => format!("table {} already exists", create.name),
        }));
    }

    let root_kind = if create.def.without_rowid {
        btree_write::TreeKind::Index
    } else {
        btree_write::TreeKind::Table
    };
    let root = btree_write::create_empty_tree(pager, root_kind)?;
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
    for (number, auto) in create.def.auto_indexes.iter().enumerate() {
        // The primary key of a WITHOUT ROWID table is the table b-tree
        // itself, so it gets no separate automatic index. UNIQUE
        // constraints keep their SQLite numbering, which counts the
        // primary key position.
        if create.def.without_rowid && auto.origin == IndexOrigin::PrimaryKey {
            continue;
        }
        let index_root = btree_write::create_empty_tree(pager, btree_write::TreeKind::Index)?;
        let index_rowid = max_rowid(pager, 1)?
            .checked_add(1)
            .ok_or_else(|| Error::Constraint("schema rowid overflow".to_owned()))?;
        let payload = record::encode(&[
            Value::Text("index".to_owned()),
            Value::Text(format!("sqlite_autoindex_{}_{}", create.name, number + 1)),
            Value::Text(create.name.clone()),
            Value::Integer(i64::from(index_root)),
            Value::Null,
        ]);
        BtreeWriter::table(pager, 1).insert_row(index_rowid, &payload)?;
    }
    if create.def.autoincrement {
        sequence::ensure_table(pager)?;
    }
    pager.set_schema_format(4)?;
    pager.bump_schema_cookie();
    finish(pager)
}

/// Runs the implicit `DELETE FROM` SQLite performs before dropping a table
/// that other tables reference, when foreign keys are enforced.
fn delete_referencing_rows_before_drop(
    pager: &mut Pager,
    entries: &[schema::SchemaEntry],
    target: &str,
) -> Result<()> {
    if !pager.foreign_keys() {
        return Ok(());
    }
    let mut referenced = false;
    for entry in entries.iter().filter(|entry| entry.kind == "table") {
        let Some(def) = pager.table_def(&entry.name)? else {
            continue;
        };
        if def
            .foreign_keys
            .iter()
            .any(|fk| fk.parent_table.eq_ignore_ascii_case(target))
        {
            referenced = true;
            break;
        }
    }
    if !referenced {
        return Ok(());
    }
    let delete = Delete {
        table: target.to_owned(),
        schema: None,
        filter: None,
        returning: Vec::new(),
    };
    execute_delete(pager, &delete)?;
    // The implicit DELETE is its own statement for immediate constraints,
    // before the table disappears from the schema.
    finish_statement_foreign_keys(pager)
}

fn execute_drop_table(pager: &mut Pager, drop_table: &DropTable) -> Result<()> {
    ensure_writable_schema(pager, drop_table.schema.as_deref())?;
    let entries = schema::load(pager)?;
    let exists = entries
        .iter()
        .any(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(&drop_table.name));
    if !exists {
        if entries
            .iter()
            .any(|entry| entry.kind == "view" && entry.name.eq_ignore_ascii_case(&drop_table.name))
        {
            return Err(Error::Message(format!(
                "use DROP VIEW to delete view {}",
                drop_table.name
            )));
        }
        return if drop_table.if_exists {
            Ok(())
        } else {
            Err(Error::TableNotFound(drop_table.name.clone()))
        };
    }
    if drop_table.name.eq_ignore_ascii_case(sequence::TABLE) {
        return Err(Error::Constraint(
            "table sqlite_sequence may not be dropped".to_owned(),
        ));
    }

    // Read the schema before touching any pages, then free the dropped
    // objects and rebuild the schema b-tree from the remaining rows.
    let target_entry = entries
        .iter()
        .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(&drop_table.name));
    // `sqlite_sequence` rows are keyed by the canonical schema name.
    let target = target_entry.map_or_else(|| drop_table.name.clone(), |entry| entry.name.clone());
    let target_is_autoincrement = target_entry
        .and_then(|entry| entry.sql.as_deref())
        .and_then(|sql| parser::parse_table_def(sql).ok())
        .is_some_and(|def| def.autoincrement);
    delete_referencing_rows_before_drop(pager, &entries, &target)?;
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
    if target_is_autoincrement {
        sequence::delete_rows_for(pager, &target)?;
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

fn execute_alter_table(pager: &mut Pager, alter_table: &AlterTable) -> Result<()> {
    ensure_writable_schema(pager, alter_table.schema.as_deref())?;
    let entries = schema::load(pager)?;
    let Some(entry) = entries
        .iter()
        .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(&alter_table.table))
        .cloned()
    else {
        if entries.iter().any(|entry| {
            entry.kind == "view" && entry.name.eq_ignore_ascii_case(&alter_table.table)
        }) {
            return Err(match &alter_table.action {
                AlterTableAction::RenameTo(_) => {
                    Error::Message(format!("view {} may not be altered", alter_table.table))
                }
                AlterTableAction::AddColumn(_) => {
                    Error::Message("Cannot add a column to a view".to_owned())
                }
                AlterTableAction::DropColumn(_) => Error::Message(format!(
                    "cannot drop column from view \"{}\"",
                    alter_table.table
                )),
                AlterTableAction::RenameColumn { .. } => Error::Message(format!(
                    "cannot rename columns of view \"{}\"",
                    alter_table.table
                )),
            });
        }
        return Err(Error::TableNotFound(alter_table.table.clone()));
    };
    if entry.name.to_ascii_lowercase().starts_with("sqlite_") {
        return Err(Error::Message(format!(
            "table {} may not be altered",
            entry.name
        )));
    }
    let def = pager
        .table_def(&entry.name)?
        .ok_or(Error::Unsupported("virtual tables"))?;
    match &alter_table.action {
        AlterTableAction::RenameTo(new) => alter_rename_table(pager, &entry, new),
        AlterTableAction::AddColumn(definition) => {
            alter_add_column(pager, &entry, &def, definition)
        }
        AlterTableAction::DropColumn(column) => alter_drop_column(pager, &entry, &def, column),
        AlterTableAction::RenameColumn {
            old,
            new,
            new_quoted,
        } => alter_rename_column(pager, &entry, &def, old, new, *new_quoted),
    }
}

/// Rebuilds `sqlite_schema` after transforming its rows.
fn rewrite_schema_rows<F>(pager: &mut Pager, mut transform: F) -> Result<()>
where
    F: FnMut(&mut Vec<Value>) -> Result<()>,
{
    let mut rows = table::scan(pager, 1)?;
    for (_, values) in &mut rows {
        transform(values)?;
    }
    free::free_children(pager, 1)?;
    let mut writer = BtreeWriter::table(pager, 1);
    writer.reset()?;
    for (rowid, values) in rows {
        writer.insert_row(rowid, &record::encode(&values))?;
    }
    Ok(())
}

fn set_schema_text(values: &mut [Value], index: usize, text: String) {
    if let Some(slot) = values.get_mut(index) {
        *slot = Value::Text(text);
    }
}

fn schema_sql(values: &[Value]) -> Option<String> {
    match values.get(4) {
        Some(Value::Text(sql)) => Some(sql.clone()),
        _ => None,
    }
}

fn rename_autoindex(name: &str, old: &str, new: &str) -> String {
    let lower = name.to_ascii_lowercase();
    let prefix = "sqlite_autoindex_";
    if !lower.starts_with(prefix) {
        return name.to_owned();
    }
    let rest = &name[prefix.len()..];
    if let Some((table, suffix)) = rest.rsplit_once('_')
        && table.eq_ignore_ascii_case(old)
    {
        return format!("sqlite_autoindex_{new}_{suffix}");
    }
    name.to_owned()
}

fn alter_rename_table(pager: &mut Pager, entry: &schema::SchemaEntry, new: &str) -> Result<()> {
    let entries = schema::load(pager)?;
    if new.to_ascii_lowercase().starts_with("sqlite_") {
        return Err(Error::Constraint(format!(
            "object name reserved for internal use: {new}"
        )));
    }
    if entries
        .iter()
        .any(|existing| existing.name.eq_ignore_ascii_case(new))
    {
        return Err(Error::Message(format!(
            "there is already another table or index with this name: {new}"
        )));
    }
    let old = entry.name.clone();
    rewrite_schema_rows(pager, |values| {
        let kind = schema_text(values, 0)?;
        let name = schema_text(values, 1)?;
        let table_name = schema_text(values, 2)?;
        let sql = schema_sql(values);
        let mut new_name = name.clone();
        let mut new_table_name = table_name.clone();
        let mut new_sql = sql.clone();
        if kind == "table" && name.eq_ignore_ascii_case(&old) {
            new.clone_into(&mut new_name);
            new.clone_into(&mut new_table_name);
            if let Some(sql) = &sql {
                new_sql = Some(alter::rename_table_in_table(sql, new)?);
            }
        } else if kind == "index" && table_name.eq_ignore_ascii_case(&old) {
            new.clone_into(&mut new_table_name);
            new_name = rename_autoindex(&name, &old, new);
            if let Some(sql) = &sql {
                new_sql = Some(alter::rename_table_in_index(sql, &old, new)?);
            }
        } else if kind == "trigger" {
            if table_name.eq_ignore_ascii_case(&old) {
                new.clone_into(&mut new_table_name);
            }
            if let Some(sql) = &sql {
                new_sql = Some(alter::rename_table_in_view_trigger(sql, &old, new, &name)?);
            }
        } else if kind == "view"
            && let Some(sql) = &sql
        {
            new_sql = Some(alter::rename_table_in_view_trigger(sql, &old, new, &name)?);
        } else if kind == "table"
            && let Some(sql) = &sql
        {
            new_sql = Some(alter::rename_table_references(sql, &old, new)?);
        }
        set_schema_text(values, 1, new_name);
        set_schema_text(values, 2, new_table_name);
        if let Some(sql) = new_sql {
            set_schema_text(values, 4, sql);
        }
        Ok(())
    })?;
    sequence::rename_rows_for(pager, &old, new)?;
    pager.bump_schema_cookie();
    finish(pager)
}

/// Whether an expression is a constant SQLite can evaluate for a default.
fn is_constant_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(_) | Expr::TriggerValue { .. } => true,
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => is_constant_expr(expr),
        Expr::Binary { left, right, .. } => is_constant_expr(left) && is_constant_expr(right),
        Expr::Between {
            expr, low, high, ..
        } => is_constant_expr(expr) && is_constant_expr(low) && is_constant_expr(high),
        Expr::InList { expr, list, .. } => {
            is_constant_expr(expr) && list.iter().all(is_constant_expr)
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            is_constant_expr(expr)
                && is_constant_expr(pattern)
                && escape.as_deref().is_none_or(is_constant_expr)
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            base.as_deref().is_none_or(is_constant_expr)
                && whens
                    .iter()
                    .all(|(when, then)| is_constant_expr(when) && is_constant_expr(then))
                && else_expr.as_deref().is_none_or(is_constant_expr)
        }
        _ => false,
    }
}

#[allow(clippy::too_many_lines)]
fn alter_add_column(
    pager: &mut Pager,
    entry: &schema::SchemaEntry,
    def: &TableDef,
    definition: &str,
) -> Result<()> {
    if def.without_rowid {
        return Err(Error::Unsupported(
            "ALTER TABLE ADD COLUMN on WITHOUT ROWID",
        ));
    }
    let sql = entry
        .sql
        .as_deref()
        .ok_or(Error::Unsupported("ALTER TABLE without stored SQL"))?;
    let mut synthetic = String::from("CREATE TABLE x(");
    for (position, column) in def.columns.iter().enumerate() {
        if position > 0 {
            synthetic.push(',');
        }
        synthetic.push_str(&alter::quote_ident(&column.name));
    }
    if !def.columns.is_empty() {
        synthetic.push(',');
    }
    synthetic.push_str(definition);
    synthetic.push(')');
    let added = match parser::parse_table_def(&synthetic) {
        Ok(added) => added,
        Err(err) => {
            let message = err.to_string();
            let schema_level = matches!(err, Error::NoSuchColumn(_))
                || [
                    "non-deterministic functions prohibited",
                    "subqueries prohibited",
                    "misuse of aggregate function",
                    "misuse of window function",
                    "parameters prohibited",
                    "the \".\" operator prohibited",
                    "generated column loop",
                ]
                .iter()
                .any(|prefix| message.starts_with(prefix));
            if schema_level {
                return Err(Error::Message(format!(
                    "error in table {} after add column: {message}",
                    entry.name
                )));
            }
            return Err(err);
        }
    };
    let index = def.columns.len();
    if added.columns.len() != index + 1 {
        return Err(Error::Message("near \",\": syntax error".to_owned()));
    }
    let Some(new_column) = added.columns.get(index) else {
        return Err(Error::Message("expected a column definition".to_owned()));
    };
    if def
        .columns
        .iter()
        .any(|column| column.name.eq_ignore_ascii_case(&new_column.name))
    {
        return Err(Error::Message(format!(
            "duplicate column name: {}",
            new_column.name
        )));
    }
    if def.strict {
        match new_column.type_name.as_deref() {
            None => {
                return Err(Error::Message(format!(
                    "error in table {} after add column: missing datatype for {}.{}",
                    entry.name, entry.name, new_column.name
                )));
            }
            Some(type_name) if !parser::strict_type_name(type_name) => {
                return Err(Error::Message(format!(
                    "error in table {} after add column: unknown datatype for {}.{}: \"{type_name}\"",
                    entry.name, entry.name, new_column.name
                )));
            }
            Some(_) => {}
        }
    }
    if !added.primary_key.is_empty()
        || new_column.rowid_alias
        || added
            .auto_indexes
            .iter()
            .any(|auto| auto.origin == IndexOrigin::PrimaryKey)
    {
        return Err(Error::Message("Cannot add a PRIMARY KEY column".to_owned()));
    }
    if added
        .auto_indexes
        .iter()
        .any(|auto| auto.origin == IndexOrigin::Unique)
    {
        return Err(Error::Message("Cannot add a UNIQUE column".to_owned()));
    }

    let has_rows = !table::scan(pager, entry.root_page)?.is_empty();
    if has_rows
        && matches!(
            new_column.generated,
            Some(GeneratedColumn {
                kind: GeneratedKind::Stored,
                ..
            })
        )
    {
        return Err(Error::Message("cannot add a STORED column".to_owned()));
    }
    let default_expr = added
        .defaults
        .iter()
        .find(|(column, _)| *column == index)
        .map(|(_, expr)| expr);
    if has_rows
        && let Some(expr) = default_expr
        && !is_constant_expr(expr)
    {
        return Err(Error::Message(
            "Cannot add a column with non-constant default".to_owned(),
        ));
    }
    let default_value = default_expr.map(eval_constant).transpose()?;
    if has_rows
        && added.not_null.contains(&index)
        && default_value.as_ref().is_none_or(Value::is_null)
    {
        return Err(Error::Message(
            "Cannot add a NOT NULL column with default value NULL".to_owned(),
        ));
    }

    if !added.checks.is_empty() {
        let mut combined = def.clone();
        combined.columns.push(new_column.clone());
        for (column, expr) in &added.defaults {
            combined.defaults.push((*column, expr.clone()));
        }
        for column in &added.not_null {
            combined.not_null.push(*column);
        }
        combined.checks.extend(added.checks.iter().cloned());
        let combined_affinities = column_affinities(&combined);
        let new_value = default_value
            .clone()
            .unwrap_or(Value::Null)
            .apply_affinity(combined_affinities[index]);
        for (rowid, fields) in table::scan(pager, entry.root_page)? {
            let mut values = decode_row(def, &fields, Some(rowid))?;
            values.push(new_value.clone());
            check_constraints(&entry.name, &combined, &values, Some(rowid))?;
        }
    }

    let new_sql = alter::add_column(sql, definition)?;
    rewrite_schema_rows(pager, |values| {
        if schema_text(values, 0)? == "table"
            && schema_text(values, 1)?.eq_ignore_ascii_case(&entry.name)
        {
            set_schema_text(values, 4, new_sql.clone());
        }
        Ok(())
    })?;
    pager.bump_schema_cookie();
    finish(pager)
}

fn rowid_shadow_name(name: &str) -> bool {
    ["rowid", "_rowid_", "oid"]
        .iter()
        .any(|candidate| name.eq_ignore_ascii_case(candidate))
}

fn alter_rename_column(
    pager: &mut Pager,
    entry: &schema::SchemaEntry,
    def: &TableDef,
    old: &str,
    new: &str,
    new_quoted: bool,
) -> Result<()> {
    let Some(index) = def
        .columns
        .iter()
        .position(|column| column.name.eq_ignore_ascii_case(old))
    else {
        return Err(Error::Message(format!("no such column: \"{old}\"")));
    };
    if def.columns[index].rowid_alias {
        return Err(Error::Message(format!(
            "cannot rename from rowid alias: {old}"
        )));
    }
    if rowid_shadow_name(new) {
        return Err(Error::Message(format!(
            "cannot rename to rowid alias: {new}"
        )));
    }
    if def
        .columns
        .iter()
        .enumerate()
        .any(|(other, column)| other != index && column.name.eq_ignore_ascii_case(new))
    {
        return Err(Error::Message(format!("duplicate column name: {new}")));
    }
    let sql = entry
        .sql
        .as_deref()
        .ok_or(Error::Unsupported("ALTER TABLE without stored SQL"))?;
    let table_sql = alter::rename_column_in_table(sql, old, new, new_quoted)?;
    rewrite_schema_rows(pager, |values| {
        let kind = schema_text(values, 0)?;
        let name = schema_text(values, 1)?;
        let table_name = schema_text(values, 2)?;
        if kind == "table" && name.eq_ignore_ascii_case(&entry.name) {
            set_schema_text(values, 4, table_sql.clone());
        } else if kind == "index" && table_name.eq_ignore_ascii_case(&entry.name) {
            if let Some(sql) = schema_sql(values) {
                set_schema_text(
                    values,
                    4,
                    alter::rename_column_in_index(&sql, old, new, new_quoted)?,
                );
            }
        } else if matches!(kind.as_str(), "view" | "trigger")
            && let Some(sql) = schema_sql(values)
        {
            set_schema_text(
                values,
                4,
                alter::rename_column_in_view_trigger(&sql, old, new, new_quoted, &name)?,
            );
        }
        Ok(())
    })?;
    pager.bump_schema_cookie();
    finish(pager)
}

fn expr_mentions_column(expr: &Expr, name: &str) -> bool {
    match expr {
        Expr::Column { name: column, .. } => column.eq_ignore_ascii_case(name),
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => expr_mentions_column(expr, name),
        Expr::Binary { left, right, .. } => {
            expr_mentions_column(left, name) || expr_mentions_column(right, name)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            expr_mentions_column(expr, name)
                || expr_mentions_column(low, name)
                || expr_mentions_column(high, name)
        }
        Expr::InList { expr, list, .. } => {
            expr_mentions_column(expr, name)
                || list.iter().any(|item| expr_mentions_column(item, name))
        }
        Expr::Function { args, .. } => args.iter().any(|arg| expr_mentions_column(arg, name)),
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            expr_mentions_column(expr, name)
                || expr_mentions_column(pattern, name)
                || escape
                    .as_deref()
                    .is_some_and(|escape| expr_mentions_column(escape, name))
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            base.as_deref()
                .is_some_and(|base| expr_mentions_column(base, name))
                || whens.iter().any(|(when, then)| {
                    expr_mentions_column(when, name) || expr_mentions_column(then, name)
                })
                || else_expr
                    .as_deref()
                    .is_some_and(|else_expr| expr_mentions_column(else_expr, name))
        }
        _ => false,
    }
}

#[allow(clippy::too_many_lines)]
fn alter_drop_column(
    pager: &mut Pager,
    entry: &schema::SchemaEntry,
    def: &TableDef,
    column: &str,
) -> Result<()> {
    let Some(index) = def
        .columns
        .iter()
        .position(|candidate| candidate.name.eq_ignore_ascii_case(column))
    else {
        return Err(Error::Message(format!("no such column: \"{column}\"")));
    };
    if def.columns[index].rowid_alias {
        return Err(Error::Message(format!("cannot drop rowid alias: {column}")));
    }
    let is_primary_key = def.primary_key.iter().any(|pk| pk.column == index)
        || def.auto_indexes.iter().any(|auto| {
            auto.origin == IndexOrigin::PrimaryKey
                && auto.columns.iter().any(|pk| pk.column == index)
        });
    if is_primary_key {
        return Err(Error::Message(format!(
            "cannot drop PRIMARY KEY column: \"{column}\""
        )));
    }
    if def.columns.len() <= 1 {
        return Err(Error::Message(format!(
            "cannot drop column \"{column}\": no other columns exist"
        )));
    }
    if def.without_rowid {
        return Err(Error::Unsupported(
            "ALTER TABLE DROP COLUMN on WITHOUT ROWID",
        ));
    }
    let sql = entry
        .sql
        .as_deref()
        .ok_or(Error::Unsupported("ALTER TABLE without stored SQL"))?;
    if alter::column_has_unique(sql, column)? {
        return Err(Error::Message(format!(
            "cannot drop UNIQUE column: \"{column}\""
        )));
    }
    let new_sql = alter::drop_column(sql, column)?;

    match parser::parse_table_def(&new_sql) {
        Err(Error::NoSuchColumn(missing)) => {
            return Err(Error::Message(format!(
                "error in table {} after drop column: no such column: {missing}",
                entry.name
            )));
        }
        Err(_) => {
            return Err(Error::Message(format!(
                "error in table {} after drop column",
                entry.name
            )));
        }
        Ok(rewritten) => {
            if rewritten
                .checks
                .iter()
                .any(|check| expr_mentions_column(check, column))
            {
                return Err(Error::Message(format!(
                    "error in table {} after drop column: no such column: {column}",
                    entry.name
                )));
            }
        }
    }

    let entries = schema::load(pager)?;
    for existing in entries.iter() {
        if existing.kind == "index"
            && existing.table_name.eq_ignore_ascii_case(&entry.name)
            && let Some(index_sql) = &existing.sql
            && let Ok(create) = parser::parse_index_def(index_sql)
            && create
                .columns
                .iter()
                .any(|term| term.name.eq_ignore_ascii_case(column))
        {
            return Err(Error::Message(format!(
                "error in index {} after drop column: no such column: {column}",
                existing.name
            )));
        }
    }
    for existing in entries.iter() {
        if matches!(existing.kind.as_str(), "view" | "trigger")
            && let Some(object_sql) = &existing.sql
            && alter::references_identifier(object_sql, column, &existing.name)
        {
            return Err(Error::Message(format!(
                "error in {} {} after drop column: no such column: {column}",
                existing.kind, existing.name
            )));
        }
    }

    let mut rows = table::scan(pager, entry.root_page)?;
    let rewritten_def = parser::parse_table_def(&new_sql).ok();
    let mut rewritten_rows = Vec::with_capacity(rows.len());
    for (rowid, fields) in rows.drain(..) {
        let mut values = decode_row(def, &fields, Some(rowid))?;
        if index < values.len() {
            values.remove(index);
        }
        rewritten_rows.push((rowid, values));
    }
    free::free_children(pager, entry.root_page)?;
    {
        let mut writer = BtreeWriter::table(pager, entry.root_page);
        writer.reset()?;
        for (rowid, values) in rewritten_rows {
            let payload = match &rewritten_def {
                Some(new_def) => encode_stored(new_def, &values),
                None => record::encode(&values),
            };
            writer.insert_row(rowid, &payload)?;
        }
    }

    rewrite_schema_rows(pager, |values| {
        if schema_text(values, 0)? == "table"
            && schema_text(values, 1)?.eq_ignore_ascii_case(&entry.name)
        {
            set_schema_text(values, 4, new_sql.clone());
        }
        Ok(())
    })?;
    pager.bump_schema_cookie();
    finish(pager)
}

fn execute_drop_view(pager: &mut Pager, drop_view: &DropView) -> Result<()> {
    ensure_writable_schema(pager, drop_view.schema.as_deref())?;
    let entries = schema::load(pager)?;
    let Some(target) = entries
        .iter()
        .find(|entry| entry.kind == "view" && entry.name.eq_ignore_ascii_case(&drop_view.name))
    else {
        if entries
            .iter()
            .any(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(&drop_view.name))
        {
            return Err(Error::Message(format!(
                "use DROP TABLE to delete table {}",
                drop_view.name
            )));
        }
        return if drop_view.if_exists {
            Ok(())
        } else {
            Err(Error::Message(format!("no such view: {}", drop_view.name)))
        };
    };
    let target_name = target.name.clone();

    let schema_rows = table::scan(pager, 1)?;
    let mut kept = Vec::with_capacity(schema_rows.len());
    for (rowid, values) in schema_rows {
        let kind = schema_text(&values, 0)?;
        let name = schema_text(&values, 1)?;
        let table_name = schema_text(&values, 2)?;
        let is_target = kind == "view" && name.eq_ignore_ascii_case(&target_name);
        let belongs_to_target = kind == "trigger" && table_name.eq_ignore_ascii_case(&target_name);
        if !is_target && !belongs_to_target {
            kept.push((rowid, values));
        }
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

fn execute_create_view(pager: &mut Pager, create: &CreateView) -> Result<()> {
    ensure_writable_schema(pager, create.schema.as_deref())?;
    if create.name.to_ascii_lowercase().starts_with("sqlite_") {
        return Err(Error::Constraint(format!(
            "object name reserved for internal use: {}",
            create.name
        )));
    }
    let entries = schema::load(pager)?;
    if let Some(existing) = entries
        .iter()
        .find(|entry| entry.kind != "trigger" && entry.name.eq_ignore_ascii_case(&create.name))
    {
        if create.if_not_exists {
            return Ok(());
        }
        return Err(Error::Constraint(match existing.kind.as_str() {
            "view" => format!("view {} already exists", create.name),
            "index" => format!("there is already an index named {}", create.name),
            _ => format!("table {} already exists", create.name),
        }));
    }

    let schema_rowid = max_rowid(pager, 1)?
        .checked_add(1)
        .ok_or_else(|| Error::Constraint("schema rowid overflow".to_owned()))?;
    let payload = record::encode(&[
        Value::Text("view".to_owned()),
        Value::Text(create.name.clone()),
        Value::Text(create.name.clone()),
        Value::Integer(0),
        Value::Text(create.sql.clone()),
    ]);
    BtreeWriter::table(pager, 1).insert_row(schema_rowid, &payload)?;
    pager.bump_schema_cookie();
    finish(pager)
}

fn execute_create_trigger(pager: &mut Pager, create: &CreateTrigger) -> Result<()> {
    ensure_writable_schema(pager, create.schema.as_deref())?;
    ensure_writable_schema(pager, create.table_schema.as_deref())?;
    if create.name.to_ascii_lowercase().starts_with("sqlite_") {
        return Err(Error::Constraint(format!(
            "object name reserved for internal use: {}",
            create.name
        )));
    }
    let entries = schema::load(pager)?;
    if entries
        .iter()
        .any(|entry| entry.kind == "trigger" && entry.name.eq_ignore_ascii_case(&create.name))
    {
        if create.if_not_exists {
            return Ok(());
        }
        return Err(Error::Message(format!(
            "trigger {} already exists",
            create.name
        )));
    }
    let Some(target) = entries.iter().find(|entry| {
        matches!(entry.kind.as_str(), "table" | "view")
            && entry.name.eq_ignore_ascii_case(&create.table)
    }) else {
        return Err(Error::TableNotFound(create.table.clone()));
    };
    if target.name.to_ascii_lowercase().starts_with("sqlite_") {
        return Err(Error::Message(
            "cannot create trigger on system table".to_owned(),
        ));
    }
    match create.timing {
        TriggerTiming::InsteadOf if target.kind == "table" => {
            return Err(Error::Message(format!(
                "cannot create INSTEAD OF trigger on table: {}",
                create.table
            )));
        }
        TriggerTiming::Before | TriggerTiming::After if target.kind == "view" => {
            return Err(Error::Message(format!(
                "cannot create {} trigger on view: {}",
                create.timing.name(),
                create.table
            )));
        }
        _ => {}
    }

    let schema_rowid = max_rowid(pager, 1)?
        .checked_add(1)
        .ok_or_else(|| Error::Constraint("schema rowid overflow".to_owned()))?;
    let payload = record::encode(&[
        Value::Text("trigger".to_owned()),
        Value::Text(create.name.clone()),
        Value::Text(create.table.clone()),
        Value::Integer(0),
        Value::Text(create.sql.clone()),
    ]);
    BtreeWriter::table(pager, 1).insert_row(schema_rowid, &payload)?;
    pager.bump_schema_cookie();
    finish(pager)
}

fn execute_drop_trigger(pager: &mut Pager, drop_trigger: &DropTrigger) -> Result<()> {
    ensure_writable_schema(pager, drop_trigger.schema.as_deref())?;
    let entries = schema::load(pager)?;
    if !entries
        .iter()
        .any(|entry| entry.kind == "trigger" && entry.name.eq_ignore_ascii_case(&drop_trigger.name))
    {
        return if drop_trigger.if_exists {
            Ok(())
        } else {
            Err(Error::Message(format!(
                "no such trigger: {}",
                drop_trigger.name
            )))
        };
    }

    let schema_rows = table::scan(pager, 1)?;
    let mut kept = Vec::with_capacity(schema_rows.len());
    for (rowid, values) in schema_rows {
        let kind = schema_text(&values, 0)?;
        let name = schema_text(&values, 1)?;
        if kind == "trigger" && name.eq_ignore_ascii_case(&drop_trigger.name) {
            continue;
        }
        kept.push((rowid, values));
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

fn execute_drop_index(pager: &mut Pager, drop_index: &DropIndex) -> Result<()> {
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
                drop_index.name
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

/// Column values with the rowid alias resolved to `rowid`.
fn image_values(values: &[Value], alias_index: Option<usize>, rowid: i64) -> Vec<Value> {
    let mut resolved = values.to_vec();
    if let Some(index) = alias_index
        && let Some(slot) = resolved.get_mut(index)
    {
        *slot = Value::Integer(rowid);
    }
    resolved
}

fn is_view(pager: &mut Pager, name: &str) -> Result<bool> {
    Ok(schema::load(pager)?
        .iter()
        .any(|entry| entry.kind == "view" && entry.name.eq_ignore_ascii_case(name)))
}

fn cannot_modify_view(name: &str) -> Error {
    Error::Message(format!("cannot modify {name} because it is a view"))
}

/// A query over a view, optionally filtered and with no rows.
fn view_select(view: &str, filter: Option<&Expr>, no_rows: bool) -> Select {
    Select {
        with: None,
        distinct: false,
        items: vec![SelectItem::Wildcard],
        from: vec![TableRef {
            source: TableSource::Table(view.to_owned()),
            schema: None,
            alias: None,
            join: JoinKind::Plain,
            natural: false,
            constraint: JoinConstraint::None,
            on: None,
            column_aliases: Vec::new(),
        }],
        filter: filter.cloned(),
        group_by: Vec::new(),
        having: None,
        window_defs: Vec::new(),
        order_by: Vec::new(),
        limit: no_rows.then_some(Expr::Literal(Literal::Integer(0))),
        offset: None,
    }
}

pub(crate) fn view_columns(pager: &mut Pager, view: &str) -> Result<Vec<String>> {
    Ok(execute_select(pager, &view_select(view, None, true))?.columns)
}

#[allow(clippy::too_many_lines)]
/// One uniqueness constraint an INSERT can collide with.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ConflictSource {
    /// The rowid or INTEGER PRIMARY KEY.
    Rowid,
    /// A unique index, by position in the loaded index list.
    Index(usize),
}

impl ConflictSource {
    fn message(
        self,
        table: &str,
        def: &TableDef,
        indexes: &[IndexInfo],
        alias_index: Option<usize>,
    ) -> String {
        match self {
            Self::Rowid => {
                let column = alias_index.map_or_else(
                    || "rowid".to_owned(),
                    |index| def.columns[index].name.clone(),
                );
                format!("UNIQUE constraint failed: {table}.{column}")
            }
            Self::Index(position) => {
                let columns: Vec<String> = indexes[position]
                    .column_indices
                    .iter()
                    .map(|&column| def.columns[column].name.clone())
                    .collect();
                let list = columns
                    .iter()
                    .map(|column| format!("{table}.{column}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("UNIQUE constraint failed: {list}")
            }
        }
    }
}

/// Finds the row stored under a unique index key, if any.
fn index_conflicting_row(
    pager: &mut Pager,
    root: u32,
    index: &IndexInfo,
    key: &[Value],
    def: &TableDef,
) -> Result<Option<(i64, Vec<Value>)>> {
    let mut cursor = IndexCursor::seek_with_key_info(pager, index.root, key, &index.key_info)?;
    while let Some(entry) = cursor.next_row() {
        let values = record::parse(&entry?)?;
        match index.key_info.compare_prefix(key, &values) {
            // The key sorts after this entry: keep scanning.
            Ordering::Greater => {}
            Ordering::Equal => {
                let rowid = match values.last() {
                    Some(Value::Integer(rowid)) => *rowid,
                    _ => return Err(Error::InvalidDatabase("index entry has no rowid")),
                };
                let fields = table::lookup(pager, root, rowid)?.ok_or(Error::InvalidDatabase(
                    "index entry points to a missing row",
                ))?;
                return Ok(Some((rowid, decode_row(def, &fields, Some(rowid))?)));
            }
            // The key sorts before this entry: it cannot appear later.
            Ordering::Less => return Ok(None),
        }
    }
    Ok(None)
}

/// Finds the row conflicting with `resolved` at one uniqueness constraint.
fn source_conflict(
    pager: &mut Pager,
    root: u32,
    source: ConflictSource,
    indexes: &[IndexInfo],
    resolved: &[Value],
    rowid: i64,
    def: &TableDef,
) -> Result<Option<(i64, Vec<Value>)>> {
    match source {
        ConflictSource::Rowid => match table::lookup(pager, root, rowid)? {
            Some(fields) => Ok(Some((rowid, decode_row(def, &fields, Some(rowid))?))),
            None => Ok(None),
        },
        ConflictSource::Index(position) => {
            let index = &indexes[position];
            let Some(key) = index_key(resolved, &index.column_indices) else {
                return Ok(None);
            };
            index_conflicting_row(pager, root, index, &key, def)
        }
    }
}

/// Resolves an UPSERT target to the constraint it names.
fn resolve_upsert_target(
    target: &UpsertTarget,
    def: &TableDef,
    indexes: &[IndexInfo],
    alias_index: Option<usize>,
) -> Result<ConflictSource> {
    let mut wanted: Vec<String> = target
        .columns
        .iter()
        .map(|column| column.to_ascii_lowercase())
        .collect();
    wanted.sort();
    // Duplicate columns never match a constraint.
    if wanted.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(Error::Message(
            "ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint".to_owned(),
        ));
    }
    if let Some(alias) = alias_index {
        let alias_name = def.columns[alias].name.to_ascii_lowercase();
        if wanted.len() == 1 && (wanted[0] == alias_name || wanted[0] == "rowid") {
            return Ok(ConflictSource::Rowid);
        }
    }
    for (position, index) in indexes.iter().enumerate() {
        if !index.unique {
            continue;
        }
        let mut columns: Vec<String> = index
            .column_indices
            .iter()
            .map(|&column| def.columns[column].name.to_ascii_lowercase())
            .collect();
        columns.sort();
        columns.dedup();
        if columns == wanted {
            return Ok(ConflictSource::Index(position));
        }
    }
    Err(Error::Message(
        "ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint".to_owned(),
    ))
}

/// The order in which uniqueness constraints are checked for one row.
fn conflict_sources(
    targets: &[Option<ConflictSource>],
    indexes: &[IndexInfo],
) -> Vec<ConflictSource> {
    let mut sources = Vec::new();
    for target in targets.iter().flatten() {
        if !sources.contains(target) {
            sources.push(*target);
        }
    }
    if !sources.contains(&ConflictSource::Rowid) {
        sources.push(ConflictSource::Rowid);
    }
    for position in (0..indexes.len()).rev() {
        if indexes[position].unique && !sources.contains(&ConflictSource::Index(position)) {
            sources.push(ConflictSource::Index(position));
        }
    }
    sources
}

/// The UPSERT clause matching a conflict, if one does.
fn matching_upsert<'a>(
    upserts: &'a [Upsert],
    targets: &[Option<ConflictSource>],
    source: ConflictSource,
) -> Option<&'a Upsert> {
    for (upsert, target) in upserts.iter().zip(targets) {
        match target {
            Some(target) if *target == source => return Some(upsert),
            None => return Some(upsert),
            _ => {}
        }
    }
    None
}

/// Deletes one row, firing DELETE triggers when `fire` is set.
///
/// Returns `false` when a BEFORE DELETE trigger raised `IGNORE`: the row is
/// then left alone and the caller reports the original UNIQUE error.
#[allow(clippy::too_many_arguments)]
fn replace_delete_row(
    pager: &mut Pager,
    table: &str,
    root: u32,
    indexes: &[IndexInfo],
    columns: &[String],
    rowid: i64,
    values: &[Value],
    alias_index: Option<usize>,
    fire: bool,
) -> Result<bool> {
    // Rows read straight from the table store the rowid alias as NULL.
    let resolved = image_values(values, alias_index, rowid);
    let old_image = RowImage::new(columns.to_vec(), resolved.clone(), Some(rowid))
        .with_alias_index(alias_index);
    let event = TriggerEvent::Delete;
    if fire
        && matches!(
            trigger::fire(
                pager,
                table,
                TriggerTiming::Before,
                &event,
                Some(&old_image),
                None,
            )?,
            TriggerOutcome::Ignore
        )
    {
        return Ok(false);
    }
    delete_index_entries(pager, indexes, &resolved, Some(rowid))?;
    BtreeWriter::table(pager, root).delete_row(rowid)?;
    if fire {
        trigger::fire(
            pager,
            table,
            TriggerTiming::After,
            &event,
            Some(&old_image),
            None,
        )?;
    }
    Ok(true)
}

/// Runs the `DO UPDATE` arm of an UPSERT. Returns the `RETURNING` row, if the
/// update happened.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn upsert_update(
    pager: &mut Pager,
    table: &str,
    def: &TableDef,
    root: u32,
    indexes: &[IndexInfo],
    existing_rowid: i64,
    existing_values: &[Value],
    excluded_values: &[Value],
    excluded_rowid: i64,
    assignments: &[(String, Expr)],
    filter: Option<&Expr>,
    returning: &[SelectItem],
) -> Result<Option<Vec<Value>>> {
    let columns: Vec<String> = def
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();
    let collations = column_collations(def)?;
    let affinities = column_affinities(def);
    let alias_index = def.columns.iter().position(|column| column.rowid_alias);
    let existing_resolved = image_values(existing_values, alias_index, existing_rowid);
    let excluded_hidden = vec![true; columns.len()];
    let scope = [
        TableRow {
            name: table,
            columns: &columns,
            values: &existing_resolved,
            collations: &collations,
            affinities: &affinities,
            rowid: Some(existing_rowid),
            hidden: &[],
            merged: Vec::new(),
        },
        TableRow {
            name: "excluded",
            columns: &columns,
            values: excluded_values,
            collations: &collations,
            affinities: &affinities,
            rowid: Some(excluded_rowid),
            hidden: &excluded_hidden,
            merged: Vec::new(),
        },
    ];
    let context = RowContext::new(&scope);
    if let Some(filter) = filter {
        let mut hooks = ExecutorHooks { pager: &mut *pager };
        if !eval::is_truthy(&eval::eval_with(filter, &context, &mut hooks)?) {
            return Ok(None);
        }
    }

    let mut new_values = existing_values.to_vec();
    let mut new_rowid = existing_rowid;
    for (column, expr) in assignments {
        let index = def
            .columns
            .iter()
            .position(|candidate| candidate.name.eq_ignore_ascii_case(column))
            .ok_or_else(|| Error::NoSuchColumn(column.clone()))?;
        if def.is_generated(index) {
            return Err(Error::Message(format!(
                "cannot UPDATE generated column \"{}\"",
                def.columns[index].name
            )));
        }
        let mut hooks = ExecutorHooks { pager: &mut *pager };
        let value = eval::eval_with(expr, &context, &mut hooks)?;
        if Some(index) == alias_index {
            match value.apply_affinity(Affinity::Integer) {
                Value::Integer(rowid) => new_rowid = rowid,
                _ => return Err(Error::Message("datatype mismatch".to_owned())),
            }
        } else {
            new_values[index] = value.apply_affinity(affinities[index]);
        }
    }
    if let Some(index) = alias_index {
        new_values[index] = Value::Null;
    }
    compute_generated(def, &mut new_values, Some(new_rowid), false)?;
    check_strict_types(table, def, &new_values)?;
    let resolved = image_values(&new_values, alias_index, new_rowid);

    let old_image = RowImage::collated(
        columns.clone(),
        existing_resolved.clone(),
        Some(existing_rowid),
        collations.clone(),
    )
    .with_alias_index(alias_index);
    let new_image = RowImage::collated(
        columns.clone(),
        resolved.clone(),
        Some(new_rowid),
        collations.clone(),
    )
    .with_alias_index(alias_index);
    let assigned: Vec<String> = assignments
        .iter()
        .map(|(column, _)| column.clone())
        .collect();
    let event = TriggerEvent::Update(&assigned);
    let before = trigger::has(pager, table, TriggerTiming::Before, &event)?;
    if before
        && matches!(
            trigger::fire(
                pager,
                table,
                TriggerTiming::Before,
                &event,
                Some(&old_image),
                Some(&new_image),
            )?,
            TriggerOutcome::Ignore
        )
    {
        return Ok(None);
    }

    let mut check_values = new_values.clone();
    if let Some(index) = alias_index {
        check_values[index] = Value::Integer(new_rowid);
    }
    check_constraints(table, def, &check_values, Some(new_rowid))?;
    if new_rowid != existing_rowid {
        check_rowid_conflict(pager, root, new_rowid, table, alias_index, def)?;
    }
    delete_index_entries(pager, indexes, &existing_resolved, Some(existing_rowid))?;
    check_index_conflicts(pager, indexes, &resolved, table, def)?;
    insert_index_entries(pager, indexes, &resolved, Some(new_rowid))?;
    BtreeWriter::table(pager, root).delete_row(existing_rowid)?;
    BtreeWriter::table(pager, root).insert_row(new_rowid, &encode_stored(def, &new_values))?;
    let assigned_indices: Vec<usize> = assignments
        .iter()
        .filter_map(|(column, _)| {
            def.columns
                .iter()
                .position(|candidate| candidate.name.eq_ignore_ascii_case(column))
        })
        .collect();
    check_child_foreign_keys(pager, table, def, &resolved, Some(&assigned_indices))?;
    parent_foreign_key_actions(pager, table, def, &existing_resolved, Some(&resolved))?;

    let returned = if returning.is_empty() {
        None
    } else {
        Some(eval_returning(
            pager,
            returning,
            table,
            &columns,
            &resolved,
            Some(new_rowid),
            &collations,
            &affinities,
        )?)
    };
    let after = trigger::has(pager, table, TriggerTiming::After, &event)?;
    if after {
        trigger::fire(
            pager,
            table,
            TriggerTiming::After,
            &event,
            Some(&old_image),
            Some(&new_image),
        )?;
    }
    Ok(returned)
}

#[allow(clippy::too_many_lines)]
fn execute_insert(pager: &mut Pager, insert: &Insert) -> Result<QueryResult> {
    ensure_writable_target(pager, insert.schema.as_deref(), &insert.table)?;
    if is_view(pager, &insert.table)? {
        execute_insert_view(pager, insert)?;
        return Ok(empty_result());
    }
    let (root, def, table_name) = load_table_for_write(pager, &insert.table)?;
    if def.without_rowid {
        execute_insert_without_rowid(pager, insert, root, &def, &table_name)?;
        return Ok(empty_result());
    }

    let target_indices: Vec<usize> = if matches!(insert.source, InsertSource::DefaultValues) {
        Vec::new()
    } else if insert.columns.is_empty() {
        (0..def.columns.len())
            .filter(|&index| !def.is_generated(index))
            .collect()
    } else {
        insert
            .columns
            .iter()
            .map(|name| {
                let index = def
                    .columns
                    .iter()
                    .position(|column| column.name.eq_ignore_ascii_case(name))
                    .ok_or_else(|| Error::NoSuchColumn(name.clone()))?;
                if def.is_generated(index) {
                    return Err(Error::Message(format!(
                        "cannot INSERT into generated column \"{}\"",
                        def.columns[index].name
                    )));
                }
                Ok(index)
            })
            .collect::<Result<_>>()?
    };
    let alias_index = def.columns.iter().position(|column| column.rowid_alias);
    let affinities = column_affinities(&def);
    let collations = column_collations(&def)?;
    let columns: Vec<String> = def
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();

    let mut allocator = RowidAllocator::new(pager, root, &def, &table_name)?;
    let indexes = load_indexes(pager, &table_name, &def)?;

    let targets: Vec<Option<ConflictSource>> = insert
        .upserts
        .iter()
        .map(|upsert| match &upsert.target {
            Some(target) => resolve_upsert_target(target, &def, &indexes, alias_index).map(Some),
            None => Ok(None),
        })
        .collect::<Result<_>>()?;
    let sources = conflict_sources(&targets, &indexes);
    let action = insert.conflict.unwrap_or(ConflictAction::Abort);

    let input_rows: Vec<Vec<Value>> = match &insert.source {
        InsertSource::Values(rows) => {
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let mut values = Vec::with_capacity(row.len());
                for expr in row {
                    values.push(eval_constant_query(pager, expr)?);
                }
                out.push(values);
            }
            out
        }
        InsertSource::Select(query) => execute_query(pager, query)?.rows,
        InsertSource::DefaultValues => vec![Vec::new()],
    };

    let event = TriggerEvent::Insert;
    let before = trigger::has(pager, &table_name, TriggerTiming::Before, &event)?;
    let after = trigger::has(pager, &table_name, TriggerTiming::After, &event)?;
    let mut returned = Vec::new();

    for row in &input_rows {
        if row.len() != target_indices.len() {
            return Err(Error::Message(if insert.columns.is_empty() {
                format!(
                    "table {table_name} has {} columns but {} values were supplied",
                    target_indices.len(),
                    row.len()
                )
            } else {
                format!("{} values for {} columns", row.len(), target_indices.len())
            }));
        }

        let mut values = default_values(&def)?;
        let mut explicit_rowid = None;
        for (value, &index) in row.iter().zip(&target_indices) {
            if Some(index) == alias_index {
                match value.apply_affinity(Affinity::Integer) {
                    Value::Null => {}
                    Value::Integer(rowid) => explicit_rowid = Some(rowid),
                    _ => return Err(Error::Message("datatype mismatch".to_owned())),
                }
                // The rowid alias is stored as NULL in the record.
            } else {
                values[index] = value.clone();
            }
        }

        for (index, value) in values.iter_mut().enumerate() {
            if Some(index) != alias_index {
                *value = value.apply_affinity(affinities[index]);
            }
        }

        // A BEFORE trigger sees -1 when the rowid is not known yet.
        let provisional = explicit_rowid.unwrap_or(-1);
        compute_generated(&def, &mut values, Some(provisional), false)?;
        // STRICT types are checked before BEFORE triggers, and cannot be
        // suppressed by a conflict clause.
        check_strict_types(&table_name, &def, &values)?;
        if before {
            let new_image = RowImage::collated(
                columns.clone(),
                image_values(&values, alias_index, provisional),
                Some(provisional),
                collations.clone(),
            )
            .with_alias_index(alias_index);
            if matches!(
                trigger::fire(
                    pager,
                    &table_name,
                    TriggerTiming::Before,
                    &event,
                    None,
                    Some(&new_image),
                )?,
                TriggerOutcome::Ignore
            ) {
                continue;
            }
            // Trigger programs may have inserted rows of their own.
            allocator.refresh(pager, root, &def, &table_name)?;
        }

        let rowid = if let Some(rowid) = explicit_rowid {
            allocator.explicit(rowid);
            rowid
        } else {
            let rowid = allocator.candidate()?;
            // AUTOINCREMENT burns the rowid even when the row is later
            // skipped by a conflict.
            if allocator.auto {
                allocator.commit(rowid);
            }
            rowid
        };
        // The rowid is known now: recompute generated columns that read it.
        compute_generated(&def, &mut values, Some(rowid), false)?;
        let resolved = image_values(&values, alias_index, rowid);

        // NOT NULL and CHECK: IGNORE skips, REPLACE still aborts.
        if let Err(err) = check_constraints(&table_name, &def, &resolved, Some(rowid)) {
            match action {
                ConflictAction::Ignore => continue,
                ConflictAction::Replace => return Err(err),
                other => {
                    // FAIL keeps the rows already written, but SQLite does
                    // not write sqlite_sequence for it.
                    return Err(as_conflict(err, other));
                }
            }
        }

        let mut inserted = false;
        loop {
            let mut hit = None;
            for source in &sources {
                if let Some((conflict_rowid, conflict_values)) =
                    source_conflict(pager, root, *source, &indexes, &resolved, rowid, &def)?
                {
                    hit = Some((*source, conflict_rowid, conflict_values));
                    break;
                }
            }
            let Some((source, conflict_rowid, conflict_values)) = hit else {
                BtreeWriter::table(pager, root).insert_row(rowid, &encode_stored(&def, &values))?;
                insert_index_entries(pager, &indexes, &resolved, Some(rowid))?;
                if explicit_rowid.is_none() && !allocator.auto {
                    allocator.commit(rowid);
                }
                inserted = true;
                break;
            };

            if let Some(upsert) = matching_upsert(&insert.upserts, &targets, source) {
                match &upsert.action {
                    UpsertAction::DoNothing => {}
                    UpsertAction::DoUpdate {
                        assignments,
                        filter,
                    } => {
                        if let Some(returned_row) = upsert_update(
                            pager,
                            &table_name,
                            &def,
                            root,
                            &indexes,
                            conflict_rowid,
                            &conflict_values,
                            &resolved,
                            rowid,
                            assignments,
                            filter.as_ref(),
                            &insert.returning,
                        )? {
                            returned.push(returned_row);
                        }
                    }
                }
                break;
            }

            match action {
                ConflictAction::Ignore => break,
                ConflictAction::Replace => {
                    let fire = pager.recursive_triggers();
                    if !replace_delete_row(
                        pager,
                        &table_name,
                        root,
                        &indexes,
                        &columns,
                        conflict_rowid,
                        &conflict_values,
                        alias_index,
                        fire,
                    )? {
                        let message = source.message(&table_name, &def, &indexes, alias_index);
                        return Err(Error::Constraint(message));
                    }
                    // Another constraint may now be free; re-check from the
                    // start so the delete order stays rowid then newest index.
                }
                other => {
                    let message = source.message(&table_name, &def, &indexes, alias_index);
                    return Err(Error::Conflict {
                        action: other,
                        message,
                    });
                }
            }
        }

        if inserted {
            check_child_foreign_keys(pager, &table_name, &def, &resolved, None)?;
            if !insert.returning.is_empty() {
                returned.push(eval_returning(
                    pager,
                    &insert.returning,
                    &table_name,
                    &columns,
                    &resolved,
                    Some(rowid),
                    &collations,
                    &affinities,
                )?);
            }
            if after {
                let new_image =
                    RowImage::collated(columns.clone(), resolved, Some(rowid), collations.clone())
                        .with_alias_index(alias_index);
                trigger::fire(
                    pager,
                    &table_name,
                    TriggerTiming::After,
                    &event,
                    None,
                    Some(&new_image),
                )?;
                // AFTER trigger programs may have inserted rows and raised the
                // sequence too.
                allocator.refresh(pager, root, &def, &table_name)?;
            }
        }
    }
    allocator.finish(pager)?;
    finish(pager)?;
    Ok(QueryResult {
        columns: returning_columns(&insert.returning, &columns),
        rows: returned,
    })
}

/// Turns a constraint error into one carrying a conflict action.
fn as_conflict(err: Error, action: ConflictAction) -> Error {
    match err {
        Error::Constraint(message) => Error::Conflict { action, message },
        other => other,
    }
}

/// An empty statement result.
fn empty_result() -> QueryResult {
    QueryResult {
        columns: Vec::new(),
        rows: Vec::new(),
    }
}

/// Output column names for a RETURNING list.
fn returning_columns(items: &[SelectItem], columns: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for item in items {
        match item {
            SelectItem::Wildcard => out.extend(columns.iter().cloned()),
            SelectItem::Expr { expr, alias } => {
                out.push(alias.clone().unwrap_or_else(|| output_name(expr)));
            }
        }
    }
    out
}

/// Evaluates a RETURNING list against one changed row.
#[allow(clippy::too_many_arguments)]
fn eval_returning(
    pager: &mut Pager,
    items: &[SelectItem],
    table: &str,
    columns: &[String],
    values: &[Value],
    rowid: Option<i64>,
    collations: &[Collation],
    affinities: &[Affinity],
) -> Result<Vec<Value>> {
    let scope = [TableRow {
        name: table,
        columns,
        values,
        collations,
        affinities,
        rowid,
        hidden: &[],
        merged: Vec::new(),
    }];
    let context = RowContext::new(&scope);
    let mut out = Vec::new();
    for item in items {
        match item {
            SelectItem::Wildcard => out.extend(values.iter().cloned()),
            SelectItem::Expr { expr, .. } => {
                let mut hooks = ExecutorHooks { pager: &mut *pager };
                out.push(eval::eval_with(expr, &context, &mut hooks)?);
            }
        }
    }
    Ok(out)
}

/// INSERT into a WITHOUT ROWID table: the table itself is the primary key
/// index, so there is no rowid allocator and no separate PK index.
#[allow(clippy::too_many_lines)]
fn execute_insert_without_rowid(
    pager: &mut Pager,
    insert: &Insert,
    root: u32,
    def: &TableDef,
    table_name: &str,
) -> Result<()> {
    let target_indices: Vec<usize> = if matches!(insert.source, InsertSource::DefaultValues) {
        Vec::new()
    } else if insert.columns.is_empty() {
        (0..def.columns.len())
            .filter(|&index| !def.is_generated(index))
            .collect()
    } else {
        insert
            .columns
            .iter()
            .map(|name| {
                let index = def
                    .columns
                    .iter()
                    .position(|column| column.name.eq_ignore_ascii_case(name))
                    .ok_or_else(|| Error::NoSuchColumn(name.clone()))?;
                if def.is_generated(index) {
                    return Err(Error::Message(format!(
                        "cannot INSERT into generated column \"{}\"",
                        def.columns[index].name
                    )));
                }
                Ok(index)
            })
            .collect::<Result<_>>()?
    };
    let affinities = column_affinities(def);
    let collations = column_collations(def)?;
    let columns: Vec<String> = def
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();
    let indexes = load_indexes(pager, table_name, def)?;
    let table_key = without_rowid_key_info(def)?;

    let input_rows: Vec<Vec<Value>> = match &insert.source {
        InsertSource::Values(rows) => {
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let mut values = Vec::with_capacity(row.len());
                for expr in row {
                    values.push(eval_constant_query(pager, expr)?);
                }
                out.push(values);
            }
            out
        }
        InsertSource::Select(query) => execute_query(pager, query)?.rows,
        InsertSource::DefaultValues => vec![Vec::new()],
    };

    let event = TriggerEvent::Insert;
    let before = trigger::has(pager, table_name, TriggerTiming::Before, &event)?;
    let after = trigger::has(pager, table_name, TriggerTiming::After, &event)?;

    for row in &input_rows {
        if row.len() != target_indices.len() {
            return Err(Error::Message(if insert.columns.is_empty() {
                format!(
                    "table {table_name} has {} columns but {} values were supplied",
                    target_indices.len(),
                    row.len()
                )
            } else {
                format!("{} values for {} columns", row.len(), target_indices.len())
            }));
        }

        let mut values = default_values(def)?;
        for (value, &index) in row.iter().zip(&target_indices) {
            values[index] = value.clone();
        }
        for (index, value) in values.iter_mut().enumerate() {
            *value = value.apply_affinity(affinities[index]);
        }
        compute_generated(def, &mut values, None, false)?;
        check_strict_types(table_name, def, &values)?;

        if before {
            let new_image =
                RowImage::collated(columns.clone(), values.clone(), None, collations.clone());
            if matches!(
                trigger::fire(
                    pager,
                    table_name,
                    TriggerTiming::Before,
                    &event,
                    None,
                    Some(&new_image),
                )?,
                TriggerOutcome::Ignore
            ) {
                continue;
            }
        }

        check_constraints(table_name, def, &values, None)?;
        check_without_rowid_pk(pager, root, def, &values, table_name)?;
        check_index_conflicts(pager, &indexes, &values, table_name, def)?;
        let payload = without_rowid_payload(def, &values);
        BtreeWriter::index_with_key_info(pager, root, table_key.clone()).insert_entry(&payload)?;
        insert_index_entries(pager, &indexes, &values, None)?;
        check_child_foreign_keys(pager, table_name, def, &values, None)?;

        if after {
            let new_image = RowImage::collated(columns.clone(), values, None, collations.clone());
            trigger::fire(
                pager,
                table_name,
                TriggerTiming::After,
                &event,
                None,
                Some(&new_image),
            )?;
        }
    }
    finish(pager)
}

fn execute_insert_view(pager: &mut Pager, insert: &Insert) -> Result<()> {
    let event = TriggerEvent::Insert;
    if !trigger::has(pager, &insert.table, TriggerTiming::InsteadOf, &event)? {
        return Err(cannot_modify_view(&insert.table));
    }
    let columns = view_columns(pager, &insert.table)?;
    let target_indices: Vec<usize> = if matches!(insert.source, InsertSource::DefaultValues) {
        Vec::new()
    } else if insert.columns.is_empty() {
        (0..columns.len()).collect()
    } else {
        insert
            .columns
            .iter()
            .map(|name| {
                columns
                    .iter()
                    .position(|column| column.eq_ignore_ascii_case(name))
                    .ok_or_else(|| Error::NoSuchColumn(name.clone()))
            })
            .collect::<Result<_>>()?
    };

    let input_rows: Vec<Vec<Value>> = match &insert.source {
        InsertSource::Values(rows) => {
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let mut values = Vec::with_capacity(row.len());
                for expr in row {
                    values.push(eval_constant_query(pager, expr)?);
                }
                out.push(values);
            }
            out
        }
        InsertSource::Select(query) => execute_query(pager, query)?.rows,
        InsertSource::DefaultValues => vec![Vec::new()],
    };

    for row in &input_rows {
        if row.len() != target_indices.len() {
            return Err(Error::Constraint(format!(
                "{} values for {} columns",
                row.len(),
                target_indices.len()
            )));
        }
        let mut values = vec![Value::Null; columns.len()];
        for (value, &index) in row.iter().zip(&target_indices) {
            values[index] = value.clone();
        }
        let new_image = RowImage::new(columns.clone(), values, None);
        trigger::fire(
            pager,
            &insert.table,
            TriggerTiming::InsteadOf,
            &event,
            None,
            Some(&new_image),
        )?;
    }
    finish(pager)
}

/// Allocates rowids for one INSERT, honoring AUTOINCREMENT.
struct RowidAllocator {
    auto: bool,
    /// Highest rowid used so far.
    base: i64,
    sequence: Option<sequence::Sequence>,
}

impl RowidAllocator {
    fn new(pager: &mut Pager, root: u32, def: &TableDef, table_name: &str) -> Result<Self> {
        let max = max_rowid(pager, root)?;
        if def.autoincrement {
            let sequence = sequence::begin(pager, table_name)?;
            let base = max.max(sequence.numeric());
            Ok(Self {
                auto: true,
                base,
                sequence: Some(sequence),
            })
        } else {
            Ok(Self {
                auto: false,
                base: max,
                sequence: None,
            })
        }
    }

    /// Re-reads the high-water marks after a trigger program may have
    /// inserted rows. Pending raises are kept: the trigger may not have
    /// touched the sequence.
    fn refresh(
        &mut self,
        pager: &mut Pager,
        root: u32,
        def: &TableDef,
        table_name: &str,
    ) -> Result<()> {
        let pending = self.sequence.as_ref().map(sequence::Sequence::numeric);
        *self = Self::new(pager, root, def, table_name)?;
        if let Some(pending) = pending {
            self.base = self.base.max(pending);
            if let Some(sequence) = &mut self.sequence {
                sequence.step(pending);
            }
        }
        Ok(())
    }

    /// Accounts for an explicit rowid.
    fn explicit(&mut self, rowid: i64) {
        self.base = self.base.max(rowid);
        if let Some(sequence) = &mut self.sequence {
            sequence.step(rowid);
        }
    }

    /// Returns the next rowid without consuming it.
    fn candidate(&self) -> Result<i64> {
        if self.base == i64::MAX {
            return if self.auto {
                Err(Error::Full)
            } else {
                Err(Error::Constraint("rowid overflow".to_owned()))
            };
        }
        Ok(self.base + 1)
    }

    /// Consumes a rowid produced by [`Self::candidate`].
    fn commit(&mut self, rowid: i64) {
        self.base = self.base.max(rowid);
        if let Some(sequence) = &mut self.sequence {
            sequence.step(rowid);
        }
    }

    /// Writes the sequence row back, if any.
    fn finish(self, pager: &mut Pager) -> Result<()> {
        match self.sequence {
            Some(sequence) => sequence.finish(pager),
            None => Ok(()),
        }
    }
}

// ---------------------------------------------------------------------------
// Foreign keys
// ---------------------------------------------------------------------------

/// How a parent key is found in its table.
enum ParentLookup {
    /// The parent key is the rowid (an `INTEGER PRIMARY KEY` column).
    Rowid,
    /// A unique index, with `map[i]` naming the foreign key column that
    /// index column `i` holds.
    Index { index: IndexInfo, map: Vec<usize> },
}

/// A parent key resolved for one foreign key constraint.
struct ParentKey {
    /// Parent table name from the schema.
    name: String,
    /// Parent key column indexes, in foreign key order.
    columns: Vec<usize>,
    /// Comparison rules for the parent key columns.
    key_info: KeyInfo,
    /// Affinity of each parent key column.
    affinities: Vec<Affinity>,
    /// How to find a key in the parent table.
    lookup: ParentLookup,
}

fn foreign_key_mismatch(child: &str, parent: &str) -> Error {
    Error::Message(format!(
        "foreign key mismatch - \"{child}\" referencing \"{parent}\""
    ))
}

fn foreign_key_failed() -> Error {
    Error::Constraint("FOREIGN KEY constraint failed".to_owned())
}

/// Finds one table's schema entry.
fn schema_table_entry(pager: &mut Pager, name: &str) -> Result<Option<schema::SchemaEntry>> {
    let entries = schema::load(pager)?;
    Ok(entries
        .iter()
        .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(name))
        .cloned())
}

/// Every row of a table as `(rowid, values)`, with the rowid alias filled in.
fn scan_rows(
    pager: &mut Pager,
    entry: &schema::SchemaEntry,
    def: &TableDef,
) -> Result<Vec<(Option<i64>, Vec<Value>)>> {
    if def.without_rowid {
        let (_, rows) = load_without_rowid_rows(pager, entry.root_page, def)?;
        Ok(rows.into_iter().map(|values| (None, values)).collect())
    } else {
        let (_, rows) = load_rows_with_alias(pager, entry.root_page, def)?;
        Ok(rows
            .into_iter()
            .map(|(rowid, values)| (Some(rowid), values))
            .collect())
    }
}

/// The unique indexes of a table, including automatic primary key and
/// `UNIQUE` indexes and explicit `CREATE UNIQUE INDEX` ones.
fn parent_unique_indexes(
    pager: &mut Pager,
    entry: &schema::SchemaEntry,
    def: &TableDef,
) -> Result<Vec<IndexInfo>> {
    let entries = schema::load(pager)?;
    let mut indexes = Vec::new();
    for (number, auto) in def.auto_indexes.iter().enumerate() {
        let terms: Vec<(usize, Option<String>, bool)> = auto
            .columns
            .iter()
            .map(|column| (column.column, column.collation.clone(), column.descending))
            .collect();
        let (key_info, pk_suffix) = index_key_info(def, &terms)?;
        let column_indices: Vec<usize> = auto.columns.iter().map(|column| column.column).collect();
        if def.without_rowid && auto.origin == IndexOrigin::PrimaryKey {
            // The table b-tree itself is the primary key index.
            indexes.push(IndexInfo {
                root: entry.root_page,
                column_indices,
                key_info,
                unique: true,
                pk_suffix,
            });
            continue;
        }
        let name = format!("sqlite_autoindex_{}_{}", entry.name, number + 1);
        let Some(index_entry) = entries.iter().find(|candidate| {
            candidate.kind == "index" && candidate.name.eq_ignore_ascii_case(&name)
        }) else {
            continue;
        };
        indexes.push(IndexInfo {
            root: index_entry.root_page,
            column_indices,
            key_info,
            unique: true,
            pk_suffix,
        });
    }
    for index_entry in entries.iter().filter(|candidate| {
        candidate.kind == "index" && candidate.table_name.eq_ignore_ascii_case(&entry.name)
    }) {
        let Some(sql) = index_entry.sql.as_deref() else {
            continue;
        };
        let Ok(create) = parser::parse_index_def(sql) else {
            continue;
        };
        if !create.unique {
            continue;
        }
        let mut column_indices = Vec::new();
        let mut terms = Vec::new();
        let mut resolved = true;
        for term in &create.columns {
            if let Some(index) = def
                .columns
                .iter()
                .position(|column| column.name.eq_ignore_ascii_case(&term.name))
            {
                column_indices.push(index);
                terms.push((index, term.collation.clone(), term.descending));
            } else {
                resolved = false;
                break;
            }
        }
        if !resolved {
            continue;
        }
        let (key_info, pk_suffix) = index_key_info(def, &terms)?;
        indexes.push(IndexInfo {
            root: index_entry.root_page,
            column_indices,
            key_info,
            unique: true,
            pk_suffix,
        });
    }
    Ok(indexes)
}

/// Resolves the parent key of one foreign key, rejecting missing tables and
/// parent keys that are not the rowid or a unique index.
fn resolve_parent_key(pager: &mut Pager, child: &str, fk: &ForeignKey) -> Result<ParentKey> {
    let Some(entry) = schema_table_entry(pager, &fk.parent_table)? else {
        return Err(Error::TableNotFound(format!("main.{}", fk.parent_table)));
    };
    let name = entry.name.clone();
    let Some(def) = pager.table_def(&name)? else {
        return Err(foreign_key_mismatch(child, &fk.parent_table));
    };
    let mut columns = Vec::new();
    if fk.parent_columns.is_empty() {
        columns.extend(def.primary_key.iter().map(|pk| pk.column));
        if columns.is_empty() {
            return Err(foreign_key_mismatch(child, &fk.parent_table));
        }
    } else {
        for column in &fk.parent_columns {
            let Some(index) = def
                .columns
                .iter()
                .position(|candidate| candidate.name.eq_ignore_ascii_case(column))
            else {
                return Err(foreign_key_mismatch(child, &fk.parent_table));
            };
            columns.push(index);
        }
    }
    let lookup = if columns.len() == 1 && def.columns[columns[0]].rowid_alias {
        ParentLookup::Rowid
    } else {
        let indexes = parent_unique_indexes(pager, &entry, &def)?;
        let found = indexes.into_iter().find_map(|index| {
            if index.column_indices.len() != columns.len() {
                return None;
            }
            let mut map = Vec::with_capacity(columns.len());
            for indexed in &index.column_indices {
                let position = columns.iter().position(|column| column == indexed)?;
                if map.contains(&position) {
                    return None;
                }
                map.push(position);
            }
            Some((index, map))
        });
        let Some((index, map)) = found else {
            return Err(foreign_key_mismatch(child, &fk.parent_table));
        };
        ParentLookup::Index { index, map }
    };
    let affinities = columns
        .iter()
        .map(|&column| Affinity::of_type(def.columns[column].type_name.as_deref()))
        .collect();
    let mut fields = Vec::with_capacity(columns.len());
    for &column in &columns {
        fields.push(KeyField::new(
            resolve_collation(def.columns[column].collation.as_deref())?,
            false,
        ));
    }
    Ok(ParentKey {
        name,
        columns,
        key_info: KeyInfo::new(fields),
        affinities,
        lookup,
    })
}

impl ParentKey {
    /// Whether `key` (already carrying the parent affinity) exists in the
    /// parent table.
    fn exists(&self, pager: &mut Pager, key: &[Value]) -> Result<bool> {
        match &self.lookup {
            ParentLookup::Rowid => {
                let value = key.first().cloned().unwrap_or(Value::Null);
                let Value::Integer(rowid) = value.apply_affinity(Affinity::Integer) else {
                    return Ok(false);
                };
                let Some(entry) = schema_table_entry(pager, &self.name)? else {
                    return Ok(false);
                };
                Ok(table::lookup(pager, entry.root_page, rowid)?.is_some())
            }
            ParentLookup::Index { index, map } => {
                let mut probe = vec![Value::Null; map.len()];
                for (position, &column) in map.iter().enumerate() {
                    probe[position] = key.get(column).cloned().unwrap_or(Value::Null);
                }
                if probe.iter().any(Value::is_null) {
                    return Ok(false);
                }
                index_key_exists(pager, index, &probe)
            }
        }
    }
}

/// The child key of one row, or `None` when a column is NULL (`MATCH
/// SIMPLE` makes the constraint hold).
fn child_key(values: &[Value], fk: &ForeignKey) -> Option<Vec<Value>> {
    let mut key = Vec::with_capacity(fk.columns.len());
    for &column in &fk.columns {
        let value = values.get(column).cloned().unwrap_or(Value::Null);
        if value.is_null() {
            return None;
        }
        key.push(value);
    }
    Some(key)
}

/// Applies each parent key column's affinity to a child key.
fn with_affinities(key: &[Value], affinities: &[Affinity]) -> Vec<Value> {
    key.iter()
        .enumerate()
        .map(|(index, value)| {
            value.apply_affinity(affinities.get(index).copied().unwrap_or_default())
        })
        .collect()
}

/// Enforces this table's foreign keys for one row.
///
/// `assigned` limits an UPDATE to the constraints whose child columns it
/// changed; `None` checks every constraint (an INSERT).
fn check_child_foreign_keys(
    pager: &mut Pager,
    table: &str,
    def: &TableDef,
    values: &[Value],
    assigned: Option<&[usize]>,
) -> Result<()> {
    if !pager.foreign_keys() {
        return Ok(());
    }
    for (fk_index, fk) in def.foreign_keys.iter().enumerate() {
        if let Some(assigned) = assigned
            && !fk.columns.iter().any(|column| assigned.contains(column))
        {
            continue;
        }
        // SQLite resolves the parent table and key before looking at the
        // values, so a mismatch is reported even for an all-NULL child key.
        let parent = resolve_parent_key(pager, table, fk)?;
        let Some(key) = child_key(values, fk) else {
            continue;
        };
        let key = with_affinities(&key, &parent.affinities);
        if parent.exists(pager, &key)? {
            continue;
        }
        let deferred = fk.is_deferred();
        pager.push_pending_foreign_key(PendingForeignKeyCheck {
            child_table: table.to_owned(),
            fk_index,
            key,
            deferred,
        });
    }
    Ok(())
}

/// Child rows whose key matches `key` under the parent key's rules.
fn matching_child_rows(
    pager: &mut Pager,
    child_table: &str,
    def: &TableDef,
    fk: &ForeignKey,
    parent: &ParentKey,
    key: &[Value],
) -> Result<Vec<(Option<i64>, Vec<Value>)>> {
    let Some(entry) = schema_table_entry(pager, child_table)? else {
        return Ok(Vec::new());
    };
    let mut matches = Vec::new();
    for (rowid, values) in scan_rows(pager, &entry, def)? {
        let Some(candidate) = child_key(&values, fk) else {
            continue;
        };
        let candidate = with_affinities(&candidate, &parent.affinities);
        if parent.key_info.matches_prefix(key, &candidate) {
            matches.push((rowid, values));
        }
    }
    Ok(matches)
}

/// Checks the pending foreign keys recorded so far.
///
/// Immediate checks run at the end of every statement; `all` also runs the
/// deferred ones, at COMMIT.
fn verify_pending_foreign_keys(pager: &mut Pager, all: bool) -> Result<()> {
    if !pager.foreign_keys() {
        pager.clear_pending_foreign_keys();
        return Ok(());
    }
    let pending = pager.take_pending_foreign_keys();
    let mut remaining = Vec::new();
    for check in pending {
        let deferred = check.deferred || pager.defer_foreign_keys();
        if deferred && !all {
            remaining.push(check);
            continue;
        }
        if let Err(err) = verify_one_foreign_key(pager, &check) {
            remaining.push(check);
            pager.restore_pending_foreign_keys(remaining);
            return Err(err);
        }
    }
    pager.restore_pending_foreign_keys(remaining);
    Ok(())
}

/// Verifies one pending check: the parent key must exist unless no child row
/// uses it any more.
fn verify_one_foreign_key(pager: &mut Pager, check: &PendingForeignKeyCheck) -> Result<()> {
    let Some(entry) = schema_table_entry(pager, &check.child_table)? else {
        return Ok(());
    };
    let Some(def) = pager.table_def(&entry.name)? else {
        return Ok(());
    };
    let Some(fk) = def.foreign_keys.get(check.fk_index) else {
        return Ok(());
    };
    let parent = resolve_parent_key(pager, &check.child_table, fk)?;
    if parent.exists(pager, &check.key)? {
        return Ok(());
    }
    if matching_child_rows(pager, &check.child_table, &def, fk, &parent, &check.key)?.is_empty() {
        return Ok(());
    }
    Err(foreign_key_failed())
}

/// Verifies immediate foreign key checks at the end of a statement.
fn finish_statement_foreign_keys(pager: &mut Pager) -> Result<()> {
    verify_pending_foreign_keys(pager, false)
}

/// Verifies every foreign key check before a commit.
fn check_commit_foreign_keys(pager: &mut Pager) -> Result<()> {
    verify_pending_foreign_keys(pager, true)
}

/// Runs the `ON DELETE`/`ON UPDATE` actions of every foreign key that
/// references `parent_table`, after one of its rows changed.
fn parent_foreign_key_actions(
    pager: &mut Pager,
    parent_table: &str,
    parent_def: &TableDef,
    old_values: &[Value],
    new_values: Option<&[Value]>,
) -> Result<()> {
    if !pager.foreign_keys() {
        return Ok(());
    }
    pager.enter_foreign_key()?;
    let result =
        parent_foreign_key_actions_inner(pager, parent_table, parent_def, old_values, new_values);
    pager.leave_foreign_key();
    result
}

/// The parent key columns a foreign key declares, without validating them.
fn declared_parent_columns(def: &TableDef, fk: &ForeignKey) -> Option<Vec<usize>> {
    if fk.parent_columns.is_empty() {
        if !def.primary_key.is_empty() {
            return Some(def.primary_key.iter().map(|pk| pk.column).collect());
        }
        return def
            .columns
            .iter()
            .position(|column| column.rowid_alias)
            .map(|index| vec![index]);
    }
    fk.parent_columns
        .iter()
        .map(|name| {
            def.columns
                .iter()
                .position(|column| column.name.eq_ignore_ascii_case(name))
        })
        .collect()
}

#[allow(clippy::too_many_lines)]
fn parent_foreign_key_actions_inner(
    pager: &mut Pager,
    parent_table: &str,
    parent_def: &TableDef,
    old_values: &[Value],
    new_values: Option<&[Value]>,
) -> Result<()> {
    let entries = schema::load(pager)?;
    let child_tables: Vec<String> = entries
        .iter()
        .filter(|entry| entry.kind == "table")
        .map(|entry| entry.name.clone())
        .collect();
    drop(entries);
    for child_table in child_tables {
        let Some(child_entry) = schema_table_entry(pager, &child_table)? else {
            continue;
        };
        let Some(child_def) = pager.table_def(&child_entry.name)? else {
            continue;
        };
        if child_def.foreign_keys.is_empty() {
            continue;
        }
        for (fk_index, fk) in child_def.foreign_keys.iter().enumerate() {
            if !fk.parent_table.eq_ignore_ascii_case(parent_table) {
                continue;
            }
            // An UPDATE that leaves the parent key untouched does not run
            // actions, and does not validate the foreign key either.
            if let (Some(new_values), Some(columns)) =
                (new_values, declared_parent_columns(parent_def, fk))
                && columns
                    .iter()
                    .all(|&column| old_values.get(column) == new_values.get(column))
            {
                continue;
            }
            let parent = resolve_parent_key(pager, &child_table, fk)?;
            let old_key: Vec<Value> = parent
                .columns
                .iter()
                .map(|&column| old_values.get(column).cloned().unwrap_or(Value::Null))
                .collect();
            if old_key.iter().any(Value::is_null) {
                continue;
            }
            let new_key: Option<Vec<Value>> = new_values.map(|values| {
                parent
                    .columns
                    .iter()
                    .map(|&column| values.get(column).cloned().unwrap_or(Value::Null))
                    .collect()
            });
            if let Some(new_key) = &new_key
                && parent.key_info.compare_values(&old_key, new_key) == Ordering::Equal
            {
                continue;
            }
            let action = if new_values.is_some() {
                fk.on_update
            } else {
                fk.on_delete
            };
            let matches =
                matching_child_rows(pager, &child_table, &child_def, fk, &parent, &old_key)?;
            match action {
                ForeignKeyAction::NoAction => {
                    pager.push_pending_foreign_key(PendingForeignKeyCheck {
                        child_table: child_table.clone(),
                        fk_index,
                        key: old_key,
                        deferred: fk.is_deferred(),
                    });
                }
                ForeignKeyAction::Restrict => {
                    if !matches.is_empty() {
                        return Err(foreign_key_failed());
                    }
                }
                ForeignKeyAction::Cascade => {
                    for (rowid, values) in matches {
                        if let Some(new_key) = &new_key {
                            update_child_row(
                                pager,
                                &child_table,
                                &child_def,
                                fk,
                                rowid,
                                &values,
                                new_key,
                            )?;
                        } else {
                            delete_child_row(pager, &child_table, rowid, &values)?;
                        }
                    }
                }
                ForeignKeyAction::SetNull | ForeignKeyAction::SetDefault => {
                    let mut replacements = Vec::with_capacity(fk.columns.len());
                    for &column in &fk.columns {
                        if action == ForeignKeyAction::SetNull {
                            replacements.push(Value::Null);
                        } else {
                            let default = child_def
                                .defaults
                                .iter()
                                .find(|(index, _)| *index == column)
                                .map(|(_, expr)| eval_constant(expr))
                                .transpose()?;
                            replacements.push(default.unwrap_or(Value::Null));
                        }
                    }
                    for (rowid, values) in matches {
                        update_child_row(
                            pager,
                            &child_table,
                            &child_def,
                            fk,
                            rowid,
                            &values,
                            &replacements,
                        )?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// Deletes one child row through the normal row-level delete path.
fn delete_child_row(
    pager: &mut Pager,
    table: &str,
    rowid: Option<i64>,
    values: &[Value],
) -> Result<()> {
    let Some(filter) = row_identity_filter(pager, table, rowid, values)? else {
        return Ok(());
    };
    let delete = Delete {
        table: table.to_owned(),
        schema: None,
        filter: Some(filter),
        returning: Vec::new(),
    };
    execute_delete(pager, &delete)?;
    Ok(())
}

/// Updates the foreign key columns of one child row through the normal
/// row-level update path.
fn update_child_row(
    pager: &mut Pager,
    table: &str,
    def: &TableDef,
    fk: &ForeignKey,
    rowid: Option<i64>,
    values: &[Value],
    replacements: &[Value],
) -> Result<()> {
    let Some(filter) = row_identity_filter(pager, table, rowid, values)? else {
        return Ok(());
    };
    let assignments: Vec<(String, Expr)> = fk
        .columns
        .iter()
        .zip(replacements)
        .map(|(&column, value)| {
            (
                def.columns[column].name.clone(),
                Expr::Literal(value_to_literal(value.clone())),
            )
        })
        .collect();
    let update = Update {
        table: table.to_owned(),
        schema: None,
        assignments,
        filter: Some(filter),
        conflict: None,
        returning: Vec::new(),
    };
    execute_update(pager, &update)?;
    Ok(())
}

/// A WHERE clause selecting exactly one row, by rowid when the table has one
/// and by primary key otherwise.
fn row_identity_filter(
    pager: &mut Pager,
    table: &str,
    rowid: Option<i64>,
    values: &[Value],
) -> Result<Option<Expr>> {
    let Some(entry) = schema_table_entry(pager, table)? else {
        return Ok(None);
    };
    let Some(def) = pager.table_def(&entry.name)? else {
        return Ok(None);
    };
    if let Some(rowid) = rowid {
        let Some(name) = ["rowid", "_rowid_", "oid"].into_iter().find(|candidate| {
            !def.columns
                .iter()
                .any(|column| column.name.eq_ignore_ascii_case(candidate))
        }) else {
            return Ok(None);
        };
        return Ok(Some(Expr::Binary {
            left: Box::new(Expr::Column {
                table: None,
                name: name.to_owned(),
            }),
            op: BinaryOp::Eq,
            right: Box::new(Expr::Literal(Literal::Integer(rowid))),
        }));
    }
    let mut terms = Vec::new();
    for pk in &def.primary_key {
        terms.push(Expr::Binary {
            left: Box::new(Expr::Column {
                table: None,
                name: def.columns[pk.column].name.clone(),
            }),
            op: BinaryOp::Eq,
            right: Box::new(Expr::Literal(value_to_literal(
                values.get(pk.column).cloned().unwrap_or(Value::Null),
            ))),
        });
    }
    Ok(conjunction(terms))
}

/// Joins expressions with `AND`, or `None` for an empty list.
fn conjunction(mut terms: Vec<Expr>) -> Option<Expr> {
    if terms.is_empty() {
        return None;
    }
    let mut expr = terms.remove(0);
    for term in terms {
        expr = Expr::Binary {
            left: Box::new(expr),
            op: BinaryOp::And,
            right: Box::new(term),
        };
    }
    Some(expr)
}

/// Rows reported by `PRAGMA foreign_key_check`, as
/// `(table, rowid, parent, fkid)`.
pub(super) fn foreign_key_check(pager: &mut Pager, only: Option<&str>) -> Result<Vec<Vec<Value>>> {
    let entries = schema::load(pager)?;
    let tables: Vec<String> = entries
        .iter()
        .filter(|entry| entry.kind == "table")
        .map(|entry| entry.name.clone())
        .collect();
    drop(entries);
    let mut rows = Vec::new();
    for table in tables {
        if let Some(only) = only
            && !table.eq_ignore_ascii_case(only)
        {
            continue;
        }
        let Some(entry) = schema_table_entry(pager, &table)? else {
            continue;
        };
        let Some(def) = pager.table_def(&entry.name)? else {
            continue;
        };
        if def.foreign_keys.is_empty() {
            continue;
        }
        let scanned = scan_rows(pager, &entry, &def)?;
        for (fk_index, fk) in def.foreign_keys.iter().enumerate().rev() {
            let fkid = def.foreign_keys.len() - 1 - fk_index;
            let parent = if schema_table_entry(pager, &fk.parent_table)?.is_none() {
                None
            } else {
                // A mismatch is an error even when no row uses the key.
                Some(resolve_parent_key(pager, &table, fk)?)
            };
            for (rowid, values) in &scanned {
                let Some(key) = child_key(values, fk) else {
                    continue;
                };
                let violation = match &parent {
                    None => true,
                    Some(parent) => {
                        let key = with_affinities(&key, &parent.affinities);
                        !parent.exists(pager, &key)?
                    }
                };
                if violation {
                    rows.push(vec![
                        Value::Text(table.clone()),
                        rowid.map_or(Value::Null, Value::Integer),
                        Value::Text(fk.parent_table.clone()),
                        Value::Integer(fkid as i64),
                    ]);
                }
            }
        }
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::sql::{ast::Statement, parser};

    fn temp_db(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rusty-sqlite-vector-diff-{}-{name}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("diff.db");
        let _ = std::fs::remove_file(&db);
        db
    }

    fn sort_rows(rows: &mut [Vec<Value>]) {
        rows.sort_by(|left, right| {
            for (a, b) in left.iter().zip(right) {
                let ordering = a.sort_cmp(b);
                if ordering != Ordering::Equal {
                    return ordering;
                }
            }
            left.len().cmp(&right.len())
        });
    }

    #[test]
    fn vector_switch_reads_the_environment_value() {
        assert!(vector_switch(None));
        assert!(vector_switch(Some("on")));
        assert!(!vector_switch(Some("off")));
        assert!(!vector_switch(Some("OFF")));
    }

    #[test]
    fn vector_path_matches_the_scalar_path() {
        let db = temp_db("corpus");
        let mut pager = Pager::open_or_create(&db).unwrap();
        execute_all(
            &mut pager,
            r"CREATE TABLE t(a INTEGER, b TEXT COLLATE NOCASE, c REAL, d);
              INSERT INTO t VALUES
                  (1, 'Hello', 1.5, NULL),
                  (2, 'world', -2.25, 'x'),
                  (3, NULL, NULL, 'tail'),
                  (4, 'hello', 3.75, ''),
                  (5, 'a', 0, 'z'),
                  (NULL, 'b', NULL, 'n'),
                  (1, 'dup', 2.0, 'y');",
        )
        .unwrap();

        let corpus = [
            "SELECT * FROM t",
            "SELECT a, b FROM t WHERE a > 1",
            "SELECT a + 1 FROM t WHERE a BETWEEN 1 AND 3",
            "SELECT b FROM t WHERE b LIKE 'h%'",
            "SELECT a FROM t WHERE a IN (1, 3)",
            "SELECT a FROM t WHERE a IS NULL",
            "SELECT a FROM t WHERE a IS NOT NULL AND b IS NOT NULL",
            "SELECT count(*) FROM t",
            "SELECT count(*), sum(a), avg(a), min(b), max(b) FROM t",
            "SELECT a % 2, count(*), sum(a) FROM t GROUP BY a % 2",
            "SELECT b, count(*) FROM t GROUP BY b",
            "SELECT a, count(*) FROM t GROUP BY a HAVING count(*) > 1",
            "SELECT sum(a) FROM t HAVING sum(a) > 5",
            "SELECT a FROM t GROUP BY a",
            "SELECT count(*) FROM t WHERE a > 100",
            "SELECT a, count(*) FROM t WHERE a > 100 GROUP BY a",
            "SELECT a, b FROM t WHERE d = 'x' OR c > 1",
            "SELECT lower(b) FROM t WHERE a = 1",
            "SELECT a FROM t WHERE b = 2",
            "SELECT count(*) FROM t WHERE b LIKE '%o%'",
        ];

        for sql in corpus {
            let statement = parser::parse_statement(sql).unwrap();
            let Statement::Select(select) = statement else {
                panic!("expected a select: {sql}");
            };
            let fast = try_vector_select(&mut pager, &select).unwrap();
            let Some(fast) = fast else {
                panic!("{sql} did not take the vector path");
            };
            let slow = execute_select_scalar(&mut pager, &select, None)
                .unwrap()
                .result;
            assert_eq!(fast.columns, slow.columns, "columns for {sql}");
            let mut fast_rows = fast.rows;
            let mut slow_rows = slow.rows;
            sort_rows(&mut fast_rows);
            sort_rows(&mut slow_rows);
            assert_eq!(fast_rows, slow_rows, "rows for {sql}");
        }

        for sql in [
            "SELECT DISTINCT a FROM t",
            "SELECT a FROM t ORDER BY a",
            "SELECT a FROM t LIMIT 1",
            "SELECT rowid FROM t",
        ] {
            let statement = parser::parse_statement(sql).unwrap();
            let Statement::Select(select) = statement else {
                panic!("expected a select: {sql}");
            };
            assert!(
                try_vector_select(&mut pager, &select).unwrap().is_none(),
                "{sql} should fall back"
            );
        }
    }
}
