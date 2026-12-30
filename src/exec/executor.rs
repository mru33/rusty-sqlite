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
            ConflictAction, CreateIndex, CreateTable, CreateTrigger, CreateView,
            CreateVirtualTable, Delete, DropIndex, DropTable, DropTrigger, DropView, Expr,
            ForeignKey, ForeignKeyAction, FrameBound, FrameExclude, FrameSpec, FrameUnits,
            GeneratedColumn, GeneratedKind, IndexChoice, IndexOrigin, IndexedColumn, Insert,
            InsertSource, JoinConstraint, JoinKind, Literal, OrderTerm, Query, RaiseAction,
            RecursiveCte, Select, SelectItem, Statement, TableDef, TableRef, TableSource,
            TriggerTiming, Update, Upsert, UpsertAction, UpsertTarget, WindowDef, WindowSpec, With,
        },
        lexer::{self, Keyword, Punct, TokenKind},
        parser,
    },
    storage::{
        btree::{self, IndexCursor},
        btree_write,
        btree_write::BtreeWriter,
        free,
        keyinfo::{KeyField, KeyInfo},
        pager::{Pager, PendingForeignKeyCheck, TextEncoding},
        record::{self, Affinity, Collation, Value},
        schema, table,
    },
};

use super::accumulator::Accumulator;

use super::batch::Batch;

use super::eval::{self, RowContext, SubqueryHooks, TableRow};

use super::params::{Params, bind_parameters};

use super::pragma;

use super::sequence;

use super::trigger::{self, Event as TriggerEvent, Outcome as TriggerOutcome, RowImage};

use super::vacuum;

use super::vector::{
    BatchSource, ColumnLayout, DEFAULT_BATCH_ROWS,
    aggregate::{AggregateSpec, HashAggregate, aggregate_column_name, group_column_name},
    filter::Filter,
    project::Project,
    scan::{ScanSpec, TableScan},
};

// Feature modules. Declared here (with explicit paths) so they stay
// descendants of this module and keep access to its private helpers.
#[path = "analyze.rs"]
mod analyze;
#[path = "ddl/mod.rs"]
mod ddl;
#[path = "dispatch.rs"]
mod dispatch;
#[path = "dml/mod.rs"]
mod dml;
#[path = "plan.rs"]
mod plan;
// The batch-level streaming entry points in `query::select` are kept for
// internal callers, while executor uses the partial-row wrapper in this module.
#[allow(dead_code)]
#[path = "query/mod.rs"]
mod query;
#[path = "vtab/mod.rs"]
pub(in crate::exec) mod vtab;

pub use analyze::analyze;
pub(in crate::exec) use ddl::*;
pub(in crate::exec) use dispatch::*;
pub use dispatch::{execute, execute_all, execute_all_with_params, execute_with_params};
pub(in crate::exec) use dml::*;
pub use plan::explain_query_plan;
pub(in crate::exec) use query::*;
pub(in crate::exec) use vtab::*;

/// Checks deferred foreign keys before a transaction commits.
/// Used by savepoint release when it commits the outermost transaction.
pub(crate) fn check_commit_foreign_keys_for_commit(
    pager: &mut crate::storage::pager::Pager,
) -> crate::error::Result<()> {
    check_commit_foreign_keys(pager)?;
    for index in 0..pager.attached_databases().len() {
        if let Some(sub) = pager.attached_mut(index) {
            check_commit_foreign_keys(sub)?;
        }
    }
    Ok(())
}

/// The result of a query.
#[derive(Debug, Clone, PartialEq)]
pub struct QueryResult {
    /// Output column names.
    pub columns: Vec<String>,
    /// Output rows.
    pub rows: Vec<Vec<Value>>,
}

/// Receives one result's column names and rows as they are produced.
///
/// `columns` is called once before any row. `row` borrows a scratch row that
/// is only valid for the duration of the call.
pub trait RowSink {
    /// Reports the output column names before any row is delivered.
    fn columns(&mut self, columns: &[String]) -> Result<()>;
    /// Receives one row; the slice is only valid during this call.
    fn row(&mut self, values: &[Value]) -> Result<()>;
    /// Receives a whole single-column batch in order.
    ///
    /// The default implementation forwards each value to [`Self::row`], so
    /// existing sinks keep working unchanged. Sinks that can render a single
    /// column in bulk may override it.
    fn column(&mut self, values: &[Value]) -> Result<()> {
        for value in values {
            self.row(std::slice::from_ref(value))?;
        }
        Ok(())
    }
}

/// Outcome of [`execute_streaming_with_params`].
#[derive(Debug)]
pub enum StreamingOutcome {
    /// Every row was delivered to the sink.
    Streamed,
    /// The statement was not streamable; the complete result is returned.
    Buffered(QueryResult),
}

/// Executes one SQL statement with bound parameters, delivering rows to
/// `sink` when it is a plain vectorized SELECT.
///
/// The statement and transaction semantics are identical to
/// [`execute_with_params`]. Statements outside the streaming fast path return
/// [`StreamingOutcome::Buffered`] and never call `sink`.
pub fn execute_streaming_with_params(
    pager: &mut Pager,
    sql: &str,
    params: &Params,
    sink: &mut dyn RowSink,
) -> Result<StreamingOutcome> {
    let mut statement = match parser::parse_statement(sql) {
        Ok(statement) => statement,
        Err(err) => {
            // Comment-only SQL has no statement, matching execute_all_with_params.
            if parser::parse_statements(sql)?.is_empty() {
                return Ok(StreamingOutcome::Buffered(QueryResult {
                    columns: Vec::new(),
                    rows: Vec::new(),
                }));
            }
            return Err(err);
        }
    };
    execute_streaming_parsed_with_params(pager, sql, &mut statement, params, sink)
}

/// Whether binding parameters can change a parsed statement.
///
/// Parameters start with `?`, `:` or `@` (or `$` for TCL-style names), and
/// row-valued expressions need a comma between their elements, which
/// [`bind_parameters`] also expands. Without any of those bytes binding is a
/// no-op, so the whole AST walk can be skipped.
fn sql_needs_bind(sql: &str) -> bool {
    sql.bytes()
        .any(|byte| matches!(byte, b'?' | b':' | b'@' | b'$' | b','))
}

/// Executes already-parsed statements in order with bound parameters.
///
/// Behaves like [`execute_all_with_params`], but skips reparsing when the
/// caller has already parsed and validated the SQL.
pub fn execute_all_parsed_with_params(
    pager: &mut Pager,
    sql: &str,
    statements: &mut [Statement],
    params: &Params,
) -> Result<Vec<QueryResult>> {
    let mut results = Vec::with_capacity(statements.len());
    let needs_bind = sql_needs_bind(sql);
    for statement in statements {
        if needs_bind {
            bind_parameters(statement, params);
        }
        let _active = enter_statement(ActiveStatement {
            sql: sql.to_owned(),
            ncol: streaming_statement_width(pager, statement),
            readonly: streaming_statement_readonly(statement),
        });
        results.push(execute_parsed(pager, statement)?);
    }
    Ok(results)
}

/// Executes an already-parsed statement with the same semantics as
/// [`execute_streaming_with_params`], avoiding a second parse when the caller
/// has already parsed and validated the SQL.
pub fn execute_streaming_parsed_with_params(
    pager: &mut Pager,
    sql: &str,
    statement: &mut Statement,
    params: &Params,
    sink: &mut dyn RowSink,
) -> Result<StreamingOutcome> {
    if sql_needs_bind(sql) {
        bind_parameters(statement, params);
    }
    let _active = enter_statement(ActiveStatement {
        sql: sql.to_owned(),
        ncol: streaming_statement_width(pager, statement),
        readonly: streaming_statement_readonly(statement),
    });
    if let Statement::Select(select) = &*statement {
        pager.begin_exec();
        let result = execute_select_streaming_guarded(pager, select, sink);
        pager.end_exec();
        result
    } else {
        execute_parsed(pager, statement).map(StreamingOutcome::Buffered)
    }
}

/// Whether a statement only reads the database, for `sqlite_stmt.ro`.
fn streaming_statement_readonly(statement: &Statement) -> bool {
    match statement {
        Statement::Select(_)
        | Statement::Compound(_)
        | Statement::Values(_)
        | Statement::Explain {
            query_plan: true, ..
        }
        | Statement::Begin(_)
        | Statement::Commit
        | Statement::Rollback
        | Statement::Savepoint(_)
        | Statement::Release(_)
        | Statement::RollbackTo(_) => true,
        Statement::Explain { statement, .. } => streaming_statement_readonly(statement),
        _ => false,
    }
}

/// Result-column count of a statement when it can be known without running
/// it; used by `sqlite_stmt.ncol`.
fn streaming_statement_width(pager: &mut Pager, statement: &Statement) -> i64 {
    match statement {
        Statement::Select(select) => streaming_select_width(pager, select),
        Statement::Compound(compound) => compound
            .parts
            .first()
            .map_or(0, |select| streaming_select_width(pager, select)),
        _ => 0,
    }
}

fn streaming_select_width(pager: &mut Pager, select: &Select) -> i64 {
    if let Some(values) = &select.values {
        return values.first().map_or(0, |row| row.len() as i64);
    }
    let mut width = 0i64;
    for item in &select.items {
        match item {
            SelectItem::Expr { .. } => width += 1,
            SelectItem::Wildcard(qualifier) => {
                let mut wildcard = 0i64;
                for table_ref in &select.from {
                    let source_name = match &table_ref.source {
                        TableSource::Table(name)
                        | TableSource::TableValuedFunction { name, .. } => name.as_str(),
                        _ => continue,
                    };
                    if let Some(qualifier) = qualifier
                        && !qualifier.eq_ignore_ascii_case(source_name)
                        && !table_ref
                            .alias
                            .as_deref()
                            .is_some_and(|alias| qualifier.eq_ignore_ascii_case(alias))
                    {
                        continue;
                    }
                    if let TableSource::Table(name) = &table_ref.source
                        && let Ok(Some(def)) = pager.table_def(name)
                    {
                        wildcard += def.columns.len() as i64;
                        continue;
                    }
                    ensure_builtins();
                    if let Some(module) = crate::ext::find_module(source_name)
                        && module.eponymous()
                        && let Ok(schema) =
                            vtab::table_schema(pager, module.name(), source_name, &[])
                    {
                        wildcard += schema
                            .columns
                            .iter()
                            .filter(|column| column.hidden == crate::ext::Hidden::No)
                            .count() as i64;
                    }
                }
                width += wildcard;
            }
        }
    }
    width
}

fn stream_or_buffer(
    pager: &mut Pager,
    select: &Select,
    sink: &mut dyn RowSink,
) -> Result<StreamingOutcome> {
    // Same statement prelude/postlude as dispatch::execute_statement.
    vtab::fts5_clear_state();
    pager.exec_check()?;
    pager.enter_statement();
    // Aggregate and LIMIT/OFFSET queries are never streamable; skip the
    // streaming planner pass (it prepares the select only to reject it) and
    // execute the buffered path directly.
    let result = if let Some(result) = try_execute_literal_select(pager, select)? {
        Ok(StreamingOutcome::Buffered(result))
    } else if is_aggregate_query(select)
        || select.limit.is_some()
        || select.offset.is_some()
        || select.from.is_empty()
        || select.with.is_some()
        || select.distinct
        || !select.window_defs.is_empty()
    {
        execute_select(pager, select).map(StreamingOutcome::Buffered)
    } else {
        match execute_select_streaming_rows(pager, select, sink) {
            Ok(Some(())) => Ok(StreamingOutcome::Streamed),
            Ok(None) => execute_select(pager, select).map(StreamingOutcome::Buffered),
            Err(err) => Err(err),
        }
    };
    let result = match result {
        Ok(outcome) => sequence::finish_statement(pager).map(|()| outcome),
        Err(err) => Err(err),
    };
    pager.leave_statement();
    result
}

/// Evaluates a FROM-less SELECT whose select list is only literal values.
///
/// Such a query can skip the general SELECT pipeline. The schema is still
/// loaded so a malformed database reports the same prepare error as the
/// general path, and so the statement sees the database's encoding.
fn try_execute_literal_select(
    pager: &mut Pager,
    select: &Select,
) -> Result<Option<QueryResult>> {
    if select.with.is_some()
        || select.distinct
        || select.values.is_some()
        || !select.from.is_empty()
        || select.filter.is_some()
        || !select.group_by.is_empty()
        || select.having.is_some()
        || !select.order_by.is_empty()
        || select.limit.is_some()
        || select.offset.is_some()
        || !select.window_defs.is_empty()
    {
        return Ok(None);
    }
    pager.schema_entries()?;
    let _ = pager.temp_schema_entries()?;
    let context = RowContext::with_encoding(&[], pager.header().text_encoding);
    let mut columns = Vec::with_capacity(select.items.len());
    let mut row = Vec::with_capacity(select.items.len());
    for item in &select.items {
        let SelectItem::Expr { expr, alias } = item else {
            return Ok(None);
        };
        let Expr::Literal(literal) = expr else {
            return Ok(None);
        };
        if matches!(literal, Literal::SubqueryValue { .. }) {
            return Ok(None);
        }
        columns.push(alias.clone().unwrap_or_else(|| output_name(expr)));
        row.push(eval::eval(expr, &context)?);
    }
    Ok(Some(QueryResult {
        columns,
        rows: vec![row],
    }))
}

/// A simple `SELECT count(*) FROM t WHERE <rowid predicates>`.
struct RowidCountPlan {
    table: String,
    /// Every column reference used by the predicates; each must resolve to the
    /// table's rowid for the plan to stay exact.
    columns: Vec<String>,
    low: i64,
    high: i64,
    /// Rowids excluded by `!=`/`<>` predicates.
    excluded: Vec<i64>,
    output: String,
}

#[derive(Clone, Copy)]
enum RowidComparison {
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
}

impl RowidComparison {
    fn flipped(self) -> Self {
        match self {
            Self::Eq => Self::Eq,
            Self::NotEq => Self::NotEq,
            Self::Lt => Self::Gt,
            Self::LtEq => Self::GtEq,
            Self::Gt => Self::Lt,
            Self::GtEq => Self::LtEq,
        }
    }
}

struct RowidRangeBuilder {
    low: Option<i64>,
    high: Option<i64>,
    excluded: Vec<i64>,
    empty: bool,
}

impl RowidRangeBuilder {
    fn new() -> Self {
        Self {
            low: None,
            high: None,
            excluded: Vec::new(),
            empty: false,
        }
    }

    fn lower(&mut self, value: i64) {
        self.low = Some(self.low.map_or(value, |existing| existing.max(value)));
    }

    fn upper(&mut self, value: i64) {
        self.high = Some(self.high.map_or(value, |existing| existing.min(value)));
    }

    fn compare(&mut self, op: RowidComparison, rowid_on_left: bool, value: i64) {
        let op = if rowid_on_left { op } else { op.flipped() };
        match op {
            RowidComparison::Eq => {
                self.lower(value);
                self.upper(value);
            }
            RowidComparison::NotEq => {
                if !self.excluded.contains(&value) {
                    self.excluded.push(value);
                }
            }
            RowidComparison::Lt => match value.checked_sub(1) {
                Some(bound) => self.upper(bound),
                None => self.empty = true,
            },
            RowidComparison::LtEq => self.upper(value),
            RowidComparison::Gt => match value.checked_add(1) {
                Some(bound) => self.lower(bound),
                None => self.empty = true,
            },
            RowidComparison::GtEq => self.lower(value),
        }
    }

    fn between(&mut self, low: i64, high: i64) {
        self.lower(low);
        self.upper(high);
    }

    fn finish(self) -> (i64, i64, Vec<i64>) {
        if self.empty {
            (i64::MAX, i64::MIN, self.excluded)
        } else {
            (
                self.low.unwrap_or(i64::MIN),
                self.high.unwrap_or(i64::MAX),
                self.excluded,
            )
        }
    }
}

/// Matches the token shapes handled by [`try_execute_rowid_count_sql`].
///
/// Only the canonical `count(*)` spelling is matched so the output column
/// name stays exactly what the parser produces for it; anything with extra
/// whitespace, aliases or different clauses falls back to the parser and the
/// general executor.
fn rowid_count_plan(sql: &str) -> Option<RowidCountPlan> {
    fn parse_integer(tokens: &[lexer::Token], index: &mut usize) -> Option<i64> {
        let negative = match tokens.get(*index).map(|token| &token.kind) {
            Some(TokenKind::Punct(Punct::Minus)) => {
                *index += 1;
                true
            }
            Some(TokenKind::Punct(Punct::Plus)) => {
                *index += 1;
                false
            }
            _ => false,
        };
        match tokens.get(*index).map(|token| &token.kind) {
            Some(TokenKind::Integer(value)) => {
                *index += 1;
                if negative {
                    value.checked_neg()
                } else {
                    Some(*value)
                }
            }
            Some(TokenKind::IntegerText { text, hex }) if negative && !hex => {
                // The only oversized decimal integer literal SQLite accepts
                // as an integer is `-9223372036854775808`.
                let digits: String = text.chars().filter(|c| *c != '_').collect();
                if digits.trim_start_matches('0') == "9223372036854775808" {
                    *index += 1;
                    Some(i64::MIN)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    fn parse_comparison(tokens: &[lexer::Token], index: &mut usize) -> Option<RowidComparison> {
        let TokenKind::Punct(punct) = &tokens.get(*index)?.kind else {
            return None;
        };
        let op = match punct {
            Punct::Eq => RowidComparison::Eq,
            Punct::NotEq => RowidComparison::NotEq,
            Punct::Lt => RowidComparison::Lt,
            Punct::LtEq => RowidComparison::LtEq,
            Punct::Gt => RowidComparison::Gt,
            Punct::GtEq => RowidComparison::GtEq,
            _ => return None,
        };
        *index += 1;
        Some(op)
    }

    fn add_column(columns: &mut Vec<String>, name: &str) {
        if !columns
            .iter()
            .any(|column| column.eq_ignore_ascii_case(name))
        {
            columns.push(name.to_owned());
        }
    }

    let tokens = lexer::tokenize(sql).ok()?;
    let mut index = 0usize;
    if !matches!(
        tokens.get(index).map(|token| &token.kind),
        Some(TokenKind::Keyword(Keyword::Select))
    ) {
        return None;
    }
    index += 1;
    let count = tokens.get(index)?;
    index += 1;
    let TokenKind::Ident(count_text) = &count.kind else {
        return None;
    };
    if !count_text.eq_ignore_ascii_case("count") {
        return None;
    }
    let lparen = tokens.get(index)?;
    let star = tokens.get(index + 1)?;
    let rparen = tokens.get(index + 2)?;
    if lparen.kind != TokenKind::Punct(Punct::LParen)
        || star.kind != TokenKind::Punct(Punct::Star)
        || rparen.kind != TokenKind::Punct(Punct::RParen)
        || count.end != lparen.start
        || lparen.end != star.start
        || star.end != rparen.start
    {
        return None;
    }
    let output = format!("{count_text}(*)");
    index += 3;
    if !matches!(
        tokens.get(index).map(|token| &token.kind),
        Some(TokenKind::Keyword(Keyword::From))
    ) {
        return None;
    }
    index += 1;
    let TokenKind::Ident(table) = &tokens.get(index)?.kind else {

    // Check for JOIN query pattern early
    // If the query has a JOIN, we fall through to normal execution.
    // The rowid count fast path currently handles single-table queries;
    // join queries are handled by the regular executor path.
    if sql.to_uppercase().contains("JOIN") {
        // Fall through to normal path; join support coming in a future enhancement.
    }
        return None;
    };
    let table = table.clone();
    index += 1;
    if !matches!(
        tokens.get(index).map(|token| &token.kind),
        Some(TokenKind::Keyword(Keyword::Where))
    ) {
        return None;
    }
    index += 1;

    let mut columns = Vec::new();
    let mut range = RowidRangeBuilder::new();
    loop {
        match tokens.get(index).map(|token| &token.kind) {
            Some(TokenKind::Ident(name)) => {
                let name = name.clone();
                index += 1;
                if matches!(
                    tokens.get(index).map(|token| &token.kind),
                    Some(TokenKind::Keyword(Keyword::Between))
                ) {
                    index += 1;
                    let low = parse_integer(&tokens, &mut index)?;
                    if !matches!(
                        tokens.get(index).map(|token| &token.kind),
                        Some(TokenKind::Keyword(Keyword::And))
                    ) {
                        return None;
                    }
                    index += 1;
                    let high = parse_integer(&tokens, &mut index)?;
                    add_column(&mut columns, &name);
                    range.between(low, high);
                } else {
                    let op = parse_comparison(&tokens, &mut index)?;
                    let value = parse_integer(&tokens, &mut index)?;
                    add_column(&mut columns, &name);
                    range.compare(op, true, value);
                }
            }
            Some(
                TokenKind::Integer(_)
                | TokenKind::IntegerText { .. }
                | TokenKind::Punct(Punct::Plus | Punct::Minus),
            ) => {
                let value = parse_integer(&tokens, &mut index)?;
                let op = parse_comparison(&tokens, &mut index)?;
                let TokenKind::Ident(name) = &tokens.get(index)?.kind else {
                    return None;
                };
                let name = name.clone();
                index += 1;
                add_column(&mut columns, &name);
                range.compare(op, false, value);
            }
            _ => return None,
        }
        if matches!(
            tokens.get(index).map(|token| &token.kind),
            Some(TokenKind::Keyword(Keyword::And))
        ) {
            index += 1;
            continue;
        }
        break;
    }

    // Optional trailing semicolon, then end of input.
    if matches!(
        tokens.get(index).map(|token| &token.kind),
        Some(TokenKind::Punct(Punct::Semicolon))
    ) {
        index += 1;
    }
    if !matches!(
        tokens.get(index).map(|token| &token.kind),
        Some(TokenKind::Eof)
    ) {
        return None;
    }
    if table.eq_ignore_ascii_case("sqlite_schema")
        || table.eq_ignore_ascii_case("sqlite_master")
        || table.eq_ignore_ascii_case("sqlite_temp_schema")
        || table.eq_ignore_ascii_case("sqlite_temp_master")
    {
        return None;
    }
    let (low, high, excluded) = range.finish();
    Some(RowidCountPlan {
        table,
        columns,
        low,
        high,
        excluded,
        output,
    })
}

/// The rowid-relevant shape of a `CREATE TABLE` schema statement.
struct TableSchemaInfo {
    columns: Vec<String>,
    rowid_alias: Option<String>,
    without_rowid: bool,
}

/// Parses the common `CREATE TABLE t(c TYPE [PRIMARY KEY], ...)` schema
/// statement without invoking the full SQL parser.
///
/// Returns `None` for any other schema syntax, so the caller falls back to
/// the full parser and keeps its validation and error behavior unchanged.
fn simple_table_schema(sql: &str) -> Option<TableSchemaInfo> {
    fn skip_space(bytes: &[u8], pos: &mut usize) {
        while bytes
            .get(*pos)
            .is_some_and(u8::is_ascii_whitespace)
        {
            *pos += 1;
        }
    }
    fn eat_keyword(bytes: &[u8], pos: &mut usize, keyword: &[u8]) -> bool {
        let mut probe = *pos;
        skip_space(bytes, &mut probe);
        let end = probe + keyword.len();
        if end > bytes.len()
            || !bytes[probe..end].eq_ignore_ascii_case(keyword)
            || bytes
                .get(end)
                .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
        {
            return false;
        }
        *pos = end;
        true
    }
    fn parse_ident<'a>(bytes: &'a [u8], pos: &mut usize) -> Option<&'a str> {
        skip_space(bytes, pos);
        let start = *pos;
        let first = *bytes.get(start)?;
        if !(first.is_ascii_alphabetic() || first == b'_') {
            return None;
        }
        let mut end = start + 1;
        while bytes
            .get(end)
            .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
        {
            end += 1;
        }
        *pos = end;
        std::str::from_utf8(&bytes[start..end]).ok()
    }
    fn expect_char(bytes: &[u8], pos: &mut usize, expected: u8) -> bool {
        skip_space(bytes, pos);
        if bytes.get(*pos) == Some(&expected) {
            *pos += 1;
            true
        } else {
            false
        }
    }

    let bytes = sql.as_bytes();
    let mut pos = 0usize;
    if !eat_keyword(bytes, &mut pos, b"CREATE") || !eat_keyword(bytes, &mut pos, b"TABLE") {
        return None;
    }
    parse_ident(bytes, &mut pos)?;
    if !expect_char(bytes, &mut pos, b'(') {
        return None;
    }
    let mut columns: Vec<String> = Vec::new();
    let mut rowid_alias: Option<String> = None;
    loop {
        let name = parse_ident(bytes, &mut pos)?;
        if columns.iter().any(|other| other.eq_ignore_ascii_case(name)) {
            return None;
        }
        columns.push(name.to_owned());
        let type_name = parse_ident(bytes, &mut pos)?;
        let mut primary = false;
        if eat_keyword(bytes, &mut pos, b"PRIMARY") {
            if !eat_keyword(bytes, &mut pos, b"KEY") {
                return None;
            }
            primary = true;
        }
        if primary {
            if rowid_alias.is_some() || !type_name.eq_ignore_ascii_case("integer") {
                return None;
            }
            rowid_alias = Some(name.to_owned());
        }
        skip_space(bytes, &mut pos);
        match bytes.get(pos) {
            Some(b',') => {
                pos += 1;
            }
            Some(b')') => {
                pos += 1;
                break;
            }
            _ => return None,
        }
    }
    skip_space(bytes, &mut pos);
    if bytes.get(pos) == Some(&b';') {
        pos += 1;
        skip_space(bytes, &mut pos);
    }
    if pos != bytes.len() {
        return None;
    }
    Some(TableSchemaInfo {
        columns,
        rowid_alias,
        without_rowid: false,
    })
}

/// Resolves the only object in the main schema to a table root when it is the
/// queried table and every predicate column resolves to its rowid.
///
/// Restricting this fast path to a single-object schema keeps schema validation
/// behavior identical: the one schema statement is still parsed and checked as
/// a CREATE TABLE.
fn rowid_count_root(pager: &mut Pager, plan: &RowidCountPlan) -> Result<Option<u32>> {
    if pager.temp_pager_mut().is_some() || !pager.attached_databases().is_empty() {
        return Ok(None);
    }
    pager.revalidate_external_changes()?;
    let rows = table::scan(pager, 1)?;
    let [(_rowid, values)] = rows.as_slice() else {
        return Ok(None);
    };
    let [
        Value::Text(kind),
        Value::Text(name),
        Value::Text(table_name),
        Value::Integer(root),
        Value::Text(sql),
    ] = values.as_slice()
    else {
        return Ok(None);
    };
    if !kind.eq_ignore_ascii_case("table")
        || table_name.is_empty()
        || !name.eq_ignore_ascii_case(&plan.table)
    {
        return Ok(None);
    }
    let Ok(root) = u32::try_from(*root) else {
        return Ok(None);
    };
    if root < 2 || root > pager.db_size_pages() || schema::is_create_virtual_table(sql) {
        return Ok(None);
    }
    let info = if let Some(info) = simple_table_schema(sql) { info } else {
        let Ok(parsed) = parser::parse_statements(sql) else {
            return Ok(None);
        };
        let [Statement::CreateTable(create)] = parsed.as_slice() else {
            return Ok(None);
        };
        TableSchemaInfo {
            columns: create
                .def
                .columns
                .iter()
                .map(|column| column.name.clone())
                .collect(),
            rowid_alias: create
                .def
                .columns
                .iter()
                .find(|column| column.rowid_alias)
                .map(|column| column.name.clone()),
            without_rowid: create.def.without_rowid,
        }
    };
    if !plan
        .columns
        .iter()
        .all(|column| schema_column_is_rowid(&info, column))
    {
        return Ok(None);
    }
    Ok(Some(root))
}

/// Whether `column` refers to the rowid of a table with the given schema.
fn schema_column_is_rowid(info: &TableSchemaInfo, column: &str) -> bool {
    if info.without_rowid {
        return false;
    }
    if info
        .rowid_alias
        .as_ref()
        .is_some_and(|alias| alias.eq_ignore_ascii_case(column))
    {
        return true;
    }
    eval::is_rowid_name(column)
        && !info
            .columns
            .iter()
            .any(|declared| declared.eq_ignore_ascii_case(column))
}

/// Counts the rows whose rowid is within the plan's inclusive range using the
/// validated table-leaf cell metadata, without reading row payloads.
fn run_rowid_count(
    pager: &mut Pager,
    root: u32,
    plan: &RowidCountPlan,
) -> Result<i64> {
    let visited = btree::TableCursor::count_rows_in_range(pager, root, plan.low, plan.high)?;
    let mut count = visited;
    for &excluded in &plan.excluded {
        if count == 0 {
            break;
        }
        if excluded >= plan.low && excluded <= plan.high {
            let found = btree::TableCursor::count_rows_in_range(pager, root, excluded, excluded)?;
            count = count.saturating_sub(found);
        }
    }
    if !plan.table.is_empty() {
        pager.record_scan(&plan.table, None, visited);
    }
    Ok(count)
}

fn run_rowid_count_statement(
    pager: &mut Pager,
    root: u32,
    plan: &RowidCountPlan,
) -> Result<QueryResult> {
    vtab::fts5_clear_state();
    pager.exec_check()?;
    pager.enter_statement();
    let result = (|| {
        let count = run_rowid_count(pager, root, plan)?;
        sequence::finish_statement(pager)?;
        Ok(QueryResult {
            columns: vec![plan.output.clone()],
            rows: vec![vec![Value::Integer(count)]],
        })
    })();
    pager.leave_statement();
    result
}

fn run_rowid_count_guarded(
    pager: &mut Pager,
    root: u32,
    plan: &RowidCountPlan,
) -> Result<QueryResult> {
    let _now = eval::functions::date::StatementNowGuard::enter();
    let _shell_state = eval::functions::shell::StatementStateGuard::enter();
    let _encoding = record::enter_text_encoding(pager.header().text_encoding);
    if !pager.is_writable() {
        return run_rowid_count_statement(pager, root, plan);
    }
    if !pager.in_transaction() {
        pager.begin()?;
        return match run_rowid_count_statement(pager, root, plan) {
            Ok(result) => {
                if let Err(err) = finish_statement_foreign_keys(pager)
                    .and_then(|()| check_commit_foreign_keys_for_commit(pager))
                {
                    let _ = pager.rollback();
                    return Err(err);
                }
                pager.commit_transaction()?;
                Ok(result)
            }
            Err(err) => {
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
    run_rowid_count_statement(pager, root, plan)
}

/// Runs a simple `SELECT count(*) FROM t WHERE <rowid predicates>` directly
/// over a rowid range when the main schema has a single table.
///
/// The WHERE clause must be a conjunction of integer comparisons or
/// `BETWEEN` predicates over the rowid (an `INTEGER PRIMARY KEY` alias or an
/// unshadowed `rowid`/`_rowid_`/`oid`). Returns `None` when the query does
/// not match this shape or needs the general path.
pub fn try_execute_rowid_count_sql(
    pager: &mut Pager,
    sql: &str,
) -> Result<Option<QueryResult>> {
    let Some(plan) = rowid_count_plan(sql) else {
        return Ok(None);
    };
    let Some(root) = rowid_count_root(pager, &plan)? else {
        return Ok(None);
    };
    let _active = enter_statement(ActiveStatement {
        sql: sql.to_owned(),
        ncol: 1,
        readonly: true,
    });
    pager.begin_exec();
    let result = run_rowid_count_guarded(pager, root, &plan);
    pager.end_exec();
    result.map(Some)
}

/// The validated inputs for streaming a single-table SELECT into a sink.
struct RowStreamPlan {
    info: TableInfo,
    layout: ColumnLayout,
    bounds: Option<(Option<i64>, Option<i64>)>,
    decode_columns: Option<Vec<usize>>,
    aggregate_query: bool,
    has_limit: bool,
}

/// Runs a SELECT through the streaming vectorized path, delivering rows to
/// `sink` before any runtime error that a later row raises.
///
/// Returns `None` before calling `sink` whenever the query is outside the
/// streaming fast path, so the caller can execute the ordinary path once.
/// This mirrors `execute_select_streaming`; the difference is that a batch
/// whose projection or filter fails is retried row by row so rows evaluated
/// before the failing row still reach the sink.
fn execute_select_streaming_rows(
    pager: &mut Pager,
    select: &Select,
    sink: &mut dyn RowSink,
) -> Result<Option<()>> {
    check_join_tables(&select.from)?;
    if !vector_enabled() {
        return Ok(None);
    }
    let Some(plan) = prepare_row_stream(pager, select)? else {
        return Ok(None);
    };
    if plan.aggregate_query || plan.has_limit {
        return Ok(None);
    }
    let Some(expressions) = vector_item_expressions(select, &plan.info, false) else {
        return Ok(None);
    };
    let columns = output_columns(&vector_source(&plan.info), select)?;
    let project = Project::new(expressions);
    let mut input = vector_input(
        &plan.info,
        &plan.layout,
        select.filter.as_ref(),
        plan.bounds,
        plan.decode_columns.as_deref(),
    )?;

    sink.columns(&columns)?;
    while let Some(scanned) = input.scan.next_batch(pager)? {
        let batch = match &input.filter {
            Some(filter) => match filter.apply(&scanned, &input.layout) {
                Ok(filtered) => {
                    drop(scanned);
                    filtered
                }
                Err(first_err) => {
                    for logical in 0..scanned.len() {
                        let single = scanned.take(&[logical as u32]);
                        let filtered = filter.apply(&single, &input.layout)?;
                        if !filtered.is_empty() {
                            project_batch_with_partial_rows(&project, &input.layout, &filtered, sink)?;
                        }
                    }
                    return Err(first_err);
                }
            },
            None => scanned,
        };
        project_batch_with_partial_rows(&project, &input.layout, &batch, sink)?;
    }
    Ok(Some(()))
}

/// Projects one batch, falling back to row-at-a-time projection when the
/// batch projection raises a runtime error, so earlier rows are delivered.
fn project_batch_with_partial_rows(
    project: &Project,
    layout: &ColumnLayout,
    batch: &Batch,
    sink: &mut dyn RowSink,
) -> Result<()> {
    match project.apply(batch, layout) {
        Ok(projected) => deliver_projected(projected, sink),
        Err(first_err) => {
            for logical in 0..batch.len() {
                let single = batch.take(&[logical as u32]);
                let projected = project.apply(&single, layout)?;
                deliver_projected(projected, sink)?;
            }
            Err(first_err)
        }
    }
}

/// Delivers one projected batch to the sink using the bulk path when the
/// single-column batch has an identity selection.
fn deliver_projected(projected: Batch, sink: &mut dyn RowSink) -> Result<()> {
    if projected.width() == 1 && projected.len() == projected.physical_len() {
        sink.column(projected.physical_column(0).unwrap_or(&[]))
    } else {
        projected.for_each_row(|row| sink.row(row))
    }
}

/// Runs the vectorized single-table SELECT shape checks once.
///
/// Returns `None` whenever anything is outside the fast path, so the caller
/// can fall back to buffered execution.
#[allow(clippy::too_many_lines)]
fn prepare_row_stream(pager: &mut Pager, select: &Select) -> Result<Option<RowStreamPlan>> {
    if select.with.is_some()
        || select.distinct
        || !select.window_defs.is_empty()
        || select.from.len() != 1
    {
        return Ok(None);
    }
    let aggregate_query = is_aggregate_query(select);
    let has_limit = select.limit.is_some() || select.offset.is_some();
    if has_limit && aggregate_query {
        return Ok(None);
    }
    if !select.order_by.is_empty() && !aggregate_query && !has_limit {
        return Ok(None);
    }
    if has_limit && select.order_by.is_empty() {
        return Ok(None);
    }
    let table_ref = &select.from[0];
    if table_ref
        .schema
        .as_deref()
        .is_some_and(|schema| !schema.eq_ignore_ascii_case("main"))
    {
        return Ok(None);
    }
    if !matches!(table_ref.source, TableSource::Table(_))
        || table_ref.join != JoinKind::Plain
        || !matches!(table_ref.constraint, JoinConstraint::None)
        || !table_ref.column_aliases.is_empty()
        || table_ref.indexed_by.is_some()
    {
        return Ok(None);
    }
    if table_ref.schema.is_none() {
        let name = table_ref.table_name().unwrap_or_default();
        if name.eq_ignore_ascii_case("sqlite_temp_schema")
            || name.eq_ignore_ascii_case("sqlite_temp_master")
            || temp_has_object(pager, name)?
        {
            return Ok(None);
        }
        for index in 0..pager.attached_databases().len() {
            if let Some(sub) = pager.attached_mut(index)
                && schema_has_object(sub, name)?
            {
                return Ok(None);
            }
        }
    }
    let Ok(info) = table_info(pager, table_ref) else {
        return Ok(None);
    };
    if info.without_rowid || info.vtab.is_some() {
        return Ok(None);
    }
    if info
        .def
        .as_ref()
        .is_some_and(|def| def.columns.iter().any(|column| column.generated.is_some()))
    {
        return Ok(None);
    }

    if !select.items.iter().all(|item| match item {
        SelectItem::Wildcard(qualifier) => qualifier
            .as_deref()
            .is_none_or(|qualifier| qualifier.eq_ignore_ascii_case(&info.name)),
        SelectItem::Expr { expr, .. } => vector_expr_supported(expr, &info),
    }) || select
        .filter
        .as_ref()
        .is_some_and(|expr| !vector_expr_supported(expr, &info))
        || select.group_by.iter().any(|expr| {
            resolve_order_expr(expr, select)
                .map_or(true, |resolved| !vector_expr_supported(&resolved, &info))
        })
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
        has_rowid: !info.without_rowid,
    };
    if select
        .filter
        .as_ref()
        .is_some_and(|filter| or_probes(filter, &info, None).is_some())
    {
        return Ok(None);
    }
    let bounds = select
        .filter
        .as_ref()
        .and_then(|filter| rowid_bounds(filter, &info));
    if bounds.is_none()
        && select
            .filter
            .as_ref()
            .is_some_and(|filter| best_index_range(filter, &info, None, None).is_some())
    {
        return Ok(None);
    }
    let needed = NeededColumns::collect(select);
    if preferred_covering_index(&info, &needed, select.filter.as_ref()).is_some() {
        return Ok(None);
    }

    let decode_columns = row_stream_decode_columns(select, &info);
    Ok(Some(RowStreamPlan {
        info,
        layout,
        bounds,
        decode_columns,
        aggregate_query,
        has_limit,
    }))
}

/// Physical columns referenced by a streamed single-table SELECT.
///
/// Returns `None` when every column has to be decoded: a wildcard, an
/// unsupported expression, or a name that does not map to a declared column
/// (such as a rowid pseudo-column).
fn row_stream_decode_columns(select: &Select, info: &TableInfo) -> Option<Vec<usize>> {
    #[derive(Default)]
    struct Collector {
        wildcard: bool,
        unsupported: bool,
        names: std::collections::BTreeSet<String>,
    }

    impl Collector {
        fn add(&mut self, expr: &Expr) {
            match expr {
                Expr::Column { name, .. } => {
                    if name == "*" {
                        self.wildcard = true;
                    } else {
                        self.names.insert(name.clone());
                    }
                }
                Expr::Literal(_) | Expr::TriggerValue { .. } | Expr::Parameter(_) => {}
                Expr::Unary { expr, .. }
                | Expr::Parenthesized(expr)
                | Expr::Collate { expr, .. }
                | Expr::Cast { expr, .. } => self.add(expr),
                Expr::Binary { left, right, .. } => {
                    self.add(left);
                    self.add(right);
                }
                Expr::Between {
                    expr, low, high, ..
                } => {
                    self.add(expr);
                    self.add(low);
                    self.add(high);
                }
                Expr::InList { expr, list, .. } => {
                    self.add(expr);
                    for item in list {
                        self.add(item);
                    }
                }
                Expr::Function { args, order_by, .. } => {
                    for arg in args {
                        if let Expr::Column { name, .. } = arg
                            && name == "*"
                        {
                            continue;
                        }
                        self.add(arg);
                    }
                    for term in order_by {
                        self.add(&term.expr);
                    }
                }
                Expr::Like {
                    expr,
                    pattern,
                    escape,
                } => {
                    self.add(expr);
                    self.add(pattern);
                    if let Some(escape) = escape {
                        self.add(escape);
                    }
                }
                Expr::Case {
                    base,
                    whens,
                    else_expr,
                } => {
                    if let Some(base) = base {
                        self.add(base);
                    }
                    for (when, then) in whens {
                        self.add(when);
                        self.add(then);
                    }
                    if let Some(else_expr) = else_expr {
                        self.add(else_expr);
                    }
                }
                Expr::Raise { message, .. } => {
                    if let Some(message) = message {
                        self.add(message);
                    }
                }
                Expr::Filter { function, filter } => {
                    self.add(function);
                    self.add(filter);
                }
                Expr::Subquery(_)
                | Expr::Exists { .. }
                | Expr::InSubquery { .. }
                | Expr::InTable { .. }
                | Expr::Row(_)
                | Expr::Window { .. } => self.unsupported = true,
            }
        }
    }

    let mut collector = Collector::default();
    for item in &select.items {
        match item {
            SelectItem::Wildcard(_) => collector.wildcard = true,
            SelectItem::Expr { expr, .. } => collector.add(expr),
        }
    }
    if let Some(filter) = &select.filter {
        collector.add(filter);
    }
    for expr in &select.group_by {
        match resolve_order_expr(expr, select) {
            Ok(resolved) => collector.add(&resolved),
            Err(_) => return None,
        }
    }
    if let Some(having) = &select.having {
        collector.add(having);
    }
    for term in &select.order_by {
        match resolve_order_expr(&term.expr, select) {
            Ok(resolved) => collector.add(&resolved),
            Err(_) => return None,
        }
    }
    if !select.window_defs.is_empty() {
        collector.unsupported = true;
    }
    if collector.wildcard || collector.unsupported {
        return None;
    }

    let mut columns = Vec::with_capacity(collector.names.len());
    for name in &collector.names {
        let index = info
            .columns
            .iter()
            .position(|column| column.eq_ignore_ascii_case(name))?;
        columns.push(index);
    }
    columns.sort_unstable();
    columns.dedup();
    Some(columns)
}

fn execute_select_streaming_guarded(
    pager: &mut Pager,
    select: &Select,
    sink: &mut dyn RowSink,
) -> Result<StreamingOutcome> {
    // `now` must be the same for every date/time function in the statement.
    let _now = eval::functions::date::StatementNowGuard::enter();
    // Shell extension functions keep per-statement state (stmtrand).
    let _shell_state = eval::functions::shell::StatementStateGuard::enter();
    // Text comparisons and encodings follow the database's encoding for the
    // whole statement, including nested subqueries and triggers.
    let _encoding = record::enter_text_encoding(pager.header().text_encoding);

    if !pager.is_writable() {
        return stream_or_buffer(pager, select, sink);
    }

    if !pager.in_transaction() {
        pager.begin()?;
        return match stream_or_buffer(pager, select, sink) {
            Ok(outcome) => {
                if let Err(err) = finish_statement_foreign_keys(pager)
                    .and_then(|()| check_commit_foreign_keys_for_commit(pager))
                {
                    let _ = pager.rollback();
                    return Err(err);
                }
                pager.commit_transaction()?;
                Ok(outcome)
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

    // Inside an explicit transaction, SELECTs never write, so they do not
    // need the statement savepoint.
    stream_or_buffer(pager, select, sink)
}

/// A subquery's cached result: column metadata and rows.
pub(in crate::exec) type CachedSubquery = (Vec<eval::SubqueryColumn>, Vec<Vec<Value>>);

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
pub(in crate::exec) struct RecursiveBinding {
    name: String,
    columns: Vec<String>,
    collations: Vec<Collation>,
    affinities: Vec<Affinity>,
    values: Vec<Value>,
}

/// Pops a recursive binding when the arm that pushed it finishes.
pub(in crate::exec) struct BindingGuard;

impl Drop for BindingGuard {
    fn drop(&mut self) {
        RECURSIVE_BINDINGS.with(|bindings| {
            bindings.borrow_mut().pop();
        });
    }
}

/// Name of the savepoint that isolates one statement inside a transaction.
pub(in crate::exec) const STATEMENT_SAVEPOINT: &str = "__rusty_statement__";

/// Which database a name resolves to.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::exec) enum DatabaseTarget {
    /// The main database.
    Main,
    /// An attached database, by attach-order index.
    Attached(usize),
    /// The connection's TEMP database.
    Temp,
}

impl DatabaseTarget {
    fn is_main(self) -> bool {
        matches!(self, Self::Main)
    }
}

/// An ORDER BY key with the collation and database encoding used to
/// compare it.
pub(in crate::exec) type SortKey = (Value, Collation, TextEncoding);

/// A projected row paired with its ORDER BY keys.
pub(in crate::exec) type KeyedRow = (Vec<SortKey>, Vec<Value>);

pub(in crate::exec) struct Source {
    pub(in crate::exec) tables: Vec<SourceTable>,
    pub(in crate::exec) rows: Vec<SourceRow>,
}

pub(in crate::exec) struct SourceTable {
    pub(in crate::exec) name: String,
    pub(in crate::exec) columns: Vec<String>,
    pub(in crate::exec) collations: Vec<Collation>,
    pub(in crate::exec) affinities: Vec<Affinity>,
    /// Declared column types, `None` when the source did not declare one.
    types: Vec<Option<String>>,
    /// Columns hidden from `*` and unqualified lookup by `USING`/`NATURAL`.
    pub(in crate::exec) hidden: Vec<bool>,
    /// Columns hidden from `*` only (virtual-table hidden columns).
    wildcard_hidden: Vec<bool>,
    /// Per-column value override for merged join columns.
    merged: Vec<Option<MergeExpr>>,
    /// Whether this source has a rowid at all (false for derived tables and
    /// WITHOUT ROWID tables). A rowid-capable source keeps that identity even
    /// when a row is NULL-extended by an outer join.
    pub(in crate::exec) has_rowid: bool,
    /// Auxiliary-function context when this source is a virtual table that
    /// provides one.
    pub(in crate::exec) aux: Option<Rc<dyn crate::ext::Auxiliary>>,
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
            types: vec![None; width],
            hidden: vec![false; width],
            wildcard_hidden: vec![false; width],
            merged: vec![None; width],
            has_rowid: false,
            aux: None,
        }
    }

    /// Attaches the auxiliary-function context of a scanned cursor.
    fn with_aux(mut self, aux: Option<Rc<dyn crate::ext::Auxiliary>>) -> Self {
        self.aux = aux;
        self
    }

    /// Sets the declared type of each column.
    fn with_types(mut self, types: Vec<Option<String>>) -> Self {
        let width = self.columns.len();
        let mut types = types;
        types.resize(width, None);
        self.types = types;
        self
    }

    /// Marks the source as backed by a rowid table.
    fn with_rowid(mut self, has_rowid: bool) -> Self {
        self.has_rowid = has_rowid;
        self
    }

    /// Whether column `index` is part of `*` and unqualified lookup.
    fn is_visible(&self, index: usize) -> bool {
        !self.hidden.get(index).copied().unwrap_or(false)
    }

    /// Collation of the value an unqualified reference to `index` sees: the
    /// merged column's metadata when there is one, else the column's own.
    fn effective_collation(&self, index: usize) -> Option<Collation> {
        self.merged
            .get(index)
            .and_then(Option::as_ref)
            .and_then(MergeExpr::collation)
            .or_else(|| self.collations.get(index).copied())
    }

    /// Whether column `index` is part of `*`.
    fn is_wildcard_visible(&self, index: usize) -> bool {
        self.is_visible(index) && !self.wildcard_hidden.get(index).copied().unwrap_or(false)
    }
}

/// How a merged `USING` column gets its value.
#[derive(Clone)]
pub(in crate::exec) enum MergeExpr {
    /// The raw value at a global column index, with the metadata the merged
    /// column exposes (which can differ from the left column's for a RIGHT
    /// join).
    Column {
        index: usize,
        collation: Option<Collation>,
        affinity: Option<Affinity>,
    },
    /// The first non-NULL of two expressions.
    Coalesce(Box<MergeExpr>, Box<MergeExpr>),
}

impl MergeExpr {
    fn eval(&self, values: &[Value]) -> Value {
        match self {
            Self::Column { index, .. } => values.get(*index).cloned().unwrap_or(Value::Null),
            Self::Coalesce(left, right) => match left.eval(values) {
                Value::Null => right.eval(values),
                value => value,
            },
        }
    }

    /// Collation exposed by the merged column.
    fn collation(&self) -> Option<Collation> {
        match self {
            Self::Column { collation, .. } => *collation,
            // A FULL join's merged column keeps the left result column's
            // comparison rules, even when the value comes from the right.
            Self::Coalesce(left, _) => left.collation(),
        }
    }

    /// Affinity exposed by the merged column.
    fn affinity(&self) -> Option<Affinity> {
        match self {
            Self::Column { affinity, .. } => *affinity,
            Self::Coalesce(left, _) => left.affinity(),
        }
    }
}

pub(in crate::exec) struct SourceRow {
    values: Vec<Value>,
    /// One entry per source table; `None` for derived tables and unmatched
    /// outer-join rows.
    rowids: Vec<Option<i64>>,
}

/// One row of the relation window functions run over: a source row, or a
/// group of source rows for a grouped query.
pub(in crate::exec) struct EvalRow {
    /// Source row index for a plain row.
    row: Option<usize>,
    /// Source row indexes for a grouped row.
    group: Option<Vec<usize>>,
    /// Index into `group` of the row bare columns read from: the row of the
    /// query's `min()`/`max()` extremum when there is one.
    bare_row: Option<usize>,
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

/// The executor's subquery hook: run the query against the pager in the
/// enclosing scope.
pub(in crate::exec) struct ExecutorHooks<'a> {
    pager: &'a mut Pager,
}

impl SubqueryHooks for ExecutorHooks<'_> {
    fn call_function(&mut self, name: &str, args: &[Value]) -> Option<Result<Value>> {
        if let Some(result) = self.pager.call_dynamic(name, args) {
            return Some(result);
        }
        if name.eq_ignore_ascii_case("rtreecheck") {
            Some(vtab::rtreecheck(self.pager, args))
        } else {
            None
        }
    }

    fn check_control(&mut self) -> Result<()> {
        self.pager.exec_check()
    }

    fn resolve_collation(&mut self, name: &str) -> Option<Collation> {
        self.pager.resolve_collation("main", name)
    }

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
                let (result, metas) = execute_compound_output(self.pager, compound, Some(context))?;
                let columns = metas
                    .iter()
                    .map(|meta| eval::SubqueryColumn {
                        affinity: meta.affinity,
                        collation: meta.collation,
                    })
                    .collect();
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

    fn run_sql(&mut self, sql: &str) -> Result<QueryResult> {
        dispatch::execute(self.pager, sql)
    }

    fn database_filename(&self) -> Option<String> {
        self.pager
            .path()
            .map(|path| path.to_string_lossy().into_owned())
    }
}

/// One output column's metadata, used when a subquery result is compared.
#[derive(Debug, Clone, Default)]
pub(in crate::exec) struct ColumnMeta {
    affinity: Option<Affinity>,
    collation: Option<Collation>,
    /// Declared type name for `PRAGMA table_info` on a view.
    type_name: String,
}

/// A select's rows plus the metadata of each output column.
pub(in crate::exec) struct SelectOutput {
    result: QueryResult,
    columns: Vec<ColumnMeta>,
}

/// A scan plus its optional filter, shared by both pipeline shapes.
pub(in crate::exec) struct VectorInput {
    scan: TableScan,
    filter: Option<Filter>,
    layout: ColumnLayout,
}

/// The family a window function belongs to.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::exec) enum WindowKind {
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
pub(in crate::exec) const WINDOW_ONLY_FUNCTIONS: &[&str] = &[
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

/// A frame bound with its offset already evaluated and checked.
#[derive(Clone)]
pub(in crate::exec) enum CompiledBound {
    UnboundedPreceding,
    Preceding(Value),
    CurrentRow,
    Following(Value),
    UnboundedFollowing,
}

/// A frame ready to be applied to a sorted partition.
pub(in crate::exec) struct CompiledFrame {
    units: FrameUnits,
    start: CompiledBound,
    end: CompiledBound,
    exclude: FrameExclude,
}

/// The per-window state used while filling in values for each partition.
pub(in crate::exec) struct WindowRun<'a> {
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
                    self.pager.header().text_encoding,
                )
            });
        }
        let n = sorted.len();
        let (groups, group_of) = peer_groups(
            &sorted,
            self.order_keys,
            self.order_collations,
            self.spec.order_by.is_empty(),
            self.pager.header().text_encoding,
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
        // min()/max() compare with the collation of their argument, exactly
        // like the non-window aggregate.
        let collation = if matches!(lower.as_str(), "min" | "max") {
            scope_collation(&self.args[0], &self.source.tables, self.outer)
        } else {
            Collation::default()
        };
        let mut accumulator = Accumulator::new(self.name, None)?.with_collation(collation);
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
                accumulator.step(&Value::Integer(1));
                continue;
            }
            let value = eval_eval_row(
                &self.args[0],
                eval_row,
                self.source,
                self.outer,
                &mut *self.pager,
            )?;
            if self.args.len() == 2 {
                // `group_concat(x, sep)` uses the separator of the row being
                // appended, not one separator for the whole frame.
                let separator = eval_eval_row(
                    &self.args[1],
                    eval_row,
                    self.source,
                    self.outer,
                    &mut *self.pager,
                )?;
                accumulator.step_concat(&value, Some(&separator));
            } else {
                accumulator.step(&value);
            }
        }
        accumulator.finish()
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
                let ordering = value.sort_cmp_with_encoding(
                    &boundary,
                    collation,
                    self.pager.header().text_encoding,
                );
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
                let ordering = value.sort_cmp_with_encoding(
                    &boundary,
                    collation,
                    self.pager.header().text_encoding,
                );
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

pub(in crate::exec) struct TableInfo {
    name: String,
    /// Real table name, without the FROM alias, for statistics lookups.
    source_name: String,
    root: u32,
    columns: Vec<String>,
    collations: Vec<Collation>,
    affinities: Vec<Affinity>,
    /// Declared column types, `None` when the table did not declare one.
    types: Vec<Option<String>>,
    alias_indices: Vec<usize>,
    indexes: Vec<IndexInfo>,
    /// Index name per index root page, for `sqlite_stat1` lookups.
    index_names: Vec<(u32, String)>,
    /// Parsed `sqlite_stat1` (empty when the database was never analyzed).
    stats: Statistics,
    /// `INDEXED BY` / `NOT INDEXED` on this FROM item.
    index_choice: Option<IndexChoice>,
    without_rowid: bool,
    /// Declared defaults, used to pad records written before ADD COLUMN.
    defaults: Vec<(usize, Expr)>,
    /// Table definition, for generated columns and `STRICT` metadata.
    def: Option<Rc<TableDef>>,
    /// Set when the table is virtual.
    vtab: Option<VTabInfo>,
}

/// How the right side of a join can be probed.
#[derive(Clone)]
pub(in crate::exec) enum Lookup {
    Rowid,
    Index(IndexInfo),
}

/// One `WITH` scope during expansion.
pub(in crate::exec) struct CteScope {
    defs: Vec<CteDef>,
}

pub(in crate::exec) struct CteDef {
    name: String,
    columns: Vec<String>,
    body: Option<Query>,
    expanded: Option<TableSource>,
    expanding: bool,
}

/// Expands common table expressions, respecting scoping and shadowing.
#[derive(Default)]
pub(in crate::exec) struct CteResolver {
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
        if let Some(rows) = &mut select.values {
            for row in rows {
                for expr in row {
                    self.resolve_expr(expr)?;
                }
            }
        }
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
                TableSource::Function { args, .. }
                | TableSource::TableValuedFunction { args, .. } => {
                    for arg in args {
                        self.resolve_expr(arg)?;
                    }
                }
                TableSource::Join(tables) => self.resolve_from(tables)?,
            }
        }
        Ok(())
    }

    fn resolve_insert(&mut self, insert: &mut Insert) -> Result<()> {
        let pushed = match insert.with.take() {
            Some(with) => {
                self.push(&with)?;
                true
            }
            None => false,
        };
        match &mut insert.source {
            InsertSource::Select(query) => self.resolve_query(query)?,
            InsertSource::Values(rows) => {
                for row in rows {
                    for expr in row {
                        self.resolve_expr(expr)?;
                    }
                }
            }
            InsertSource::DefaultValues => {}
        }
        for upsert in &mut insert.upserts {
            if let Some(target) = &mut upsert.target
                && let Some(filter) = &mut target.filter
            {
                self.resolve_expr(filter)?;
            }
            match &mut upsert.action {
                UpsertAction::DoNothing => {}
                UpsertAction::DoUpdate {
                    assignments,
                    filter,
                } => {
                    for (_, expr) in assignments {
                        self.resolve_expr(expr)?;
                    }
                    if let Some(filter) = filter {
                        self.resolve_expr(filter)?;
                    }
                }
            }
        }
        for item in &mut insert.returning {
            if let SelectItem::Expr { expr, .. } = item {
                self.resolve_expr(expr)?;
            }
        }
        if pushed {
            self.pop();
        }
        Ok(())
    }

    fn resolve_update(&mut self, update: &mut Update) -> Result<()> {
        let pushed = match update.with.take() {
            Some(with) => {
                self.push(&with)?;
                true
            }
            None => false,
        };
        self.resolve_from(&mut update.from)?;
        for assignment in &mut update.assignments {
            self.resolve_expr(&mut assignment.value)?;
        }
        if let Some(filter) = &mut update.filter {
            self.resolve_expr(filter)?;
        }
        for item in &mut update.returning {
            if let SelectItem::Expr { expr, .. } = item {
                self.resolve_expr(expr)?;
            }
        }
        if pushed {
            self.pop();
        }
        Ok(())
    }

    fn resolve_delete(&mut self, delete: &mut Delete) -> Result<()> {
        let pushed = match delete.with.take() {
            Some(with) => {
                self.push(&with)?;
                true
            }
            None => false,
        };
        if let Some(filter) = &mut delete.filter {
            self.resolve_expr(filter)?;
        }
        for item in &mut delete.returning {
            if let SelectItem::Expr { expr, .. } = item {
                self.resolve_expr(expr)?;
            }
        }
        if pushed {
            self.pop();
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

    #[allow(clippy::too_many_lines)]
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
            Expr::Filter { function, filter } => {
                self.resolve_expr(function)?;
                self.resolve_expr(filter)?;
            }
            Expr::InTable {
                expr,
                function_args,
                ..
            } => {
                self.resolve_expr(expr)?;
                for arg in function_args.iter_mut().flatten() {
                    self.resolve_expr(arg)?;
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
pub(in crate::exec) struct RefCount {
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

/// A key that compares rows the way SQLite's UNION deduplication does: NULLs
/// are equal to each other, numeric values compare by value, and text uses
/// each column's collation.
#[derive(Clone)]
pub(in crate::exec) struct RowKey {
    values: Vec<Value>,
    collations: Vec<Collation>,
    encoding: TextEncoding,
}

impl RowKey {
    fn new(values: Vec<Value>, collations: &[Collation], encoding: TextEncoding) -> Self {
        Self {
            values,
            collations: collations.to_vec(),
            encoding,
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
            let ordering = left.sort_cmp_with_encoding(right, collation, self.encoding);
            if ordering != Ordering::Equal {
                return ordering;
            }
        }
        self.values.len().cmp(&other.values.len())
    }
}

/// One queued row of a recursive CTE, ordered by the CTE's ORDER BY terms.
pub(in crate::exec) struct QueueEntry {
    keys: Vec<(Value, Collation, bool)>,
    encoding: TextEncoding,
    sequence: u64,
    row: Vec<Value>,
}

impl Ord for QueueEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        match compare_queue_keys(&self.keys, &other.keys, self.encoding) {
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
pub(in crate::exec) struct RecQueue {
    fifo: VecDeque<Vec<Value>>,
    ordered: Option<BinaryHeap<QueueEntry>>,
    order_terms: Vec<(usize, bool, Collation)>,
    encoding: TextEncoding,
    sequence: u64,
}

impl RecQueue {
    fn new(order_terms: Vec<(usize, bool, Collation)>, encoding: TextEncoding) -> Self {
        let ordered = (!order_terms.is_empty()).then(BinaryHeap::new);
        Self {
            fifo: VecDeque::new(),
            ordered,
            order_terms,
            encoding,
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
                encoding: self.encoding,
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

/// One `USING`/`NATURAL` column pair: global left index, global right index
/// and the collation used to compare them.
pub(in crate::exec) struct UsingPair {
    left: usize,
    right: usize,
    collation: Collation,
}

/// Column names and `(rowid, values)` pairs, with the rowid alias resolved.
pub(in crate::exec) type AliasedRows = (Vec<String>, Vec<(i64, Vec<Value>)>);

#[derive(Clone)]
pub(in crate::exec) struct IndexInfo {
    root: u32,
    column_indices: Vec<usize>,
    /// Comparison rules for the whole index record, including its suffix.
    key_info: KeyInfo,
    unique: bool,
    /// Primary key columns appended after the key on WITHOUT ROWID tables.
    pk_suffix: Vec<usize>,
    /// Partial-index filter (`CREATE INDEX ... WHERE expr`).
    filter: Option<Box<Expr>>,
}

#[allow(clippy::too_many_lines)]
/// One uniqueness constraint an INSERT can collide with.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::exec) enum ConflictSource {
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

/// Allocates rowids for one INSERT, honoring AUTOINCREMENT.
///
/// AUTOINCREMENT counters live on the pager for the whole statement (see
/// [`sequence`]), so nested trigger programs share one counter and only the
/// outermost statement writes it back.
pub(in crate::exec) struct RowidAllocator {
    auto: bool,
    /// Highest rowid used so far, for plain rowid tables.
    base: i64,
    /// AUTOINCREMENT table whose counter this allocator uses.
    table: Option<String>,
}

impl RowidAllocator {
    fn new(pager: &mut Pager, root: u32, def: &TableDef, table_name: &str) -> Result<Self> {
        if def.autoincrement {
            sequence::begin(pager, table_name)?;
            Ok(Self {
                auto: true,
                base: 0,
                table: Some(table_name.to_owned()),
            })
        } else {
            Ok(Self {
                auto: false,
                base: max_rowid(pager, root)?,
                table: None,
            })
        }
    }

    /// Re-reads the user table's highest rowid after a trigger program may
    /// have inserted rows into a plain rowid table.
    ///
    /// AUTOINCREMENT tables need no refresh: every nested insert raises the
    /// shared counter itself.
    fn refresh(&mut self, pager: &mut Pager, root: u32) -> Result<()> {
        if !self.auto {
            self.base = self.base.max(max_rowid(pager, root)?);
        }
        Ok(())
    }

    /// Accounts for an explicit rowid.
    fn explicit(&mut self, pager: &mut Pager, rowid: i64) {
        if self.auto {
            if let Some(table_name) = &self.table {
                sequence::step(pager, table_name, rowid);
            }
        } else {
            self.base = self.base.max(rowid);
        }
    }

    /// Returns the next rowid.
    ///
    /// AUTOINCREMENT allocators consume it here, like SQLite's `OP_NewRowid`,
    /// even when the row is later skipped by a conflict.
    fn candidate(&mut self, pager: &mut Pager, root: u32) -> Result<i64> {
        if self.auto {
            let max = max_rowid(pager, root)?;
            let table_name = self.table.as_deref().unwrap_or_default();
            return sequence::next(pager, table_name, max);
        }
        if self.base == i64::MAX {
            return Err(Error::Constraint("rowid overflow".to_owned()));
        }
        Ok(self.base + 1)
    }

    /// Consumes a rowid produced by [`Self::candidate`].
    fn commit(&mut self, rowid: i64) {
        if !self.auto {
            self.base = self.base.max(rowid);
        }
    }
}

// ---------------------------------------------------------------------------
// Foreign keys
// ---------------------------------------------------------------------------

/// How a parent key is found in its table.
pub(in crate::exec) enum ParentLookup {
    /// The parent key is the rowid (an `INTEGER PRIMARY KEY` column).
    Rowid,
    /// A unique index, with `map[i]` naming the foreign key column that
    /// index column `i` holds.
    Index { index: IndexInfo, map: Vec<usize> },
}

/// A parent key resolved for one foreign key constraint.
pub(in crate::exec) struct ParentKey {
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

/// Resolves the CTEs of an `INSERT` (from a leading `WITH`) in its parts.
pub(in crate::exec) fn resolve_insert_ctes(insert: &mut Insert) -> Result<()> {
    CteResolver::default().resolve_insert(insert)
}

/// Resolves the CTEs of an `UPDATE` (from a leading `WITH`) in its parts.
pub(in crate::exec) fn resolve_update_ctes(update: &mut Update) -> Result<()> {
    CteResolver::default().resolve_update(update)
}

/// Resolves the CTEs of a `DELETE` (from a leading `WITH`) in its parts.
pub(in crate::exec) fn resolve_delete_ctes(delete: &mut Delete) -> Result<()> {
    CteResolver::default().resolve_delete(delete)
}

/// Resolves the CTEs of a query (from a leading `WITH`).
pub(in crate::exec) fn resolve_query_ctes(query: &mut Query) -> Result<()> {
    CteResolver::default().resolve_query(query)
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

    #[derive(Default)]
    struct CollectSink {
        columns: Vec<String>,
        rows: Vec<Vec<Value>>,
        fail_on_row: Option<usize>,
    }

    impl RowSink for CollectSink {
        fn columns(&mut self, columns: &[String]) -> Result<()> {
            self.columns = columns.to_vec();
            Ok(())
        }

        fn row(&mut self, values: &[Value]) -> Result<()> {
            if self.fail_on_row == Some(self.rows.len()) {
                return Err(Error::Message("sink stop".into()));
            }
            self.rows.push(values.to_vec());
            Ok(())
        }
    }

    fn seeded_streaming_pager(name: &str) -> Pager {
        let db = temp_db(name);
        let mut pager = Pager::open_or_create(&db).unwrap();
        execute_all(
            &mut pager,
            "CREATE TABLE t(a INTEGER, b TEXT);
             INSERT INTO t VALUES
                 (1, 'one'), (2, NULL), (3, 'three'), (4, 'four');",
        )
        .unwrap();
        pager
    }

    #[test]
    fn streaming_row_sink_matches_buffered_result() {
        let mut pager = seeded_streaming_pager("streaming-match");
        for sql in [
            "SELECT a FROM t;",
            "SELECT a, b FROM t WHERE a > 1;",
            "SELECT b, b FROM t;",
            "SELECT a + 1, b FROM t;",
        ] {
            let expected = execute_with_params(&mut pager, sql, &Params::new()).unwrap();
            let mut sink = CollectSink::default();
            let outcome =
                execute_streaming_with_params(&mut pager, sql, &Params::new(), &mut sink).unwrap();
            assert!(matches!(outcome, StreamingOutcome::Streamed), "{sql}");
            assert_eq!(sink.columns, expected.columns, "{sql}");
            assert_eq!(sink.rows, expected.rows, "{sql}");
        }
    }

    #[test]
    fn streaming_falls_back_without_calling_sink() {
        let mut pager = seeded_streaming_pager("streaming-fallback");
        for sql in [
            "SELECT count(*) FROM t;",
            "SELECT a FROM t ORDER BY a LIMIT 2;",
            "SELECT a FROM t LIMIT 2;",
            "SELECT DISTINCT a FROM t;",
        ] {
            let expected = execute_with_params(&mut pager, sql, &Params::new()).unwrap();
            let mut sink = CollectSink::default();
            let outcome =
                execute_streaming_with_params(&mut pager, sql, &Params::new(), &mut sink).unwrap();
            match outcome {
                StreamingOutcome::Buffered(result) => {
                    assert_eq!(result.columns, expected.columns, "{sql}");
                    assert_eq!(result.rows, expected.rows, "{sql}");
                }
                StreamingOutcome::Streamed => panic!("{sql} should be buffered"),
            }
            assert!(sink.columns.is_empty(), "{sql}");
            assert!(sink.rows.is_empty(), "{sql}");
        }
    }

    #[test]
    fn streaming_handles_comment_only_sql_like_execute_all() {
        let mut pager = Pager::open_memory().unwrap();
        let mut sink = CollectSink::default();
        let outcome =
            execute_streaming_with_params(&mut pager, "-- comment", &Params::new(), &mut sink)
                .unwrap();
        match outcome {
            StreamingOutcome::Buffered(result) => {
                assert_eq!(result.columns, Vec::<String>::new());
                assert_eq!(result.rows, Vec::<Vec<Value>>::new());
            }
            StreamingOutcome::Streamed => panic!("comment-only SQL should be buffered"),
        }
        assert_eq!(sink.columns, Vec::<String>::new());
        assert_eq!(sink.rows, Vec::<Vec<Value>>::new());
        assert_eq!(
            execute_all_with_params(&mut pager, "-- comment", &Params::new()).unwrap(),
            Vec::<QueryResult>::new()
        );
    }

    #[test]
    fn streaming_sink_error_propagates_and_rolls_back_implicit_transaction() {
        let mut pager = seeded_streaming_pager("streaming-sink-error");
        let mut sink = CollectSink {
            fail_on_row: Some(1),
            ..CollectSink::default()
        };
        let err = execute_streaming_with_params(
            &mut pager,
            "SELECT a FROM t;",
            &Params::new(),
            &mut sink,
        )
        .unwrap_err();
        assert!(
            matches!(err, Error::Message(ref message) if message == "sink stop"),
            "{err}"
        );
        assert_eq!(sink.rows.len(), 1);
        assert!(!pager.in_transaction());
    }

    #[test]
    fn streaming_runs_statement_prelude_for_interrupt_and_progress() {
        use crate::storage::pager::ExecControl;

        for use_progress in [false, true] {
            let name = if use_progress {
                "streaming-progress"
            } else {
                "streaming-interrupt"
            };
            let mut pager = seeded_streaming_pager(name);
            let control = || ExecControl {
                interrupted: Box::new(move || !use_progress),
                progress: if use_progress {
                    Some(Box::new(move || false))
                } else {
                    None
                },
                interval: 1,
                countdown: 0,
            };

            pager.set_exec_control(Some(control()));
            let mut sink = CollectSink::default();
            let err = execute_streaming_with_params(
                &mut pager,
                "SELECT a FROM t;",
                &Params::new(),
                &mut sink,
            )
            .unwrap_err();
            assert!(matches!(err, Error::Interrupted), "streaming {name}");
            assert_eq!(sink.columns, Vec::<String>::new());
            assert_eq!(sink.rows, Vec::<Vec<Value>>::new());

            pager.set_exec_control(Some(control()));
            let err = execute_with_params(&mut pager, "SELECT a FROM t;", &Params::new())
                .unwrap_err();
            assert!(matches!(err, Error::Interrupted), "buffered {name}");
            pager.set_exec_control(None);
        }
    }

    #[test]
    fn streaming_active_statement_metadata_matches_buffered() {
        let mut pager = Pager::open_memory().unwrap();
        let sql = "SELECT sql, ncol, ro FROM sqlite_stmt;";
        let expected = execute_with_params(&mut pager, sql, &Params::new()).unwrap();
        let mut sink = CollectSink::default();
        let outcome =
            execute_streaming_with_params(&mut pager, sql, &Params::new(), &mut sink).unwrap();
        match outcome {
            StreamingOutcome::Buffered(result) => assert_eq!(result, expected),
            StreamingOutcome::Streamed => panic!("sqlite_stmt query should be buffered"),
        }
        assert_eq!(sink.columns, Vec::<String>::new());
        assert_eq!(sink.rows, Vec::<Vec<Value>>::new());
    }

    #[test]
    fn rowid_count_fast_path_matches_generic_execution_and_records_scan_stats() {
        let mut pager = Pager::open_memory().unwrap();
        execute_all(
            &mut pager,
            "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);
             INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c'), (5, 'e');",
        )
        .unwrap();
        let cases = [
            (
                "SELECT count(*) FROM t WHERE id BETWEEN 2 AND 3;",
                Some(2_i64),
                2_i64,
            ),
            (
                "SELECT count(*) FROM t WHERE id BETWEEN 4 AND 4;",
                Some(0_i64),
                0_i64,
            ),
            (
                "SELECT count(*) FROM t WHERE id BETWEEN 1 AND 5;",
                Some(4_i64),
                4_i64,
            ),
            (
                "SELECT count(*) FROM t WHERE id BETWEEN 5 AND 5;",
                Some(1_i64),
                1_i64,
            ),
            (
                "SELECT count(*) FROM t WHERE id BETWEEN 2 AND 9223372036854775807;",
                Some(3_i64),
                3_i64,
            ),
            (
                "SELECT count(*) FROM t WHERE id BETWEEN 3 AND 2;",
                Some(0_i64),
                0,
            ),
            (
                "SELECT count(*) FROM t WHERE id BETWEEN 0 AND 2;",
                Some(2_i64),
                2,
            ),
        ];
        for (sql, expected, generic_count) in cases {
            pager.reset_scan_stats();
            let fast = try_execute_rowid_count_sql(&mut pager, sql).unwrap();
            let stats = pager.scan_stats().to_vec();
            let generic = execute(&mut pager, sql).unwrap();
            assert_eq!(
                generic.rows,
                vec![vec![Value::Integer(generic_count)]],
                "{sql}"
            );
            match expected {
                Some(count) => {
                    let fast = fast.expect(sql);
                    assert_eq!(fast.columns, vec!["count(*)".to_owned()], "{sql}");
                    assert_eq!(fast.rows, vec![vec![Value::Integer(count)]], "{sql}");
                    assert_eq!(fast, generic, "{sql}");
                    assert_eq!(stats.len(), 1, "{sql}");
                    assert_eq!(stats[0].name, "t", "{sql}");
                    assert_eq!(stats[0].n_visit, count, "{sql}");
                }
                None => {
                    assert!(fast.is_none(), "{sql}");
                }
            }
        }

        let mut plain = Pager::open_memory().unwrap();
        execute_all(
            &mut plain,
            "CREATE TABLE t(k INTEGER, v TEXT);
             INSERT INTO t VALUES (1, 'a'), (2, 'b');",
        )
        .unwrap();
        assert!(
            try_execute_rowid_count_sql(
                &mut plain,
                "SELECT count(*) FROM t WHERE k BETWEEN 1 AND 2;"
            )
            .unwrap()
            .is_none()
        );
        assert!(
            try_execute_rowid_count_sql(
                &mut plain,
                "SELECT count(*) FROM missing WHERE k BETWEEN 1 AND 2;"
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn rowid_count_fast_path_supports_generalized_rowid_predicates() {
        let mut pager = Pager::open_memory().unwrap();
        execute_all(
            &mut pager,
            "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);
             INSERT INTO t VALUES
                 (-7, 'minus seven'), (-1, 'minus one'), (0, 'zero'),
                 (2, 'two'), (3, 'three'), (5, 'five');",
        )
        .unwrap();
        let cases = [
            ("SELECT count(*) FROM t WHERE id BETWEEN 2 AND 3;", 2, 2),
            ("SELECT count(*) FROM t WHERE id >= 2 AND id <= 3;", 2, 2),
            ("SELECT count(*) FROM t WHERE id > 1 AND id < 4;", 2, 2),
            ("SELECT count(*) FROM t WHERE 2 <= id AND 3 >= id;", 2, 2),
            ("SELECT count(*) FROM t WHERE 3 >= id AND 2 <= id;", 2, 2),
            ("SELECT count(*) FROM t WHERE id = 2;", 1, 1),
            ("SELECT count(*) FROM t WHERE 2 = id;", 1, 1),
            ("SELECT count(*) FROM t WHERE id < 0;", 2, 2),
            ("SELECT count(*) FROM t WHERE 0 > id;", 2, 2),
            ("SELECT count(*) FROM t WHERE id <= 0;", 3, 3),
            ("SELECT count(*) FROM t WHERE id > 0;", 3, 3),
            ("SELECT count(*) FROM t WHERE id >= 5;", 1, 1),
            ("SELECT count(*) FROM t WHERE id BETWEEN -7 AND -1;", 2, 2),
            ("SELECT count(*) FROM t WHERE id = -7;", 1, 1),
            ("SELECT count(*) FROM t WHERE - 7 = id;", 1, 1),
            ("SELECT count(*) FROM t WHERE +2 = id;", 1, 1),
            ("SELECT count(*) FROM t WHERE id = +2;", 1, 1),
            (
                "SELECT count(*) FROM t WHERE id >= -9223372036854775808 AND id <= 9223372036854775807;",
                6,
                6,
            ),
            (
                "SELECT count(*) FROM t WHERE id >= 2 AND id <= 5 AND id != 3;",
                2,
                3,
            ),
            ("SELECT count(*) FROM t WHERE id != 100;", 6, 6),
            ("SELECT count(*) FROM t WHERE id = 3 AND id != 3;", 0, 1),
            ("SELECT count(*) FROM t WHERE id BETWEEN 3 AND 2;", 0, 0),
            (
                "SELECT count(*) FROM t WHERE id > 9223372036854775807;",
                0,
                0,
            ),
            (
                "SELECT count(*) FROM t WHERE id < -9223372036854775808;",
                0,
                0,
            ),
            ("SELECT count(*) FROM t WHERE rowid = 2;", 1, 1),
            ("SELECT count(*) FROM t WHERE _rowid_ = 2;", 1, 1),
            ("SELECT count(*) FROM t WHERE oid >= 3;", 2, 2),
            ("SELECT count(*) FROM t WHERE \"id\" BETWEEN 2 AND 3;", 2, 2),
            ("SELECT COUNT(*) FROM t WHERE id = 2;", 1, 1),
        ];
        for (sql, expected, visits) in cases {
            pager.reset_scan_stats();
            let fast = try_execute_rowid_count_sql(&mut pager, sql)
                .unwrap()
                .unwrap_or_else(|| panic!("query did not take the fast path: {sql}"));
            let stats = pager.scan_stats().to_vec();
            let generic = execute(&mut pager, sql).unwrap();
            assert_eq!(fast, generic, "{sql}");
            assert_eq!(fast.rows, vec![vec![Value::Integer(expected)]], "{sql}");
            let expected_column = if sql.starts_with("SELECT COUNT") {
                "COUNT(*)"
            } else {
                "count(*)"
            };
            assert_eq!(fast.columns, vec![expected_column.to_owned()], "{sql}");
            assert_eq!(stats.len(), 1, "{sql}");
            assert_eq!(stats[0].name, "t", "{sql}");
            assert_eq!(stats[0].n_visit, visits, "{sql}");
        }

        let fallback_cases = [
            ("SELECT count(*) FROM t WHERE id = NULL;", 0),
            (
                "SELECT count(*) FROM t WHERE id BETWEEN NULL AND 2;",
                0,
            ),
            ("SELECT count(*) FROM t WHERE id = 2.0;", 1),
            ("SELECT count(*) FROM t WHERE id = '2';", 1),
            ("SELECT count(*) FROM t WHERE id = ?;", 0),
            ("SELECT count(*) FROM t WHERE id > 1 OR id = 5;", 3),
            ("SELECT count(*) FROM t WHERE NOT (id = 2);", 5),
            ("SELECT count(*) FROM t WHERE id + 1 = 3;", 1),
            ("SELECT count(*) FROM t WHERE abs(id) = 2;", 1),
            ("SELECT count(*) FROM t WHERE id IN (2, 3);", 2),
            ("SELECT count(*) FROM t WHERE id IS NULL;", 0),
            ("SELECT count(*) FROM t WHERE id NOT BETWEEN 2 AND 3;", 4),
            ("SELECT count(*) FROM t WHERE v = 'two';", 1),
            ("SELECT count(*) FROM t WHERE id >= 2 AND v = 'two';", 1),
            (
                "SELECT count(*) FROM t WHERE id = 9223372036854775808;",
                0,
            ),
        ];
        for (sql, expected) in fallback_cases {
            assert!(
                try_execute_rowid_count_sql(&mut pager, sql)
                    .unwrap()
                    .is_none(),
                "query unexpectedly took the fast path: {sql}"
            );
            let result = execute(&mut pager, sql).unwrap();
            assert_eq!(result.rows, vec![vec![Value::Integer(expected)]], "{sql}");
        }
    }

    #[test]
    fn rowid_count_fast_path_respects_identifiers_shadowing_and_without_rowid() {
        let mut quoted = Pager::open_memory().unwrap();
        execute_all(
            &mut quoted,
            "CREATE TABLE \"my table\"(\"my id\" INTEGER PRIMARY KEY, v TEXT);
             INSERT INTO \"my table\" VALUES (10, 'a'), (20, 'b');",
        )
        .unwrap();
        let result = try_execute_rowid_count_sql(
            &mut quoted,
            "SELECT count(*) FROM \"my table\" WHERE \"my id\" BETWEEN 10 AND 20;",
        )
        .unwrap()
        .unwrap();
        assert_eq!(result.rows, vec![vec![Value::Integer(2)]]);

        let mut shadowed = Pager::open_memory().unwrap();
        execute_all(
            &mut shadowed,
            "CREATE TABLE s(rowid INTEGER, v TEXT);
             INSERT INTO s(rowid, v) VALUES (100, 'a'), (200, 'b');",
        )
        .unwrap();
        assert!(
            try_execute_rowid_count_sql(&mut shadowed, "SELECT count(*) FROM s WHERE rowid = 100;")
                .unwrap()
                .is_none()
        );
        assert_eq!(
            execute(&mut shadowed, "SELECT count(*) FROM s WHERE rowid = 100;")
                .unwrap()
                .rows,
            vec![vec![Value::Integer(1)]]
        );

        let mut alias_named_rowid = Pager::open_memory().unwrap();
        execute_all(
            &mut alias_named_rowid,
            "CREATE TABLE a(rowid INTEGER PRIMARY KEY, v TEXT);
             INSERT INTO a VALUES (1, 'x'), (2, 'y');",
        )
        .unwrap();
        let result = try_execute_rowid_count_sql(
            &mut alias_named_rowid,
            "SELECT count(*) FROM a WHERE rowid = 2;",
        )
        .unwrap()
        .unwrap();
        assert_eq!(result.rows, vec![vec![Value::Integer(1)]]);

        let mut without_rowid = Pager::open_memory().unwrap();
        execute_all(
            &mut without_rowid,
            "CREATE TABLE w(k INTEGER PRIMARY KEY, v TEXT) WITHOUT ROWID;
             INSERT INTO w VALUES (1, 'a'), (2, 'b');",
        )
        .unwrap();
        assert!(
            try_execute_rowid_count_sql(
                &mut without_rowid,
                "SELECT count(*) FROM w WHERE k BETWEEN 1 AND 2;"
            )
            .unwrap()
            .is_none()
        );
        assert_eq!(
            execute(&mut without_rowid, "SELECT count(*) FROM w WHERE k BETWEEN 1 AND 2;")
                .unwrap()
                .rows,
            vec![vec![Value::Integer(2)]]
        );
    }
}
