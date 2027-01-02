//! Expression evaluation with SQLite semantics.
//!
//! Covers three-valued logic, storage-class comparison, arithmetic
//! coercion, `LIKE`, `BETWEEN` and `IN`.

use std::{borrow::Cow, cell::Cell, cmp::Ordering};

use crate::{
    error::{Error, Result},
    sql::ast::{
        BinaryOp, Expr, JoinConstraint, JoinKind, Literal, Query, Select, SelectItem, TableRef,
        TableSource, UnaryOp,
    },
    storage::{
        pager::TextEncoding,
        record::{Affinity, Collation, Value, current_text_encoding},
    },
};

pub mod functions;

/// Per-connection counters behind `changes()`, `total_changes()` and
/// `last_insert_rowid()`.
///
/// The engine has no connection object, so like the other connection state it
/// lives in a thread-local: one thread runs one connection at a time.
#[derive(Debug, Clone, Copy, Default)]
pub struct ConnectionStats {
    /// Rows changed by the most recent INSERT, UPDATE or DELETE.
    pub changes: i64,
    /// Rows changed since the counters were created.
    pub total_changes: i64,
    /// Rowid of the most recent successful insert.
    pub last_insert_rowid: i64,
}

thread_local! {
    static CONNECTION_STATS: Cell<ConnectionStats> = const { Cell::new(ConnectionStats {
        changes: 0,
        total_changes: 0,
        last_insert_rowid: 0,
    }) };
    /// Nesting of DML execution; triggers run further DML inside a statement.
    static DML_DEPTH: Cell<usize> = const { Cell::new(0) };
}

/// The current connection counters.
#[must_use]
pub fn connection_stats() -> ConnectionStats {
    CONNECTION_STATS.with(Cell::get)
}

/// Counts one changed row in both `changes` and `total_changes`.
pub fn record_row_change() {
    CONNECTION_STATS.with(|stats| {
        let mut current = stats.get();
        current.changes += 1;
        current.total_changes += 1;
        stats.set(current);
    });
}

/// Records the rowid of a successful insert.
pub fn record_last_insert(rowid: i64) {
    CONNECTION_STATS.with(|stats| {
        let mut current = stats.get();
        current.last_insert_rowid = rowid;
        stats.set(current);
    });
}

/// Restores the connection counters (used after nested shadow-table writes).
pub fn set_connection_stats(stats: ConnectionStats) {
    CONNECTION_STATS.with(|current| current.set(stats));
}

/// Resets `changes` when a top-level DML statement starts.
///
/// Nested DML (from triggers) must not reset the counter, so only the
/// outermost statement clears it. The counter is left as-is when the guard is
/// dropped: `changes()` keeps reporting the last statement's count.
pub struct DmlGuard;

impl DmlGuard {
    /// Marks the start of a DML statement.
    #[must_use]
    pub fn enter() -> Self {
        let depth = DML_DEPTH.with(|depth| {
            let current = depth.get();
            depth.set(current + 1);
            current
        });
        if depth == 0 {
            CONNECTION_STATS.with(|stats| {
                let mut current = stats.get();
                current.changes = 0;
                stats.set(current);
            });
        }
        Self
    }
}

impl Drop for DmlGuard {
    fn drop(&mut self) {
        DML_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

/// One table's slice of the current row.
pub struct TableRow<'a> {
    /// Table name or alias.
    pub name: &'a str,
    /// Column names.
    pub columns: &'a [String],
    /// Column values, parallel to `columns`.
    pub values: &'a [Value],
    /// Column collations, parallel to `columns`.
    pub collations: &'a [Collation],
    /// Column affinities, parallel to `columns`.
    pub affinities: &'a [Affinity],
    /// Rowid of the row in this table (`None` for derived tables and
    /// NULL-extended outer-join rows).
    pub rowid: Option<i64>,
    /// Whether this source has a rowid column at all.
    pub has_rowid: bool,
    /// Columns hidden from unqualified lookup by `USING`/`NATURAL`.
    pub hidden: &'a [bool],
    /// Merged values for join columns, parallel to `columns`.
    pub merged: Vec<Option<MergedValue>>,
    /// Auxiliary-function context when this table is a virtual table that
    /// provides one.
    pub aux: Option<&'a dyn crate::ext::Auxiliary>,
}

/// A `USING`/`NATURAL` merged column's value and the metadata unqualified
/// references to it use. A RIGHT join takes the value and comparison rules
/// from the right column while the left column keeps its own.
#[derive(Clone)]
pub struct MergedValue {
    /// The merged (visible) value.
    pub value: Value,
    /// Collation of the merged value.
    pub collation: Option<Collation>,
    /// Affinity of the merged value.
    pub affinity: Option<Affinity>,
}

/// The row (or joined rows) an expression is evaluated against.
pub struct RowContext<'a> {
    /// One entry per table in the FROM clause.
    pub tables: &'a [TableRow<'a>],
    /// The enclosing query's scope, for correlated subqueries.
    pub outer: Option<&'a RowContext<'a>>,
    /// Text encoding of the database, which decides how text compares.
    pub encoding: TextEncoding,
}

impl<'a> RowContext<'a> {
    /// A scope with no enclosing query, using the current statement's
    /// database encoding.
    #[must_use]
    pub fn new(tables: &'a [TableRow<'a>]) -> Self {
        Self {
            tables,
            outer: None,
            encoding: current_text_encoding(),
        }
    }

    /// A scope with no enclosing query in a database with `encoding`.
    #[must_use]
    pub fn with_encoding(tables: &'a [TableRow<'a>], encoding: TextEncoding) -> Self {
        Self {
            tables,
            outer: None,
            encoding,
        }
    }

    /// A scope inside `outer`: a subquery sees its own tables first.
    ///
    /// The encoding is inherited from the enclosing scope.
    #[must_use]
    pub fn nested(tables: &'a [TableRow<'a>], outer: Option<&'a RowContext<'a>>) -> Self {
        let encoding = outer.map_or_else(current_text_encoding, |outer| outer.encoding);
        Self {
            tables,
            outer,
            encoding,
        }
    }
}

/// One result column of a subquery: its affinity and collation.
#[derive(Debug, Clone, Copy, Default)]
pub struct SubqueryColumn {
    /// Declared affinity of the result column.
    pub affinity: Option<Affinity>,
    /// Declared collation of the result column.
    pub collation: Option<Collation>,
}

/// What evaluates subqueries in an expression.
///
/// The executor implements this by running a query against the pager; plain
/// expression evaluation has no way to run SQL and rejects subqueries.
pub trait SubqueryHooks {
    /// Consults the host execution-control callbacks, when the host has any.
    ///
    /// The executor calls this between operations so `sqlite3_interrupt` and
    /// progress handlers can stop a long-running statement.
    fn check_control(&mut self) -> Result<()> {
        Ok(())
    }

    /// Resolves a collation name, asking the host for unknown ones.
    fn resolve_collation(&mut self, name: &str) -> Option<Collation> {
        Collation::from_name(name)
    }

    /// Runs `query` in the scope `context`.
    ///
    /// Returns one metadata entry per result column and the rows. With
    /// `first_row_only` the implementation may stop after the first row (and
    /// should inject `LIMIT 1` when the query has neither LIMIT nor OFFSET).
    fn run(
        &mut self,
        query: &Query,
        context: &RowContext<'_>,
        first_row_only: bool,
    ) -> Result<(Vec<SubqueryColumn>, Vec<Vec<Value>>)>;

    /// Evaluates a function that needs access to the database, or that the
    /// host registered at run time, if this hook provides one.
    ///
    /// Returning None falls back to the engine's built-in functions.
    fn call_function(&mut self, _name: &str, _args: &[Value]) -> Option<Result<Value>> {
        None
    }

    /// Runs one SQL statement against the same connection.
    ///
    /// Only the executor can do this; plain expression evaluation returns an
    /// error. Shell helper functions (`sha3_query()`, `tryeval()`) use it.
    fn run_sql(&mut self, _sql: &str) -> Result<crate::exec::executor::QueryResult> {
        Err(Error::Unsupported("SQL inside a function"))
    }

    /// The database file backing the connection, if it has one.
    fn database_filename(&self) -> Option<String> {
        None
    }
}

/// Hooks that cannot run subqueries.
struct NoSubqueryHooks;

impl SubqueryHooks for NoSubqueryHooks {
    fn run(
        &mut self,
        _query: &Query,
        _context: &RowContext<'_>,
        _first_row_only: bool,
    ) -> Result<(Vec<SubqueryColumn>, Vec<Vec<Value>>)> {
        Err(Error::Unsupported("subqueries here"))
    }
}

/// Evaluates an expression against a row, without subquery support.
pub fn eval(expr: &Expr, context: &RowContext<'_>) -> Result<Value> {
    match expr {
        Expr::Column { table, name } => resolve_column(table.as_deref(), name, context),
        Expr::Literal(literal) | Expr::TriggerValue { literal, .. } => Ok(literal_value(literal)),
        _ => eval_with(expr, context, &mut NoSubqueryHooks),
    }
}

/// SQLite's default `SQLITE_MAX_EXPR_DEPTH`.
const MAX_EXPR_DEPTH: usize = 1000;

thread_local! {
    /// Depth of the expression currently being evaluated on this thread.
    static EXPR_DEPTH: Cell<usize> = const { Cell::new(0) };
}

/// Counts one expression node for as long as it lives.
struct DepthGuard;

impl DepthGuard {
    fn enter() -> Result<Self> {
        EXPR_DEPTH.with(|depth| {
            let next = depth.get() + 1;
            if next > MAX_EXPR_DEPTH {
                return Err(Error::Message(
                    "Expression tree is too large (maximum depth 1000)".to_owned(),
                ));
            }
            depth.set(next);
            Ok(Self)
        })
    }
}

impl Drop for DepthGuard {
    fn drop(&mut self) {
        EXPR_DEPTH.with(|depth| depth.set(depth.get() - 1));
    }
}

/// Evaluates an expression against a row, running subqueries through `hooks`.
#[allow(clippy::too_many_lines)]
pub fn eval_with(
    mut expr: &Expr,
    context: &RowContext<'_>,
    hooks: &mut impl SubqueryHooks,
) -> Result<Value> {
    // Parentheses are not expression nodes in SQLite's depth accounting, and
    // stripping them in a loop keeps a chain of them from using stack.
    while let Expr::Parenthesized(inner) = expr {
        expr = inner.as_ref();
    }
    let _guard = DepthGuard::enter()?;
    hooks.check_control()?;
    Ok(match expr {
        Expr::Literal(literal) | Expr::TriggerValue { literal, .. } => literal_value(literal),
        Expr::Parameter(_) => Value::Null,
        Expr::Parenthesized(_) => {
            return Err(Error::Message(
                "internal error: unexpected parenthesized expression".to_owned(),
            ));
        }
        Expr::Column { table, name } => resolve_column(table.as_deref(), name, context)?,
        Expr::Unary { op, expr } => {
            let value = eval_with(expr, context, hooks)?;
            match op {
                // SQLite's unary `+` is a no-op: it keeps the value's type.
                UnaryOp::Plus => value,
                UnaryOp::Minus => negate(&value),
                UnaryOp::Not => logical_not(&value),
                UnaryOp::BitNot => bitwise_not(&value),
            }
        }
        Expr::Binary { left, op, right } => eval_binary(left, *op, right, context, hooks)?,
        Expr::Between { .. }
        | Expr::InList { .. }
        | Expr::Function { .. }
        | Expr::Like { .. }
        | Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::InSubquery { .. }
        | Expr::InTable { .. }
        | Expr::Case { .. }
        | Expr::Window { .. } => eval_complex(expr, context, hooks)?,
        Expr::Filter { function, .. } => {
            let name = match &**function {
                Expr::Function { name, .. } => name.as_str(),
                _ => "expression",
            };
            return Err(Error::Message(format!(
                "FILTER may not be used with non-aggregate {name}()"
            )));
        }
        Expr::Row(_) => return Err(Error::Message("row value misused".to_owned())),
        Expr::Collate { expr, collation } => {
            if hooks.resolve_collation(collation).is_none() {
                return Err(Error::Collation(collation.clone()));
            }
            eval_with(expr, context, hooks)?
        }
        Expr::Cast { expr, type_name } => cast_value(
            &eval_with(expr, context, hooks)?,
            type_name,
            context.encoding,
        ),
        Expr::Raise { action, message } => {
            let message = match message {
                Some(message) => eval_with(message, context, hooks)?.to_cli_string(),
                None => String::new(),
            };
            return Err(Error::Raise {
                action: *action,
                message,
            });
        }
    })
}

/// Evaluates a binary operator expression.
///
/// Kept out of [`eval_with`] so one recursion level costs a few small frames
/// instead of one very large one; long operator chains otherwise overflow the
/// stack before SQLite's expression-depth limit can be reported.
#[inline(never)]
fn eval_binary(
    left: &Expr,
    op: BinaryOp,
    right: &Expr,
    context: &RowContext<'_>,
    hooks: &mut impl SubqueryHooks,
) -> Result<Value> {
    match op {
        BinaryOp::And | BinaryOp::Or => eval_logic(left, op, right, context, hooks),
        BinaryOp::Is | BinaryOp::IsNot => eval_is(left, op, right, context, hooks),
        BinaryOp::Glob | BinaryOp::JsonExtract | BinaryOp::JsonExtractText => {
            eval_pattern(left, op, right, context, hooks)
        }
        BinaryOp::Match | BinaryOp::Regexp => eval_special(left, op, right, context, hooks),
        _ if is_comparison(op) => eval_comparison(left, op, right, context, hooks),
        _ => eval_plain_binary(left, op, right, context, hooks),
    }
}

#[inline(never)]
fn eval_logic(
    left: &Expr,
    op: BinaryOp,
    right: &Expr,
    context: &RowContext<'_>,
    hooks: &mut impl SubqueryHooks,
) -> Result<Value> {
    Ok(if op == BinaryOp::And {
        // SQLite folds a constant right operand before evaluating the
        // left one, so `x AND 0` is 0 even when `x` would fail.
        if integer_constant(right) == Some(0) {
            return Ok(Value::Integer(0));
        }
        let left = eval_with(left, context, hooks)?;
        if is_false(&left) {
            return Ok(Value::Integer(0));
        }
        let right = eval_with(right, context, hooks)?;
        if is_false(&right) {
            Value::Integer(0)
        } else if left.is_null() || right.is_null() {
            Value::Null
        } else {
            Value::Integer(1)
        }
    } else {
        // Likewise `x OR 1` is 1 without evaluating `x`.
        if integer_constant(right).is_some_and(|value| value != 0) {
            return Ok(Value::Integer(1));
        }
        let left = eval_with(left, context, hooks)?;
        if truthy(&left) {
            return Ok(Value::Integer(1));
        }
        let right = eval_with(right, context, hooks)?;
        if truthy(&right) {
            Value::Integer(1)
        } else if left.is_null() || right.is_null() {
            Value::Null
        } else {
            Value::Integer(0)
        }
    })
}

#[inline(never)]
fn eval_is(
    left: &Expr,
    op: BinaryOp,
    right: &Expr,
    context: &RowContext<'_>,
    hooks: &mut impl SubqueryHooks,
) -> Result<Value> {
    match (
        eval_row_operand(left, context, hooks)?,
        eval_row_operand(right, context, hooks)?,
    ) {
        (RowOperand::Row(left), RowOperand::Row(right)) => {
            compare_row_values(op, &left, &right, context.encoding)
        }
        (RowOperand::Row(_), _) | (_, RowOperand::Row(_)) => Err(row_value_misused()),
        (RowOperand::Scalar(left_operand), RowOperand::Scalar(right_operand)) => {
            let (left_affinity, right_affinity) =
                affinity_pair(left_operand.affinity, right_operand.affinity);
            let left_value = apply_optional_affinity(left_operand.value, left_affinity);
            let right_value = apply_optional_affinity(right_operand.value, right_affinity);
            // A subquery result column's collation only participates in
            // IN, never in a plain comparison.
            let collation = comparison_collation(left, right, context);
            let equal = match (&left_value, &right_value) {
                (Value::Null, Value::Null) => true,
                (Value::Null, _) | (_, Value::Null) => false,
                _ => {
                    left_value.compare_with_encoding(&right_value, collation, context.encoding)
                        == Some(Ordering::Equal)
                }
            };
            let equal = if op == BinaryOp::Is { equal } else { !equal };
            Ok(Value::Integer(i64::from(equal)))
        }
    }
}

#[inline(never)]
fn eval_pattern(
    left: &Expr,
    op: BinaryOp,
    right: &Expr,
    context: &RowContext<'_>,
    hooks: &mut impl SubqueryHooks,
) -> Result<Value> {
    let left = eval_with(left, context, hooks)?;
    let right = eval_with(right, context, hooks)?;
    Ok(match op {
        BinaryOp::Glob => {
            if let Some(pattern) = to_text(&right) {
                crate::exec::executor::check_like_pattern(&pattern)?;
            }
            glob(&left, &right)
        }
        _ => functions::json::arrow(&left, &right, op == BinaryOp::JsonExtractText)?,
    })
}

#[inline(never)]
fn eval_special(
    left: &Expr,
    op: BinaryOp,
    right: &Expr,
    context: &RowContext<'_>,
    hooks: &mut impl SubqueryHooks,
) -> Result<Value> {
    // `X MATCH Y` is `match(Y, X)`; without an FTS module SQLite
    // registers `match` as an unusable overload, hence this message.
    if op == BinaryOp::Match {
        if let Some(value) = eval_vtab_match(left, right, context, hooks)? {
            return Ok(value);
        }
        if let Expr::Column { table, name } = left {
            let reference = table.as_deref().unwrap_or(name);
            if let Some(matched) =
                crate::exec::executor::vtab::fts5_match_active_row(reference, name, context)
            {
                return Ok(Value::Integer(i64::from(matched)));
            }
            let pattern = eval_with(right, context, hooks)?;
            if let Some(result) =
                crate::exec::executor::vtab::fts5_match_value(reference, name, &pattern, context)
            {
                return result.map(|matched| Value::Integer(i64::from(matched)));
            }
        }
        if functions::lookup("match").is_none() {
            return Err(Error::Message(
                "unable to use function MATCH in the requested context".to_owned(),
            ));
        }
        let left = eval_with(left, context, hooks)?;
        let right = eval_with(right, context, hooks)?;
        return scalar_function("match", &[right, left]);
    }
    // `X REGEXP Y` is `regexp(Y, X)`.
    if functions::lookup("regexp").is_none() {
        return Err(Error::Function("REGEXP".to_owned()));
    }
    let left = eval_with(left, context, hooks)?;
    let right = eval_with(right, context, hooks)?;
    scalar_function("regexp", &[right, left])
}

/// Evaluates `matchinfo()`, `offsets()` or `snippet()` against a virtual
/// table named by the first argument. Returns `None` when the call is not an
/// auxiliary call and should go through the ordinary function registry.
fn eval_aux_function(
    name: &str,
    args: &[Expr],
    context: &RowContext<'_>,
    hooks: &mut impl SubqueryHooks,
) -> Result<Option<Value>> {
    if !matches!(
        name.to_ascii_lowercase().as_str(),
        "matchinfo" | "offsets" | "snippet"
    ) {
        return Ok(None);
    }
    let Some(Expr::Column {
        table: None,
        name: table_name,
    }) = args.first()
    else {
        return Ok(None);
    };
    let Some(source) = context
        .tables
        .iter()
        .find(|source| source.name.eq_ignore_ascii_case(table_name))
    else {
        return Ok(None);
    };
    // Other virtual tables (such as FTS5) may provide the same auxiliary
    // function names through their own dispatch.
    let Some(aux) = source.aux else {
        return Ok(None);
    };
    let mut values = Vec::with_capacity(args.len().saturating_sub(1));
    for arg in &args[1..] {
        values.push(eval_with(arg, context, hooks)?);
    }
    Ok(Some(aux.call(
        name,
        source.rowid.unwrap_or(0),
        source.values,
        &values,
    )?))
}

/// Resolves a `MATCH` predicate against a virtual table with an auxiliary
/// context. Returns `None` when the left side does not name such a table.
fn eval_vtab_match(
    left: &Expr,
    right: &Expr,
    context: &RowContext<'_>,
    hooks: &mut impl SubqueryHooks,
) -> Result<Option<Value>> {
    let Expr::Column { table, name } = left else {
        return Ok(None);
    };
    for source in context.tables {
        if table
            .as_deref()
            .is_some_and(|qualifier| !source.name.eq_ignore_ascii_case(qualifier))
        {
            continue;
        }
        let Some(aux) = source.aux else {
            continue;
        };
        // `t MATCH ...` names the table (or its hidden table-name column);
        // `a MATCH ...` names a declared column.
        let column = if table.is_none() && source.name.eq_ignore_ascii_case(name) {
            None
        } else {
            let Some(index) = source
                .columns
                .iter()
                .position(|column| column.eq_ignore_ascii_case(name))
            else {
                continue;
            };
            Some(index)
        };
        let query = eval_with(right, context, hooks)?;
        let matched = aux.matches(
            source.rowid.unwrap_or(0),
            source.values,
            column,
            &query.to_cli_string(),
        )?;
        return Ok(Some(Value::Integer(i64::from(matched))));
    }
    Ok(None)
}

#[inline(never)]
fn eval_comparison(
    left: &Expr,
    op: BinaryOp,
    right: &Expr,
    context: &RowContext<'_>,
    hooks: &mut impl SubqueryHooks,
) -> Result<Value> {
    if !may_be_row(left) && !may_be_row(right) {
        let left_operand = eval_scalar_operand_ref(left, context, hooks)?;
        let right_operand = eval_scalar_operand_ref(right, context, hooks)?;
        return Ok(compare_operands(
            op,
            &left_operand,
            &right_operand,
            left,
            right,
            context,
        ));
    }
    match (
        eval_row_operand(left, context, hooks)?,
        eval_row_operand(right, context, hooks)?,
    ) {
        (RowOperand::Row(left), RowOperand::Row(right)) => {
            compare_row_values(op, &left, &right, context.encoding)
        }
        (RowOperand::Row(_), _) | (_, RowOperand::Row(_)) => Err(row_value_misused()),
        (RowOperand::Scalar(left_operand), RowOperand::Scalar(right_operand)) => {
            let (left_affinity, right_affinity) =
                affinity_pair(left_operand.affinity, right_operand.affinity);
            let left_value = apply_optional_affinity(left_operand.value, left_affinity);
            let right_value = apply_optional_affinity(right_operand.value, right_affinity);
            let collation = comparison_collation(left, right, context);
            Ok(apply_binary(
                op,
                &left_value,
                &right_value,
                collation,
                context.encoding,
            ))
        }
    }
}

#[inline(never)]
fn eval_plain_binary(
    left: &Expr,
    op: BinaryOp,
    right: &Expr,
    context: &RowContext<'_>,
    hooks: &mut impl SubqueryHooks,
) -> Result<Value> {
    if op == BinaryOp::Concat {
        if let Expr::Literal(Literal::Text(ls)) = left {
            let right_value = eval_with(right, context, hooks)?;
            let value = concat_text_value(ls, &right_value);
            crate::exec::executor::check_value_length(&value)?;
            return Ok(value);
        }
        let left_value = eval_with(left, context, hooks)?;
        let right_value = eval_with(right, context, hooks)?;
        let value = concat_values(&left_value, &right_value);
        crate::exec::executor::check_value_length(&value)?;
        return Ok(value);
    }

    let left_value = eval_with(left, context, hooks)?;
    let right_value = eval_with(right, context, hooks)?;
    let value = match op {
        BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Rem => {
            if let (Value::Integer(l), Value::Integer(r)) = (&left_value, &right_value) {
                arithmetic_int(op, *l, *r)
            } else {
                arithmetic(op, &left_value, &right_value)
            }
        }
        _ => apply_binary(
            op,
            &left_value,
            &right_value,
            Collation::default(),
            context.encoding,
        ),
    };
    Ok(value)
}

/// Evaluates the expression kinds that need many locals.
///
/// Splitting them out keeps [`eval_with`]'s own frame small, so deeply nested
/// simple expressions stay well inside the stack.
#[allow(clippy::too_many_lines)]
#[inline(never)]
fn eval_complex(
    expr: &Expr,
    context: &RowContext<'_>,
    hooks: &mut impl SubqueryHooks,
) -> Result<Value> {
    Ok(match expr {
        Expr::Between {
            expr,
            low,
            high,
            not,
        } => {
            let value = eval_scalar_operand_ref(expr, context, hooks)?;
            let low_operand = eval_scalar_operand_ref(low, context, hooks)?;
            let high_operand = eval_scalar_operand_ref(high, context, hooks)?;

            let at_least_low = compare_operands(
                BinaryOp::GtEq,
                &value,
                &low_operand,
                expr,
                low,
                context,
            );
            let at_most_high = compare_operands(
                BinaryOp::LtEq,
                &value,
                &high_operand,
                expr,
                high,
                context,
            );
            let result = and3(&at_least_low, &at_most_high);
            if *not { logical_not(&result) } else { result }
        }
        Expr::InList { expr, list, not } => {
            if let Expr::Row(items) = expr.as_ref() {
                if list.is_empty() {
                    return Ok(Value::Integer(i64::from(*not)));
                }
                let lhs_operands = items
                    .iter()
                    .map(|item| eval_operand(item, context, hooks))
                    .collect::<Result<Vec<_>>>()?;
                let mut rows = Vec::with_capacity(list.len());
                for item in list {
                    let Expr::Row(values) = item else {
                        return Err(Error::Message("row value misused".to_owned()));
                    };
                    if values.len() != items.len() {
                        return Err(Error::Message("row value misused".to_owned()));
                    }
                    rows.push(
                        values
                            .iter()
                            .map(|value| eval_with(value, context, hooks))
                            .collect::<Result<Vec<_>>>()?,
                    );
                }
                let columns = vec![SubqueryColumn::default(); items.len()];
                let result = in_subquery_result(&lhs_operands, &columns, rows, context.encoding);
                return Ok(if *not { logical_not(&result) } else { result });
            }
            let lhs_operand = eval_operand(expr, context, hooks)?;
            // An empty set (from an empty subquery) is always false, even for
            // a NULL left operand: `x IN ()` is 0 and `x NOT IN ()` is 1.
            if list.is_empty() {
                return Ok(Value::Integer(i64::from(*not)));
            }
            let mut saw_null = lhs_operand.value.is_null();
            let mut found = false;
            for item in list {
                let item_operand = eval_operand(item, context, hooks)?;
                let (lhs_affinity, item_affinity) =
                    affinity_pair(lhs_operand.affinity, item_operand.affinity);
                // A plain list item's COLLATE is ignored by SQLite, but the
                // collation of a subquery result column does participate.
                let collation = explicit_collation(expr)
                    .or(lhs_operand.collation)
                    .or_else(|| subquery_collation(expr))
                    .or_else(|| subquery_expr_collation(item, item_operand.collation))
                    .unwrap_or_default();
                let lhs = apply_optional_affinity(lhs_operand.value.clone(), lhs_affinity);
                let item_value = apply_optional_affinity(item_operand.value, item_affinity);
                if item_value.is_null() {
                    saw_null = true;
                    continue;
                }
                if lhs.compare_with_encoding(&item_value, collation, context.encoding)
                    == Some(Ordering::Equal)
                {
                    found = true;
                    break;
                }
            }
            let result = if found {
                Value::Integer(1)
            } else if saw_null {
                Value::Null
            } else {
                Value::Integer(0)
            };
            if *not { logical_not(&result) } else { result }
        }
        Expr::Function { name, args, .. } => {
            if let Some(value) = eval_aux_function(name, args, context, hooks)? {
                return Ok(value);
            }
            if let Some(result) =
                crate::exec::executor::vtab::fts5_auxiliary(name, args, context, hooks)
            {
                return result;
            }
            let values = args
                .iter()
                .map(|arg| eval_with(arg, context, hooks))
                .collect::<Result<Vec<_>>>()?;
            if let Some(result) = hooks.call_function(name, &values) {
                result?
            } else if name.eq_ignore_ascii_case("nullif") && args.len() == 2 {
                let collation = comparison_collation(&args[0], &args[1], context);
                let value =
                    if values[0].compare_with_encoding(&values[1], collation, context.encoding)
                        == Some(std::cmp::Ordering::Equal)
                    {
                        Value::Null
                    } else {
                        values[0].clone()
                    };
                crate::exec::executor::check_value_length(&value)?;
                value
            } else if (name.eq_ignore_ascii_case("min") || name.eq_ignore_ascii_case("max"))
                && args.len() >= 2
            {
                if values.iter().any(Value::is_null) {
                    Value::Null
                } else {
                    let collation = args
                        .iter()
                        .find_map(|arg| {
                            explicit_collation(arg).or_else(|| declared_collation(arg, context))
                        })
                        .unwrap_or_default();
                    let mut best = values[0].clone();
                    for value in &values[1..] {
                        let ordering =
                            value.sort_cmp_with_encoding(&best, collation, context.encoding);
                        let replace = if name.eq_ignore_ascii_case("min") {
                            ordering != std::cmp::Ordering::Greater
                        } else {
                            ordering == std::cmp::Ordering::Greater
                        };
                        if replace {
                            best = value.clone();
                        }
                    }
                    crate::exec::executor::check_value_length(&best)?;
                    best
                }
            } else {
                functions::call_scalar_with_runner(name, &values, hooks)?
            }
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            let owned_value;
            let value = if let Expr::Column { table, name } = expr.as_ref()
                && let Some(value) = simple_column_ref(table.as_deref(), name, context)
            {
                value
            } else {
                owned_value = eval_with(expr, context, hooks)?;
                &owned_value
            };
            let owned_pattern;
            let pattern = if let Expr::Literal(Literal::Text(text)) = pattern.as_ref() { Some(Cow::Borrowed(c_text(text))) } else {
                owned_pattern = eval_with(pattern, context, hooks)?;
                cli_text(&owned_pattern)
            };
            let escape_value = match escape {
                Some(escape) => Some(eval_with(escape, context, hooks)?),
                None => None,
            };
            let escape = match like_escape(escape_value.as_ref())? {
                LikeEscape::Null => return Ok(Value::Null),
                LikeEscape::Value(escape) => escape,
            };
            let (Some(text), Some(pattern)) = (cli_text(value), pattern) else {
                return Ok(Value::Null);
            };
            like_text(&text, &pattern, escape)?
        }
        Expr::Subquery(query) => {
            let (columns, rows) = hooks.run(query, context, true)?;
            if columns.len() != 1 {
                return Err(Error::Message(format!(
                    "sub-select returns {} columns - expected 1",
                    columns.len()
                )));
            }
            rows.into_iter()
                .next()
                .and_then(|row| row.into_iter().next())
                .unwrap_or(Value::Null)
        }
        Expr::Exists { subquery, not } => {
            let (_, rows) = hooks.run(subquery, context, true)?;
            let exists = !rows.is_empty();
            Value::Integer(i64::from(if *not { !exists } else { exists }))
        }
        Expr::InSubquery {
            expr,
            subquery,
            not,
        } => {
            let lhs_exprs: Vec<&Expr> = match expr.as_ref() {
                Expr::Row(items) => items.iter().collect(),
                other => vec![other],
            };
            let lhs_operands = lhs_exprs
                .iter()
                .map(|expr| eval_operand(expr, context, hooks))
                .collect::<Result<Vec<_>>>()?;
            let (columns, rows) = hooks.run(subquery, context, false)?;
            if columns.len() != lhs_exprs.len() {
                return Err(Error::Message(format!(
                    "sub-select returns {} columns - expected {}",
                    columns.len(),
                    lhs_exprs.len()
                )));
            }
            let result = in_subquery_result(&lhs_operands, &columns, rows, context.encoding);
            if *not { logical_not(&result) } else { result }
        }
        Expr::InTable {
            expr,
            table,
            function_args,
            not,
        } => {
            let lhs_exprs: Vec<&Expr> = match expr.as_ref() {
                Expr::Row(items) => items.iter().collect(),
                other => vec![other],
            };
            let lhs_operands = lhs_exprs
                .iter()
                .map(|expr| eval_operand(expr, context, hooks))
                .collect::<Result<Vec<_>>>()?;
            let query = in_table_query(table, function_args.as_ref());
            let (columns, rows) = hooks.run(&query, context, false)?;
            if columns.len() != lhs_exprs.len() {
                return Err(Error::Message(format!(
                    "sub-select returns {} columns - expected {}",
                    columns.len(),
                    lhs_exprs.len()
                )));
            }
            let result = in_subquery_result(&lhs_operands, &columns, rows, context.encoding);
            if *not { logical_not(&result) } else { result }
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            if let Some(base) = base {
                let base_value = eval_with(base, context, hooks)?;
                for (when, then) in whens {
                    let when_value = eval_with(when, context, hooks)?;
                    if !base_value.is_null()
                        && !when_value.is_null()
                        && base_value.compare_with_encoding(
                            &when_value,
                            Collation::Binary,
                            context.encoding,
                        ) == Some(Ordering::Equal)
                    {
                        return eval_with(then, context, hooks);
                    }
                }
            } else {
                for (when, then) in whens {
                    if truthy(&eval_with(when, context, hooks)?) {
                        return eval_with(then, context, hooks);
                    }
                }
            }
            match else_expr {
                Some(else_expr) => eval_with(else_expr, context, hooks)?,
                None => Value::Null,
            }
        }
        Expr::Window { function, .. } => {
            let name = match &**function {
                Expr::Function { name, .. } => name.as_str(),
                _ => "window",
            };
            return Err(Error::Message(format!(
                "misuse of window function {name}()"
            )));
        }
        other => {
            return Err(Error::Message(format!(
                "internal error: unsupported complex expression: {other:?}"
            )));
        }
    })
}

/// The subquery `IN table` / `IN table_function(args)` stands for:
/// `SELECT * FROM table`.
fn in_table_query(table: &str, function_args: Option<&Vec<Expr>>) -> Query {
    let (schema, name) = match table.rsplit_once('.') {
        Some((schema, name)) => (Some(schema.to_owned()), name.to_owned()),
        None => (None, table.to_owned()),
    };
    let (source, table_schema) = match function_args {
        Some(args) => (
            TableSource::Function {
                schema: schema.clone(),
                name,
                args: args.clone(),
            },
            None,
        ),
        None => (TableSource::Table(name), schema),
    };
    Query::Select(Select {
        with: None,
        distinct: false,
        items: vec![SelectItem::Wildcard(None)],
        from: vec![TableRef {
            source,
            schema: table_schema,
            alias: None,
            join: JoinKind::Plain,
            natural: false,
            constraint: JoinConstraint::None,
            on: None,
            column_aliases: Vec::new(),
            is_view: false,
            indexed_by: None,
        }],
        filter: None,
        group_by: Vec::new(),
        having: None,
        window_defs: Vec::new(),
        order_by: Vec::new(),
        limit: None,
        offset: None,
        values: None,
    })
}

/// The integer value of a constant integer literal, ignoring parentheses.
///
/// SQLite's AND/OR code generation only folds integer literals this way.
fn integer_constant(expr: &Expr) -> Option<i64> {
    match expr {
        Expr::Parenthesized(inner) => integer_constant(inner),
        Expr::Literal(Literal::Integer(value))
        | Expr::TriggerValue {
            literal: Literal::Integer(value),
            ..
        } => Some(*value),
        _ => None,
    }
}

fn row_value_misused() -> Error {
    Error::Message("row value misused".to_owned())
}

/// One side of a comparison: a scalar operand or a row value.
enum RowOperand {
    Scalar(Operand),
    Row(Vec<Operand>),
}

/// Evaluates a comparison operand, treating a multi-column subquery as a row
/// value. Row components from a subquery drop its result-column collation,
/// which SQLite ignores outside `IN`, but keep its affinity.
fn eval_row_operand(
    expr: &Expr,
    context: &RowContext<'_>,
    hooks: &mut impl SubqueryHooks,
) -> Result<RowOperand> {
    match expr {
        Expr::Parenthesized(inner) => eval_row_operand(inner, context, hooks),
        Expr::Row(items) => Ok(RowOperand::Row(
            items
                .iter()
                .map(|item| eval_operand(item, context, hooks))
                .collect::<Result<_>>()?,
        )),
        Expr::Subquery(query) => {
            let (columns, rows) = hooks.run(query, context, true)?;
            if columns.len() > 1 {
                let row = rows.into_iter().next().unwrap_or_default();
                let operands = columns
                    .iter()
                    .enumerate()
                    .map(|(index, meta)| Operand {
                        value: row.get(index).cloned().unwrap_or(Value::Null),
                        affinity: meta.affinity,
                        collation: None,
                    })
                    .collect();
                Ok(RowOperand::Row(operands))
            } else {
                let meta = columns.first().copied().unwrap_or_default();
                Ok(RowOperand::Scalar(Operand {
                    value: rows
                        .into_iter()
                        .next()
                        .and_then(|row| row.into_iter().next())
                        .unwrap_or(Value::Null),
                    affinity: meta.affinity,
                    collation: meta.collation,
                }))
            }
        }
        _ => Ok(RowOperand::Scalar(eval_operand(expr, context, hooks)?)),
    }
}

/// Compares two row values with SQLite's lexicographic semantics.
fn compare_row_values(
    op: BinaryOp,
    left: &[Operand],
    right: &[Operand],
    encoding: TextEncoding,
) -> Result<Value> {
    if left.len() < 2 || left.len() != right.len() {
        return Err(row_value_misused());
    }
    if matches!(op, BinaryOp::Is | BinaryOp::IsNot) {
        let equal = left.iter().zip(right).all(|(left, right)| {
            let (left_value, right_value, collation) = row_component(left, right);
            match (&left_value, &right_value) {
                (Value::Null, Value::Null) => true,
                (Value::Null, _) | (_, Value::Null) => false,
                _ => {
                    left_value.compare_with_encoding(&right_value, collation, encoding)
                        == Some(Ordering::Equal)
                }
            }
        });
        let equal = if op == BinaryOp::Is { equal } else { !equal };
        return Ok(Value::Integer(i64::from(equal)));
    }

    let mut saw_null = false;
    for (left, right) in left.iter().zip(right) {
        let (left_value, right_value, collation) = row_component(left, right);
        let ordering = left_value.compare_with_encoding(&right_value, collation, encoding);
        match op {
            BinaryOp::Eq | BinaryOp::NotEq => match ordering {
                Some(Ordering::Equal) => {}
                Some(_) => {
                    return Ok(Value::Integer(i64::from(op != BinaryOp::Eq)));
                }
                None => saw_null = true,
            },
            BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq => match ordering {
                None => return Ok(Value::Null),
                Some(Ordering::Equal) => {}
                Some(ordering) => {
                    let result = match op {
                        BinaryOp::Lt | BinaryOp::LtEq => ordering == Ordering::Less,
                        _ => ordering == Ordering::Greater,
                    };
                    return Ok(Value::Integer(i64::from(result)));
                }
            },
            _ => return Err(row_value_misused()),
        }
    }
    Ok(match op {
        BinaryOp::Eq | BinaryOp::NotEq => {
            if saw_null {
                Value::Null
            } else if op == BinaryOp::Eq {
                Value::Integer(1)
            } else {
                Value::Integer(0)
            }
        }
        BinaryOp::LtEq | BinaryOp::GtEq => Value::Integer(1),
        _ => Value::Integer(0),
    })
}

/// One row component with its affinity applied and the collation SQLite uses:
/// the left expression's, else the right expression's.
fn row_component(left: &Operand, right: &Operand) -> (Value, Value, Collation) {
    let (left_affinity, right_affinity) = affinity_pair(left.affinity, right.affinity);
    (
        apply_optional_affinity(left.value.clone(), left_affinity),
        apply_optional_affinity(right.value.clone(), right_affinity),
        left.collation.or(right.collation).unwrap_or_default(),
    )
}

/// SQLite's three-valued `row IN (subquery)` result.
///
/// Each row is compared component by component (`AND`), then the rows are
/// combined with `OR`; a `TRUE` anywhere wins over an unknown.
fn in_subquery_result(
    lhs_operands: &[Operand],
    rhs_columns: &[SubqueryColumn],
    rows: Vec<Vec<Value>>,
    encoding: TextEncoding,
) -> Value {
    let mut saw_null = false;
    for row in rows {
        let mut row_true = true;
        let mut row_null = false;
        for (index, lhs) in lhs_operands.iter().enumerate() {
            let rhs_meta = rhs_columns.get(index).copied().unwrap_or_default();
            let rhs = row.get(index).cloned().unwrap_or(Value::Null);
            let (lhs_affinity, rhs_affinity) = affinity_pair(lhs.affinity, rhs_meta.affinity);
            let lhs_value = apply_optional_affinity(lhs.value.clone(), lhs_affinity);
            let rhs = apply_optional_affinity(rhs, rhs_affinity);
            let collation = lhs.collation.or(rhs_meta.collation).unwrap_or_default();
            match lhs_value.compare_with_encoding(&rhs, collation, encoding) {
                Some(Ordering::Equal) => {}
                Some(_) => {
                    row_true = false;
                    break;
                }
                None => row_null = true,
            }
        }
        if row_true {
            if !row_null {
                return Value::Integer(1);
            }
            saw_null = true;
        }
    }
    if saw_null {
        Value::Null
    } else {
        Value::Integer(0)
    }
}

/// Whether a function call is an aggregate.
#[must_use]
pub fn is_aggregate(name: &str, arg_count: usize) -> bool {
    match name.to_ascii_lowercase().as_str() {
        "count" | "sum" | "total" | "avg" | "group_concat" | "string_agg" | "median"
        | "percentile" | "percentile_cont" | "percentile_disc" | "json_group_array"
        | "json_group_object" | "jsonb_group_array" | "jsonb_group_object"
        | "geopoly_group_bbox" | "sha3_agg" | "decimal_sum" | "zipfile" => true,
        "min" | "max" => arg_count <= 1,
        _ => false,
    }
}

/// Whether a value is true in a boolean context (WHERE, AND, ...).
pub fn is_truthy(value: &Value) -> bool {
    truthy(value)
}

fn literal_value(literal: &Literal) -> Value {
    match literal {
        Literal::Null => Value::Null,
        Literal::Integer(value) => Value::Integer(*value),
        Literal::Real(value) => Value::Real(*value),
        Literal::Text(value) => Value::Text(value.clone()),
        Literal::Blob(value) => Value::Blob(value.clone()),
        Literal::SubqueryValue { value, .. } => literal_value(value),
    }
}

/// Prefix of a table qualifier that refers to an enclosing scope by depth,
/// used when substituting select-list aliases into nested queries.
const OUTER_SCOPE_MARKER: char = '\u{1}';

/// Splits a table qualifier into the number of enclosing scopes to skip and
/// the actual table name.
pub(crate) fn outer_column_table(table: &str) -> (usize, &str) {
    let Some(rest) = table.strip_prefix(OUTER_SCOPE_MARKER) else {
        return (0, table);
    };
    let Some((depth, name)) = rest.split_once(':') else {
        return (0, table);
    };
    match depth.parse::<usize>() {
        Ok(depth) => (depth, name),
        Err(_) => (0, table),
    }
}

/// Marks a table qualifier as referring one scope further out.
pub(crate) fn mark_outer_table(table: &str) -> String {
    let (depth, name) = outer_column_table(table);
    format!("{OUTER_SCOPE_MARKER}{}:{name}", depth + 1)
}

fn resolve_column(table: Option<&str>, name: &str, context: &RowContext<'_>) -> Result<Value> {
    // Fast path: simple projection/scan over one table with no outer scope.
    if table.is_none() && context.outer.is_none() && context.tables.len() == 1 {
        let source = &context.tables[0];
        if let Some(value) = visible_column_from(source, name) {
            return Ok(value);
        }
        if is_rowid_name(name) {
            return match source.rowid {
                Some(rowid) => Ok(Value::Integer(rowid)),
                None => Err(Error::NoSuchColumn(name.to_owned())),
            };
        }
        return Err(Error::NoSuchColumn(name.to_owned()));
    }

    let (skip, table) = match table {
        Some(table) => {
            let (skip, actual) = outer_column_table(table);
            (skip, Some(actual))
        }
        None => (0, None),
    };
    let mut scope = Some(context);
    let mut skipped = 0usize;
    while let Some(current) = scope {
        if skipped < skip {
            skipped += 1;
            scope = current.outer;
            continue;
        }
        match resolve_column_in_scope(table, name, current)? {
            Some(value) => return Ok(value),
            None => scope = current.outer,
        }
    }
    Err(Error::NoSuchColumn(match table {
        Some(qualifier) => format!("{qualifier}.{name}"),
        None => name.to_owned(),
    }))
}

/// Resolves a column against one scope only.
///
/// `Ok(None)` means nothing in this scope matched, so the caller may look in
/// the enclosing scope. An ambiguous unqualified match is an error here and
/// never falls back.
fn resolve_column_in_scope(
    table: Option<&str>,
    name: &str,
    context: &RowContext<'_>,
) -> Result<Option<Value>> {
    if let Some(qualifier) = table {
        let mut found = None;
        for source in context.tables {
            if !source.name.eq_ignore_ascii_case(qualifier) {
                continue;
            }
            if let Some(value) = raw_column_from(source, name).or_else(|| rowid_from(source, name))
            {
                if found.is_some() {
                    return Err(Error::AmbiguousColumn(format!("{qualifier}.{name}")));
                }
                found = Some(value);
            }
        }
        return Ok(found);
    }

    let mut found = None;
    for source in context.tables {
        if let Some(value) = visible_column_from(source, name) {
            if found.is_some() {
                return Err(Error::AmbiguousColumn(name.to_owned()));
            }
            found = Some(value);
        }
    }
    if found.is_some() {
        return Ok(found);
    }
    if is_rowid_name(name) {
        return match context.tables {
            [] => Ok(None),
            [single] => Ok(single.rowid.map(Value::Integer)),
            _ => Err(Error::AmbiguousColumn(name.to_owned())),
        };
    }
    Ok(None)
}

/// A column looked up by its qualified name: hidden columns still resolve.
fn raw_column_from(source: &TableRow<'_>, name: &str) -> Option<Value> {
    column_index(source, name).map(|index| source.values.get(index).cloned().unwrap_or(Value::Null))
}

/// A column looked up without a qualifier: hidden columns are skipped and
/// merged join columns use their merged value.
fn visible_column_from(source: &TableRow<'_>, name: &str) -> Option<Value> {
    // Fast path: most scans have no hidden/merged columns.
    if source.hidden.is_empty() && source.merged.is_empty() {
        let index = source
            .columns
            .iter()
            .position(|column| column.eq_ignore_ascii_case(name))?;
        return Some(source.values.get(index).cloned().unwrap_or(Value::Null));
    }
    let index = visible_column_index(source, name)?;
    Some(match source.merged.get(index).and_then(Option::as_ref) {
        Some(merged) => merged.value.clone(),
        None => source.values.get(index).cloned().unwrap_or(Value::Null),
    })
}

#[inline]
fn column_name_eq(column: &str, name: &str) -> bool {
    column == name || column.eq_ignore_ascii_case(name)
}

fn column_index(source: &TableRow<'_>, name: &str) -> Option<usize> {
    source
        .columns
        .iter()
        .position(|column| column_name_eq(column, name))
}

fn visible_column_index(source: &TableRow<'_>, name: &str) -> Option<usize> {
    source.columns.iter().enumerate().position(|(index, column)| {
        !source.hidden.get(index).copied().unwrap_or(false) && column_name_eq(column, name)
    })
}

fn column_collation_of(source: &TableRow<'_>, name: &str) -> Option<Collation> {
    let index = column_index(source, name)?;
    source.collations.get(index).copied()
}

fn rowid_from(source: &TableRow<'_>, name: &str) -> Option<Value> {
    if !is_rowid_name(name) {
        return None;
    }
    match source.rowid {
        Some(rowid) => Some(Value::Integer(rowid)),
        // A rowid-capable table that was NULL-extended by an outer join still
        // has a rowid column; its value for that row is NULL. Derived tables
        // and WITHOUT ROWID tables have no rowid column at all.
        None if source.has_rowid => Some(Value::Null),
        None => None,
    }
}

pub(crate) fn is_rowid_name(name: &str) -> bool {
    ["rowid", "_rowid_", "oid"]
        .iter()
        .any(|alias| name.eq_ignore_ascii_case(alias))
}

fn apply_binary(
    op: BinaryOp,
    left: &Value,
    right: &Value,
    collation: Collation,
    encoding: TextEncoding,
) -> Value {
    match op {
        BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Rem => {
            arithmetic(op, left, right)
        }
        BinaryOp::Concat => concat_values(left, right),
        BinaryOp::Eq => comparison(left, right, collation, encoding, |ordering| {
            ordering == Ordering::Equal
        }),
        BinaryOp::NotEq => comparison(left, right, collation, encoding, |ordering| {
            ordering != Ordering::Equal
        }),
        BinaryOp::Lt => comparison(left, right, collation, encoding, |ordering| {
            ordering == Ordering::Less
        }),
        BinaryOp::LtEq => comparison(left, right, collation, encoding, |ordering| {
            ordering != Ordering::Greater
        }),
        BinaryOp::Gt => comparison(left, right, collation, encoding, |ordering| {
            ordering == Ordering::Greater
        }),
        BinaryOp::GtEq => comparison(left, right, collation, encoding, |ordering| {
            ordering != Ordering::Less
        }),
        BinaryOp::Is
        | BinaryOp::IsNot
        | BinaryOp::And
        | BinaryOp::Or
        | BinaryOp::Glob
        | BinaryOp::JsonExtract
        | BinaryOp::JsonExtractText
        | BinaryOp::Match
        | BinaryOp::Regexp => Value::Null,
        BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::ShiftLeft | BinaryOp::ShiftRight => {
            bitwise(op, left, right)
        }
    }
}

/// SQLite's bitwise operators: both operands become 64-bit integers.
fn bitwise(op: BinaryOp, left: &Value, right: &Value) -> Value {
    let (Some(left), Some(right)) = (numeric(left), numeric(right)) else {
        return Value::Null;
    };
    let left = left.to_i64();
    let right = right.to_i64();
    Value::Integer(match op {
        BinaryOp::BitAnd => left & right,
        BinaryOp::BitOr => left | right,
        BinaryOp::ShiftLeft => shift(left, right),
        BinaryOp::ShiftRight => shift(left, -right),
        _ => unreachable!("bitwise only handles bit operators"),
    })
}

/// A shift by a possibly negative or oversized amount, as SQLite defines it.
fn shift(value: i64, amount: i64) -> i64 {
    match amount {
        amount if amount <= -64 || amount >= 64 => 0,
        amount if amount < 0 => value >> (-amount),
        amount => value << amount,
    }
}

fn bitwise_not(value: &Value) -> Value {
    match numeric(value) {
        None => Value::Null,
        Some(number) => Value::Integer(!number.to_i64()),
    }
}

fn comparison(
    left: &Value,
    right: &Value,
    collation: Collation,
    encoding: TextEncoding,
    test: impl FnOnce(Ordering) -> bool,
) -> Value {
    left.compare_with_encoding(right, collation, encoding)
        .map_or(Value::Null, |ordering| {
            Value::Integer(i64::from(test(ordering)))
        })
}

/// A collation written explicitly on an expression.
pub(crate) fn explicit_collation(expr: &Expr) -> Option<Collation> {
    match expr {
        Expr::Collate { collation, .. } => Collation::from_name(collation),
        Expr::Parenthesized(inner) => explicit_collation(inner),
        Expr::Unary {
            op: UnaryOp::Plus,
            expr,
        }
        | Expr::Cast { expr, .. } => explicit_collation(expr),
        // SQLite propagates an explicit COLLATE up through operators
        // (left operand first) and function arguments.
        Expr::Binary { left, right, .. } => {
            explicit_collation(left).or_else(|| explicit_collation(right))
        }
        Expr::Function { args, .. } => args.iter().find_map(explicit_collation),
        _ => None,
    }
}

/// The collation of a value produced by a subquery.
///
/// SQLite only lets this participate in `IN`; a plain `=` ignores it.
fn subquery_collation(expr: &Expr) -> Option<Collation> {
    match expr {
        Expr::Literal(Literal::SubqueryValue { collation, .. }) => {
            collation.as_deref().and_then(Collation::from_name)
        }
        Expr::Parenthesized(inner) => subquery_collation(inner),
        _ => None,
    }
}

/// The collation of a subquery result column, if `expr` is a subquery.
fn subquery_expr_collation(expr: &Expr, collation: Option<Collation>) -> Option<Collation> {
    match expr {
        Expr::Subquery(_) => collation,
        Expr::Parenthesized(inner) => subquery_expr_collation(inner, collation),
        _ => None,
    }
}

/// A column's declared collation, looking through parentheses, unary `+` and
/// `CAST` the way [`explicit_collation`] does.
fn declared_collation(expr: &Expr, context: &RowContext<'_>) -> Option<Collation> {
    match expr {
        Expr::TriggerValue { collation, .. } => collation.as_deref().and_then(Collation::from_name),
        Expr::Parenthesized(inner) => declared_collation(inner, context),
        Expr::Unary {
            op: UnaryOp::Plus,
            expr,
        }
        | Expr::Cast { expr, .. } => declared_collation(expr, context),
        Expr::Column { table, name } => lookup_collation(table.as_deref(), name, context),
        _ => None,
    }
}

/// Declared collation of a column, searching enclosing scopes.
fn lookup_collation(
    table: Option<&str>,
    name: &str,
    context: &RowContext<'_>,
) -> Option<Collation> {
    let (skip, table) = match table {
        Some(table) => {
            let (skip, actual) = outer_column_table(table);
            (skip, Some(actual))
        }
        None => (0, None),
    };
    let mut scope = Some(context);
    let mut skipped = 0usize;
    while let Some(current) = scope {
        if skipped < skip {
            skipped += 1;
            scope = current.outer;
            continue;
        }
        let found = match table {
            Some(qualifier) => current
                .tables
                .iter()
                .find(|source| source.name.eq_ignore_ascii_case(qualifier))
                .and_then(|source| column_collation_of(source, name)),
            None => current
                .tables
                .iter()
                .find_map(|source| visible_column_collation_of(source, name)),
        };
        if found.is_some() {
            return found;
        }
        scope = current.outer;
    }
    None
}

fn visible_column_collation_of(source: &TableRow<'_>, name: &str) -> Option<Collation> {
    let index = visible_column_index(source, name)?;
    source
        .merged
        .get(index)
        .and_then(Option::as_ref)
        .and_then(|merged| merged.collation)
        .or_else(|| source.collations.get(index).copied())
}

/// Collation for a binary comparison: explicit left, explicit right,
/// declared left, declared right, then BINARY.
pub(crate) fn comparison_collation(
    left: &Expr,
    right: &Expr,
    context: &RowContext<'_>,
) -> Collation {
    explicit_collation(left)
        .or_else(|| explicit_collation(right))
        .or_else(|| declared_collation(left, context))
        .or_else(|| declared_collation(right, context))
        .unwrap_or_default()
}

/// Collation of an ORDER BY / GROUP BY expression.
#[must_use]
pub fn sort_collation(expr: &Expr, context: &RowContext<'_>) -> Collation {
    explicit_collation(expr)
        .or_else(|| declared_collation(expr, context))
        .unwrap_or_default()
}

/// Collation of the left operand, as used by `IN`.
pub(crate) fn lhs_collation(expr: &Expr, context: &RowContext<'_>) -> Collation {
    explicit_collation(expr)
        .or_else(|| declared_collation(expr, context))
        .unwrap_or_default()
}

/// Column affinity of an expression, if it has one.
pub(crate) fn expression_affinity(expr: &Expr, context: &RowContext<'_>) -> Option<Affinity> {
    match expr {
        Expr::Column { table, name } => lookup_affinity(table.as_deref(), name, context),
        Expr::Literal(Literal::SubqueryValue { affinity, .. })
        | Expr::TriggerValue { affinity, .. } => affinity
            .as_deref()
            .map(|name| Affinity::of_type(Some(name))),
        Expr::Parenthesized(inner) => expression_affinity(inner, context),
        Expr::Unary {
            op: UnaryOp::Plus,
            expr,
        }
        | Expr::Collate { expr, .. } => expression_affinity(expr, context),
        _ => None,
    }
}

/// Column affinity, searching enclosing scopes.
fn lookup_affinity(table: Option<&str>, name: &str, context: &RowContext<'_>) -> Option<Affinity> {
    let (skip, table) = match table {
        Some(table) => {
            let (skip, actual) = outer_column_table(table);
            (skip, Some(actual))
        }
        None => (0, None),
    };
    let mut scope = Some(context);
    let mut skipped = 0usize;
    while let Some(current) = scope {
        if skipped < skip {
            skipped += 1;
            scope = current.outer;
            continue;
        }
        let found = if let Some(qualifier) = table {
            let mut found = None;
            let mut count = 0usize;
            for source in current
                .tables
                .iter()
                .filter(|source| source.name.eq_ignore_ascii_case(qualifier))
            {
                if let Some(affinity) = source_column_affinity(source, name) {
                    found = Some(affinity);
                    count += 1;
                }
            }
            if count == 1 { found } else { None }
        } else {
            let mut found = None;
            let mut count = 0usize;
            for source in current.tables {
                if let Some(affinity) = visible_source_column_affinity(source, name) {
                    found = Some(affinity);
                    count += 1;
                }
            }
            if count == 1 { found } else { None }
        };
        if found.is_some() {
            return found;
        }
        scope = current.outer;
    }
    None
}

/// Affinity of a column (including the rowid pseudo-column) on one source,
/// qualified lookup rules: hidden columns still resolve.
fn source_column_affinity(source: &TableRow<'_>, name: &str) -> Option<Affinity> {
    if let Some(index) = column_index(source, name) {
        return source.affinities.get(index).copied();
    }
    if is_rowid_name(name) && source.has_rowid {
        return Some(Affinity::Integer);
    }
    None
}

/// Affinity of a column (or the rowid pseudo-column) visible without a
/// qualifier.
fn visible_source_column_affinity(source: &TableRow<'_>, name: &str) -> Option<Affinity> {
    if let Some(index) = visible_column_index(source, name) {
        return source
            .merged
            .get(index)
            .and_then(Option::as_ref)
            .and_then(|merged| merged.affinity)
            .or_else(|| source.affinities.get(index).copied());
    }
    if is_rowid_name(name) && source.has_rowid {
        return Some(Affinity::Integer);
    }
    None
}

/// One evaluated operand with the metadata a comparison needs.
struct Operand {
    value: Value,
    affinity: Option<Affinity>,
    collation: Option<Collation>,
}

/// Evaluates an operand, running a top-level subquery and keeping its result
/// column's affinity and collation (which eager substitution used to carry).
fn eval_operand(
    expr: &Expr,
    context: &RowContext<'_>,
    hooks: &mut impl SubqueryHooks,
) -> Result<Operand> {
    match expr {
        Expr::Subquery(query) => {
            let (columns, rows) = hooks.run(query, context, true)?;
            if columns.len() != 1 {
                return Err(Error::Message(format!(
                    "sub-select returns {} columns - expected 1",
                    columns.len()
                )));
            }
            let meta = columns.first().copied().unwrap_or_default();
            Ok(Operand {
                value: rows
                    .into_iter()
                    .next()
                    .and_then(|row| row.into_iter().next())
                    .unwrap_or(Value::Null),
                affinity: meta.affinity,
                collation: meta.collation,
            })
        }
        Expr::Parenthesized(inner) => eval_operand(inner, context, hooks),
        Expr::Literal(literal) => Ok(Operand {
            value: literal_value(literal),
            affinity: match literal {
                Literal::SubqueryValue {
                    affinity: Some(name),
                    ..
                } => Some(Affinity::of_type(Some(name))),
                _ => None,
            },
            collation: None,
        }),
        Expr::Column { table, name } => {
            if let Some(operand) = simple_column_operand(table.as_deref(), name, context) {
                return Ok(operand);
            }
            Ok(Operand {
                value: eval_with(expr, context, hooks)?,
                affinity: expression_affinity(expr, context),
                collation: declared_collation(expr, context),
            })
        }
        Expr::Unary {
            op: UnaryOp::Plus,
            expr,
        } => eval_operand(expr, context, hooks),
        Expr::Collate { expr, collation } => {
            let resolved = hooks.resolve_collation(collation);
            if resolved.is_none() {
                return Err(Error::Collation(collation.clone()));
            }
            let mut operand = eval_operand(expr, context, hooks)?;
            operand.collation = resolved;
            Ok(operand)
        }
        _ => Ok(Operand {
            value: eval_with(expr, context, hooks)?,
            affinity: expression_affinity(expr, context),
            collation: declared_collation(expr, context),
        }),
    }
}

/// Placeholder for a missing column value in a borrowed operand.
static NULL_VALUE: Value = Value::Null;

/// An evaluated scalar operand that borrows a column value when possible.
struct ScalarOperand<'a> {
    value: Cow<'a, Value>,
    affinity: Option<Affinity>,
}

/// Whether an expression may evaluate to a row value in a comparison.
fn may_be_row(expr: &Expr) -> bool {
    match expr {
        Expr::Row(_) | Expr::Subquery(_) => true,
        Expr::Parenthesized(inner) => may_be_row(inner),
        _ => false,
    }
}

/// Evaluates a scalar comparison operand, borrowing plain column values.
fn eval_scalar_operand_ref<'a>(
    expr: &'a Expr,
    context: &'a RowContext<'_>,
    hooks: &mut impl SubqueryHooks,
) -> Result<ScalarOperand<'a>> {
    match expr {
        Expr::Parenthesized(inner) => eval_scalar_operand_ref(inner, context, hooks),
        Expr::Unary {
            op: UnaryOp::Plus,
            expr,
        } => eval_scalar_operand_ref(expr, context, hooks),
        Expr::Column { table, name } => {
            if let Some(operand) = lookup_column_operand_ref(table.as_deref(), name, context) {
                return Ok(operand);
            }
            let operand = eval_operand(expr, context, hooks)?;
            Ok(ScalarOperand {
                value: Cow::Owned(operand.value),
                affinity: operand.affinity,
            })
        }
        Expr::Literal(literal) => Ok(ScalarOperand {
            value: Cow::Owned(literal_value(literal)),
            affinity: match literal {
                Literal::SubqueryValue {
                    affinity: Some(name),
                    ..
                } => Some(Affinity::of_type(Some(name))),
                _ => None,
            },
        }),
        Expr::Collate { expr, collation } => {
            if hooks.resolve_collation(collation).is_none() {
                return Err(Error::Collation(collation.clone()));
            }
            eval_scalar_operand_ref(expr, context, hooks)
        }
        _ => {
            let operand = eval_operand(expr, context, hooks)?;
            Ok(ScalarOperand {
                value: Cow::Owned(operand.value),
                affinity: operand.affinity,
            })
        }
    }
}

/// Looks up a plain column operand without cloning its value.
///
/// Returns `None` for outer scopes, ambiguous names, and missing columns so
/// the general evaluator reports the exact SQLite error.
fn lookup_column_operand_ref<'a>(
    table: Option<&str>,
    name: &str,
    context: &'a RowContext<'_>,
) -> Option<ScalarOperand<'a>> {
    if context.outer.is_some() {
        return None;
    }
    if let Some(qualifier) = table {
        let (skip, qualifier) = outer_column_table(qualifier);
        if skip != 0 {
            return None;
        }
        let mut found: Option<ScalarOperand<'a>> = None;
        for source in context.tables {
            if !source.name.eq_ignore_ascii_case(qualifier) {
                continue;
            }
            let candidate = if let Some(index) = column_index(source, name) {
                Some(ScalarOperand {
                    value: Cow::Borrowed(source.values.get(index).unwrap_or(&NULL_VALUE)),
                    affinity: source.affinities.get(index).copied(),
                })
            } else if is_rowid_name(name) {
                match source.rowid {
                    Some(rowid) => Some(ScalarOperand {
                        value: Cow::Owned(Value::Integer(rowid)),
                        affinity: source.has_rowid.then_some(Affinity::Integer),
                    }),
                    None if source.has_rowid => Some(ScalarOperand {
                        value: Cow::Borrowed(&NULL_VALUE),
                        affinity: source.has_rowid.then_some(Affinity::Integer),
                    }),
                    None => None,
                }
            } else {
                None
            };
            if candidate.is_some() {
                if found.is_some() {
                    return None;
                }
                found = candidate;
            }
        }
        return found;
    }

    let mut found: Option<ScalarOperand<'a>> = None;
    for source in context.tables {
        let Some(index) = visible_column_index(source, name) else {
            continue;
        };
        if found.is_some() {
            return None;
        }
        found = Some(if let Some(Some(merged)) = source.merged.get(index) {
            ScalarOperand {
                value: Cow::Borrowed(&merged.value),
                affinity: merged
                    .affinity
                    .or_else(|| source.affinities.get(index).copied()),
            }
        } else {
            ScalarOperand {
                value: Cow::Borrowed(source.values.get(index).unwrap_or(&NULL_VALUE)),
                affinity: source.affinities.get(index).copied(),
            }
        });
    }
    if found.is_some() {
        return found;
    }
    if is_rowid_name(name) && context.tables.len() == 1 {
        let source = &context.tables[0];
        let rowid = source.rowid?;
        return Some(ScalarOperand {
            value: Cow::Owned(Value::Integer(rowid)),
            affinity: source.has_rowid.then_some(Affinity::Integer),
        });
    }
    None
}

/// Whether applying `affinity` would change `value`.
fn affinity_changes(value: &Value, affinity: Affinity) -> bool {
    match affinity {
        Affinity::Blob => false,
        Affinity::Text => matches!(value, Value::Integer(_) | Value::Real(_)),
        Affinity::Numeric | Affinity::Integer => {
            matches!(value, Value::Text(_) | Value::Real(_))
        }
        Affinity::Real => matches!(value, Value::Text(_) | Value::Integer(_)),
    }
}

/// Applies an optional affinity without cloning when it is a no-op.
fn apply_affinity_cow(value: &Value, affinity: Option<Affinity>) -> Cow<'_, Value> {
    match affinity {
        Some(affinity) if affinity_changes(value, affinity) => {
            Cow::Owned(value.apply_affinity(affinity))
        }
        _ => Cow::Borrowed(value),
    }
}

/// Whether `op` holds for `ordering`.
fn comparison_matches(op: BinaryOp, ordering: Ordering) -> bool {
    match op {
        BinaryOp::Eq => ordering == Ordering::Equal,
        BinaryOp::NotEq => ordering != Ordering::Equal,
        BinaryOp::Lt => ordering == Ordering::Less,
        BinaryOp::LtEq => ordering != Ordering::Greater,
        BinaryOp::Gt => ordering == Ordering::Greater,
        BinaryOp::GtEq => ordering != Ordering::Less,
        _ => false,
    }
}

/// Applies a comparison operator to two already-evaluated values.
fn compare_values(
    op: BinaryOp,
    left: &Value,
    right: &Value,
    collation: Collation,
    encoding: TextEncoding,
) -> Value {
    match left.compare_with_encoding(right, collation, encoding) {
        Some(ordering) => Value::Integer(i64::from(comparison_matches(op, ordering))),
        None => Value::Null,
    }
}

/// Compares two scalar operands, applying SQLite's affinity rules and only
/// resolving a collation when both sides are text.
fn compare_operands(
    op: BinaryOp,
    left: &ScalarOperand<'_>,
    right: &ScalarOperand<'_>,
    left_expr: &Expr,
    right_expr: &Expr,
    context: &RowContext<'_>,
) -> Value {
    let (left_affinity, right_affinity) = affinity_pair(left.affinity, right.affinity);
    let left_value = apply_affinity_cow(&left.value, left_affinity);
    let right_value = apply_affinity_cow(&right.value, right_affinity);
    if let (Value::Integer(left), Value::Integer(right)) =
        (left_value.as_ref(), right_value.as_ref())
    {
        return Value::Integer(i64::from(comparison_matches(op, left.cmp(right))));
    }
    let collation = if matches!(left_value.as_ref(), Value::Text(_))
        && matches!(right_value.as_ref(), Value::Text(_))
    {
        comparison_collation(left_expr, right_expr, context)
    } else {
        Collation::default()
    };
    compare_values(op, &left_value, &right_value, collation, context.encoding)
}

/// Borrows a plain column's value in a single-table scope, without cloning.
fn simple_column_ref<'c>(
    table: Option<&str>,
    name: &str,
    context: &'c RowContext<'_>,
) -> Option<&'c Value> {
    if context.outer.is_some() {
        return None;
    }
    let [source] = context.tables else {
        return None;
    };
    if let Some(qualifier) = table {
        let (skip, qualifier) = outer_column_table(qualifier);
        if skip != 0 || !source.name.eq_ignore_ascii_case(qualifier) {
            return None;
        }
        let index = column_index(source, name)?;
        return source.values.get(index);
    }
    let index = visible_column_index(source, name)?;
    if let Some(merged) = source.merged.get(index).and_then(Option::as_ref) {
        return Some(&merged.value);
    }
    source.values.get(index)
}

/// Evaluates a plain column operand in a single-table scope without walking
/// the scope three times for its value, affinity and collation.
///
/// Returns `None` for anything non-trivial (multiple tables, outer scopes,
/// unresolvable names) so the general path reports the exact SQLite error.
fn simple_column_operand(
    table: Option<&str>,
    name: &str,
    context: &RowContext<'_>,
) -> Option<Operand> {
    if context.outer.is_some() {
        return None;
    }
    let [source] = context.tables else {
        return None;
    };
    if let Some(qualifier) = table {
        let (skip, qualifier) = outer_column_table(qualifier);
        if skip != 0 || !source.name.eq_ignore_ascii_case(qualifier) {
            return None;
        }
        if let Some(index) = column_index(source, name) {
            return Some(Operand {
                value: source.values.get(index).cloned().unwrap_or(Value::Null),
                affinity: source.affinities.get(index).copied(),
                collation: source.collations.get(index).copied(),
            });
        }
        if is_rowid_name(name) {
            let value = match source.rowid {
                Some(rowid) => Value::Integer(rowid),
                None if source.has_rowid => Value::Null,
                None => return None,
            };
            return Some(Operand {
                value,
                affinity: source.has_rowid.then_some(Affinity::Integer),
                collation: None,
            });
        }
        return None;
    }
    if let Some(index) = visible_column_index(source, name) {
        if let Some(Some(merged)) = source.merged.get(index) {
            return Some(Operand {
                value: merged.value.clone(),
                affinity: merged
                    .affinity
                    .or_else(|| source.affinities.get(index).copied()),
                collation: merged
                    .collation
                    .or_else(|| source.collations.get(index).copied()),
            });
        }
        return Some(Operand {
            value: source.values.get(index).cloned().unwrap_or(Value::Null),
            affinity: source.affinities.get(index).copied(),
            collation: source.collations.get(index).copied(),
        });
    }
    if is_rowid_name(name) {
        let rowid = source.rowid?;
        return Some(Operand {
            value: Value::Integer(rowid),
            affinity: source.has_rowid.then_some(Affinity::Integer),
            collation: None,
        });
    }
    None
}

/// Affinity conversions SQLite applies to each side of a comparison.
pub(crate) fn affinity_pair(
    left_affinity: Option<Affinity>,
    right_affinity: Option<Affinity>,
) -> (Option<Affinity>, Option<Affinity>) {
    let numeric = |affinity: Option<Affinity>| affinity.is_some_and(Affinity::is_numeric);

    if numeric(left_affinity) && !numeric(right_affinity) {
        (None, Some(Affinity::Numeric))
    } else if numeric(right_affinity) && !numeric(left_affinity) {
        (Some(Affinity::Numeric), None)
    } else {
        match (left_affinity, right_affinity) {
            (Some(Affinity::Text), None) => (None, Some(Affinity::Text)),
            (None, Some(Affinity::Text)) => (Some(Affinity::Text), None),
            _ => (None, None),
        }
    }
}

/// Affinity conversions for two AST expressions.
pub(crate) fn comparison_affinities(
    left: &Expr,
    right: &Expr,
    context: &RowContext<'_>,
) -> (Option<Affinity>, Option<Affinity>) {
    affinity_pair(
        expression_affinity(left, context),
        expression_affinity(right, context),
    )
}

pub(crate) fn apply_optional_affinity(value: Value, affinity: Option<Affinity>) -> Value {
    match affinity {
        Some(affinity) => value.apply_affinity(affinity),
        None => value,
    }
}

fn is_comparison(op: BinaryOp) -> bool {
    matches!(
        op,
        BinaryOp::Eq
            | BinaryOp::NotEq
            | BinaryOp::Lt
            | BinaryOp::LtEq
            | BinaryOp::Gt
            | BinaryOp::GtEq
    )
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Integer(value) => *value != 0,
        Value::Real(value) => *value != 0.0,
        Value::Text(_) | Value::Blob(_) => numeric(value).is_some_and(|num| num.to_f64() != 0.0),
    }
}

fn is_false(value: &Value) -> bool {
    !value.is_null() && !truthy(value)
}

fn and3(left: &Value, right: &Value) -> Value {
    if is_false(left) || is_false(right) {
        Value::Integer(0)
    } else if left.is_null() || right.is_null() {
        Value::Null
    } else {
        Value::Integer(1)
    }
}

fn logical_not(value: &Value) -> Value {
    if value.is_null() {
        Value::Null
    } else {
        Value::Integer(i64::from(!truthy(value)))
    }
}

fn to_text(value: &Value) -> Option<String> {
    if value.is_null() {
        None
    } else {
        Some(value.to_cli_string())
    }
}

#[inline]
fn append_i64(out: &mut String, value: i64) {
    // Append directly into the destination buffer to avoid a temporary String.
    let _ = std::fmt::Write::write_fmt(out, format_args!("{value}"));
}

#[inline]
fn concat_text_value(ls: &str, right: &Value) -> Value {
    if right.is_null() {
        return Value::Null;
    }
    match right {
        Value::Integer(r) => {
            let mut out = String::with_capacity(ls.len() + 20);
            out.push_str(ls);
            append_i64(&mut out, *r);
            Value::Text(out)
        }
        Value::Text(r) => {
            let mut out = String::with_capacity(ls.len() + r.len());
            out.push_str(ls);
            out.push_str(r);
            Value::Text(out)
        }
        _ => match to_text(right) {
            Some(r) => {
                let mut out = String::with_capacity(ls.len() + r.len());
                out.push_str(ls);
                out.push_str(&r);
                Value::Text(out)
            }
            None => Value::Null,
        },
    }
}

fn concat_values(left: &Value, right: &Value) -> Value {
    if left.is_null() || right.is_null() {
        return Value::Null;
    }
    match (left, right) {
        (Value::Text(l), Value::Text(r)) => {
            let mut out = String::with_capacity(l.len() + r.len());
            out.push_str(l);
            out.push_str(r);
            Value::Text(out)
        }
        (Value::Text(l), Value::Integer(r)) => {
            let mut out = String::with_capacity(l.len() + 20);
            out.push_str(l);
            append_i64(&mut out, *r);
            Value::Text(out)
        }
        (Value::Integer(l), Value::Text(r)) => {
            let mut out = String::with_capacity(20 + r.len());
            append_i64(&mut out, *l);
            out.push_str(r);
            Value::Text(out)
        }
        (Value::Integer(l), Value::Integer(r)) => {
            let mut out = String::with_capacity(40);
            append_i64(&mut out, *l);
            append_i64(&mut out, *r);
            Value::Text(out)
        }
        _ => match (to_text(left), to_text(right)) {
            (Some(l), Some(r)) => {
                let mut out = String::with_capacity(l.len() + r.len());
                out.push_str(&l);
                out.push_str(&r);
                Value::Text(out)
            }
            _ => Value::Null,
        },
    }
}

/// SQLite's C-string view of text: everything before the first NUL.
///
/// Several text functions (`length`, `substr`, `quote`, `LIKE`) walk text as
/// a NUL-terminated string, so an embedded NUL hides the rest even though the
/// value keeps it for storage and comparison.
pub(crate) fn c_text(text: &str) -> &str {
    text.split('\0').next().unwrap_or("")
}

/// The text a value contributes to a text predicate, truncated at the first
/// NUL like SQLite's C-string view. Text values are borrowed instead of cloned.
fn cli_text(value: &Value) -> Option<Cow<'_, str>> {
    match value {
        Value::Null => None,
        Value::Text(text) => Some(Cow::Borrowed(c_text(text))),
        _ => {
            let mut text = value.to_cli_string();
            let end = text.find('\0').unwrap_or(text.len());
            text.truncate(end);
            Some(Cow::Owned(text))
        }
    }
}

/// The parsed `ESCAPE` operand of a `LIKE`.
enum LikeEscape {
    /// The escape value is SQL NULL, making the whole predicate NULL.
    Null,
    /// The escape character, when one was given.
    Value(Option<char>),
}

fn like_escape(escape: Option<&Value>) -> Result<LikeEscape> {
    match escape {
        None => Ok(LikeEscape::Value(None)),
        Some(escape) => {
            if escape.is_null() {
                return Ok(LikeEscape::Null);
            }
            let text = cli_text(escape).unwrap_or(Cow::Borrowed(""));
            let mut chars = text.chars();
            match (chars.next(), chars.next()) {
                (Some(character), None) => Ok(LikeEscape::Value(Some(character))),
                _ => Err(Error::Message(
                    "ESCAPE expression must be a single character".to_owned(),
                )),
            }
        }
    }
}

fn like_text(text: &str, pattern: &str, escape: Option<char>) -> Result<Value> {
    crate::exec::executor::check_like_pattern(pattern)?;
    if text.is_ascii() && pattern.is_ascii() {
        // An ASCII pattern can never contain a non-ASCII escape character, so
        // such an escape behaves exactly like no escape.
        let escape = escape.and_then(|character| character.is_ascii().then_some(character as u8));
        return Ok(Value::Integer(i64::from(like_match_ascii(
            pattern.as_bytes(),
            text.as_bytes(),
            escape,
        ))));
    }
    let text: Vec<char> = text.chars().collect();
    let pattern: Vec<char> = pattern.chars().collect();
    Ok(Value::Integer(i64::from(like_match(
        &pattern, &text, escape,
    ))))
}

pub(crate) fn like(value: &Value, pattern: &Value, escape: Option<&Value>) -> Result<Value> {
    let escape = match like_escape(escape)? {
        LikeEscape::Null => return Ok(Value::Null),
        LikeEscape::Value(escape) => escape,
    };
    let (Some(text), Some(pattern)) = (cli_text(value), cli_text(pattern)) else {
        return Ok(Value::Null);
    };
    like_text(&text, &pattern, escape)
}

/// [`like_match`] over ASCII bytes, avoiding per-call `Vec<char>` allocations.
///
/// Walks the text once, remembering the last `%` as the backtrack point, so
/// the cost is linear in the text length instead of recursing per character.
fn like_match_ascii(pattern: &[u8], text: &[u8], escape: Option<u8>) -> bool {
    let mut pattern_index = 0usize;
    let mut text_index = 0usize;
    let mut star: Option<(usize, usize)> = None;
    while text_index < text.len() {
        let current = pattern.get(pattern_index).copied();
        match current {
            Some(byte) if Some(byte) == escape => {
                let Some(&escaped) = pattern.get(pattern_index + 1) else {
                    return false;
                };
                if text[text_index].eq_ignore_ascii_case(&escaped) {
                    pattern_index += 2;
                    text_index += 1;
                    continue;
                }
            }
            Some(b'%') => {
                while pattern.get(pattern_index) == Some(&b'%') {
                    pattern_index += 1;
                }
                if pattern_index == pattern.len() {
                    return true;
                }
                star = Some((pattern_index, text_index));
                continue;
            }
            Some(b'_') => {
                pattern_index += 1;
                text_index += 1;
                continue;
            }
            Some(expected) if text[text_index].eq_ignore_ascii_case(&expected) => {
                pattern_index += 1;
                text_index += 1;
                continue;
            }
            _ => {}
        }
        let Some((star_pattern, star_text)) = star else {
            return false;
        };
        let next_text = star_text + 1;
        if next_text > text.len() {
            return false;
        }
        star = Some((star_pattern, next_text));
        pattern_index = star_pattern;
        text_index = next_text;
    }
    while pattern_index < pattern.len() {
        let byte = pattern[pattern_index];
        if Some(byte) == escape {
            return false;
        }
        if byte != b'%' {
            return false;
        }
        pattern_index += 1;
    }
    true
}

/// [`like_match_ascii`] over Unicode scalar values.
///
/// This is the same iterative wildcard-backtracking algorithm as the ASCII
/// fast path, but indexed by `char` so that `_` consumes exactly one Unicode
/// character (not one byte) and non-ASCII literals compare with the same
/// ASCII-only case folding. Remembering only the most recent `%` backtrack
/// point avoids the exponential split enumeration and the per-character
/// recursion depth of the old implementation.
fn like_match(pattern: &[char], text: &[char], escape: Option<char>) -> bool {
    let mut pattern_index = 0usize;
    let mut text_index = 0usize;
    // `(pattern position just after the collapsed '%' run, current retry
    // position in the text)` for the most recent wildcard.
    let mut star: Option<(usize, usize)> = None;
    while text_index < text.len() {
        let current = pattern.get(pattern_index).copied();
        match current {
            Some(character) if Some(character) == escape => {
                let Some(&escaped) = pattern.get(pattern_index + 1) else {
                    // A trailing escape character never matches.
                    return false;
                };
                if text[text_index].eq_ignore_ascii_case(&escaped) {
                    pattern_index += 2;
                    text_index += 1;
                    continue;
                }
            }
            Some('%') => {
                while pattern.get(pattern_index) == Some(&'%') {
                    pattern_index += 1;
                }
                if pattern_index == pattern.len() {
                    return true;
                }
                star = Some((pattern_index, text_index));
                continue;
            }
            Some('_') => {
                pattern_index += 1;
                text_index += 1;
                continue;
            }
            Some(expected) if text[text_index].eq_ignore_ascii_case(&expected) => {
                pattern_index += 1;
                text_index += 1;
                continue;
            }
            _ => {}
        }
        let Some((star_pattern, star_text)) = star else {
            return false;
        };
        let next_text = star_text + 1;
        if next_text > text.len() {
            return false;
        }
        star = Some((star_pattern, next_text));
        pattern_index = star_pattern;
        text_index = next_text;
    }
    // The text is exhausted: only trailing '%' wildcards can remain. An
    // escape character here is always a dangling escape (it must quote a
    // following literal), so it never matches.
    while pattern_index < pattern.len() {
        let character = pattern[pattern_index];
        if Some(character) == escape {
            return false;
        }
        if character != '%' {
            return false;
        }
        pattern_index += 1;
    }
    true
}

/// SQLite's `GLOB`: a case-sensitive match with `*`, `?` and `[...]`.
pub(crate) fn glob(value: &Value, pattern: &Value) -> Value {
    let (Some(text), Some(pattern)) = (to_text(value), to_text(pattern)) else {
        return Value::Null;
    };
    // GLOB, like LIKE, reads operands as C strings: embedded NULs end them.
    let text: Vec<char> = c_text(&text).chars().collect();
    let pattern: Vec<char> = c_text(&pattern).chars().collect();
    Value::Integer(i64::from(glob_match(&text, &pattern)))
}

/// A direct port of SQLite's `patternCompare` for GLOB.
///
/// The character-class rules are subtle: `]` is literal as the first class
/// character, a `-` only forms a range after an earlier character, and an
/// unterminated class never matches.
#[allow(clippy::too_many_lines)]
fn glob_match(text: &[char], pattern: &[char]) -> bool {
    let mut p = 0;
    let mut t = 0;
    while p < pattern.len() {
        let c = pattern[p];
        p += 1;
        if c == '*' {
            // Skip further `*` and consume one input character per `?`.
            let mut next;
            loop {
                if p >= pattern.len() {
                    return true;
                }
                next = pattern[p];
                if next == '*' {
                    p += 1;
                } else if next == '?' {
                    p += 1;
                    if t >= text.len() {
                        return false;
                    }
                    t += 1;
                } else {
                    break;
                }
            }
            if next == '[' {
                // A class right after `*` needs a recursive search.
                while t < text.len() {
                    if glob_match(&text[t..], &pattern[p..]) {
                        return true;
                    }
                    t += 1;
                }
                return false;
            }
            while t < text.len() {
                if text[t] == next && glob_match(&text[t + 1..], &pattern[p + 1..]) {
                    return true;
                }
                t += 1;
            }
            return false;
        }
        if c == '[' {
            let Some(&character) = text.get(t) else {
                return false;
            };
            let mut index = p;
            let mut invert = false;
            if pattern.get(index) == Some(&'^') {
                invert = true;
                index += 1;
            }
            let mut seen = false;
            let mut prior: Option<char> = None;
            if pattern.get(index) == Some(&']') {
                if character == ']' {
                    seen = true;
                }
                index += 1;
            }
            let mut closed = false;
            while let Some(&class) = pattern.get(index) {
                if class == ']' {
                    closed = true;
                    index += 1;
                    break;
                }
                if class == '-'
                    && pattern.get(index + 1).is_some_and(|next| *next != ']')
                    && let Some(low) = prior
                {
                    let high = pattern[index + 1];
                    if low <= character && character <= high {
                        seen = true;
                    }
                    prior = None;
                    index += 2;
                } else {
                    if character == class {
                        seen = true;
                    }
                    prior = Some(class);
                    index += 1;
                }
            }
            if !closed || seen == invert {
                return false;
            }
            p = index;
            t += 1;
            continue;
        }
        let Some(&actual) = text.get(t) else {
            return false;
        };
        if c == actual || (c == '?' && actual != '\0') {
            t += 1;
            continue;
        }
        return false;
    }
    t == text.len()
}

/// A numeric view of a value, as SQLite uses in arithmetic.
pub enum Num {
    /// An integer.
    Int(i64),
    /// A float.
    Real(f64),
}
impl Num {
    /// The value as a float.
    #[must_use]
    pub fn to_f64(&self) -> f64 {
        match self {
            Self::Int(value) => *value as f64,
            Self::Real(value) => *value,
        }
    }

    /// The value as an integer (truncating reals).
    #[must_use]
    pub fn to_i64(&self) -> i64 {
        match self {
            Self::Int(value) => *value,
            Self::Real(value) => *value as i64,
        }
    }
}

/// SQLite's numeric conversion of a value, if it has one.
#[must_use]
pub fn numeric(value: &Value) -> Option<Num> {
    match value {
        Value::Null => None,
        Value::Integer(value) => Some(Num::Int(*value)),
        Value::Real(value) => Some(Num::Real(*value)),
        Value::Text(text) => Some(text_to_num(text)),
        Value::Blob(bytes) => Some(text_to_num(&String::from_utf8_lossy(bytes))),
    }
}

/// SQLite's numeric conversion of text: the longest numeric prefix, or 0.
///
/// Like `sqlite3AtoF`, the only special spelling accepted is `Inf` (any
/// case, after an optional sign and leading whitespace) and it must be the
/// whole remainder of the string. `NaN` and `Infinity` are not numbers.
fn text_to_num(text: &str) -> Num {
    let trimmed = text.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    let (negative, unsigned) = match trimmed.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    if unsigned.eq_ignore_ascii_case("inf") {
        return Num::Real(if negative {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        });
    }
    let Some(end) = numeric_prefix_len(trimmed) else {
        return Num::Int(0);
    };
    let prefix = &trimmed[..end];
    if let Ok(value) = prefix.parse::<i64>() {
        return Num::Int(value);
    }
    if let Ok(value) = prefix.parse::<f64>() {
        return Num::Real(value);
    }
    Num::Int(0)
}

/// Length in bytes of the longest prefix of `text` that is an ordinary
/// decimal number (`[+-]digits[.digits][e[+-]digits]`), or `None` when no
/// prefix starts one.
fn numeric_prefix_len(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut index = 0;
    if matches!(bytes.get(index), Some(b'+' | b'-')) {
        index += 1;
    }
    let mut digits = 0;
    while bytes.get(index).is_some_and(u8::is_ascii_digit) {
        index += 1;
        digits += 1;
    }
    if bytes.get(index) == Some(&b'.') {
        let dot = index;
        index += 1;
        let mut fraction = 0;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
            fraction += 1;
        }
        if digits == 0 && fraction == 0 {
            index = dot;
        } else {
            digits += fraction;
        }
    }
    if digits == 0 {
        return None;
    }
    let before_exponent = index;
    if matches!(bytes.get(index), Some(b'e' | b'E')) {
        let mut exponent = index + 1;
        if matches!(bytes.get(exponent), Some(b'+' | b'-')) {
            exponent += 1;
        }
        let exponent_start = exponent;
        while bytes.get(exponent).is_some_and(u8::is_ascii_digit) {
            exponent += 1;
        }
        if exponent > exponent_start {
            index = exponent;
        } else {
            index = before_exponent;
        }
    }
    Some(index)
}

fn negate(value: &Value) -> Value {
    match numeric(value) {
        None => Value::Null,
        Some(Num::Int(value)) => value
            .checked_neg()
            .map_or(Value::Real(-(value as f64)), Value::Integer),
        Some(Num::Real(value)) => real_result(-value),
    }
}

#[inline]
fn arithmetic_int(op: BinaryOp, left: i64, right: i64) -> Value {
    match op {
        BinaryOp::Add => left
            .checked_add(right)
            .map_or_else(|| real_result((left as f64) + (right as f64)), Value::Integer),
        BinaryOp::Sub => left
            .checked_sub(right)
            .map_or_else(|| real_result((left as f64) - (right as f64)), Value::Integer),
        BinaryOp::Mul => left
            .checked_mul(right)
            .map_or_else(|| real_result((left as f64) * (right as f64)), Value::Integer),
        BinaryOp::Div => {
            if right == 0 {
                return Value::Null;
            }
            left.checked_div(right).map_or_else(
                || real_result((left as f64) / (right as f64)),
                Value::Integer,
            )
        }
        BinaryOp::Rem => {
            if right == 0 {
                return Value::Null;
            }
            Value::Integer(left.wrapping_rem(right))
        }
        _ => unreachable!("only arithmetic operators reach here"),
    }
}

fn arithmetic(op: BinaryOp, left: &Value, right: &Value) -> Value {
    let (Some(left), Some(right)) = (numeric(left), numeric(right)) else {
        return Value::Null;
    };

    if op == BinaryOp::Rem {
        let divisor = right.to_i64();
        if divisor == 0 {
            return Value::Null;
        }
        let result = left.to_i64().wrapping_rem(divisor);
        let was_real = matches!(left, Num::Real(_)) || matches!(right, Num::Real(_));
        return if was_real {
            Value::Real(result as f64)
        } else {
            Value::Integer(result)
        };
    }

    if op == BinaryOp::Div && right.to_f64() == 0.0 {
        return Value::Null;
    }

    match (left, right) {
        (Num::Int(left), Num::Int(right)) => {
            let result = match op {
                BinaryOp::Add => left.checked_add(right),
                BinaryOp::Sub => left.checked_sub(right),
                BinaryOp::Mul => left.checked_mul(right),
                BinaryOp::Div => left.checked_div(right),
                _ => unreachable!("only arithmetic operators reach here"),
            };
            result.map_or_else(
                || real_result(apply_f64(op, left as f64, right as f64)),
                Value::Integer,
            )
        }
        (left, right) => real_result(apply_f64(op, left.to_f64(), right.to_f64())),
    }
}

/// A floating point result; NaN becomes NULL like in SQLite.
fn real_result(value: f64) -> Value {
    if value.is_nan() {
        Value::Null
    } else {
        Value::Real(value)
    }
}

fn apply_f64(op: BinaryOp, left: f64, right: f64) -> f64 {
    match op {
        BinaryOp::Add => left + right,
        BinaryOp::Sub => left - right,
        BinaryOp::Mul => left * right,
        BinaryOp::Div => left / right,
        _ => unreachable!("only arithmetic operators reach here"),
    }
}

/// Applies a scalar SQL function to already-evaluated arguments.
fn scalar_function(name: &str, args: &[Value]) -> Result<Value> {
    functions::call_scalar(name, args)
}

/// SQLite's CAST expression semantics.
fn cast_value(value: &Value, type_name: &str, encoding: TextEncoding) -> Value {
    match Affinity::of_type(Some(type_name)) {
        Affinity::Blob => match value {
            Value::Null => Value::Null,
            Value::Blob(bytes) => Value::Blob(bytes.clone()),
            other => Value::Blob(crate::storage::record::encode_text(
                &other.to_cli_string(),
                encoding,
            )),
        },
        Affinity::Text => match value {
            Value::Null => Value::Null,
            Value::Blob(bytes) => Value::Text(
                crate::storage::record::decode_text(bytes, encoding)
                    .unwrap_or_else(|_| String::from_utf8_lossy(bytes).into_owned()),
            ),
            other => Value::Text(other.to_cli_string()),
        },
        Affinity::Integer => match value {
            Value::Null => Value::Null,
            other => Value::Integer(cast_integer(other)),
        },
        Affinity::Real => match value {
            Value::Null => Value::Null,
            _ => Value::Real(numeric(&numeric_text(value)).map_or(0.0, |number| number.to_f64())),
        },
        Affinity::Numeric => match value {
            Value::Null => Value::Null,
            Value::Text(text) => {
                let number = text_to_num(text);
                let value = match number {
                    Num::Int(value) => Value::Integer(value),
                    Num::Real(value) => Value::Real(value),
                };
                crate::storage::record::normalize_cast_number(value)
            }
            Value::Blob(bytes) => {
                let text = String::from_utf8_lossy(bytes);
                let number = text_to_num(&text);
                let value = match number {
                    Num::Int(value) => Value::Integer(value),
                    Num::Real(value) => Value::Real(value),
                };
                crate::storage::record::normalize_cast_number(value)
            }
            other => other.clone(),
        },
    }
}

/// Blobs are interpreted as text before numeric conversion.
fn numeric_text(value: &Value) -> Value {
    match value {
        Value::Blob(bytes) => Value::Text(String::from_utf8_lossy(bytes).into_owned()),
        other => other.clone(),
    }
}

/// SQLite's CAST to INTEGER: an integer prefix for text, truncation for reals.
fn cast_integer(value: &Value) -> i64 {
    match value {
        Value::Integer(integer) => *integer,
        Value::Real(real) => *real as i64,
        Value::Text(text) => integer_prefix(text),
        Value::Blob(bytes) => integer_prefix(&String::from_utf8_lossy(bytes)),
        Value::Null => 0,
    }
}

fn integer_prefix(text: &str) -> i64 {
    let trimmed = text.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    let bytes = trimmed.as_bytes();
    let mut end = 0;
    if matches!(bytes.first(), Some(b'+' | b'-')) {
        end = 1;
    }
    let digits_start = end;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
    }
    if end == digits_start {
        return 0;
    }
    trimmed[..end].parse::<i64>().unwrap_or_else(|_| {
        if trimmed.starts_with('-') {
            i64::MIN
        } else {
            i64::MAX
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eval_sql(sql: &str) -> Value {
        use crate::sql::ast::{SelectItem, Statement};

        let statement = crate::sql::parser::parse_statement(&format!("SELECT {sql}")).unwrap();
        let Statement::Select(select) = statement else {
            panic!("expected a SELECT statement");
        };
        let SelectItem::Expr { expr, .. } = &select.items[0] else {
            panic!("expected an expression");
        };
        let context = RowContext::new(&[]);
        eval(expr, &context).unwrap()
    }

    #[test]
    fn arithmetic_types() {
        assert_eq!(eval_sql("1 + 2"), Value::Integer(3));
        assert_eq!(eval_sql("1 + 2.5"), Value::Real(3.5));
        assert_eq!(eval_sql("7 / 2"), Value::Integer(3));
        assert_eq!(eval_sql("7 / 2.0"), Value::Real(3.5));
        assert_eq!(eval_sql("7 % 2"), Value::Integer(1));
        assert_eq!(eval_sql("1 / 0"), Value::Null);
    }

    #[test]
    fn three_valued_logic() {
        assert_eq!(eval_sql("NULL AND 0"), Value::Integer(0));
        assert_eq!(eval_sql("NULL AND 1"), Value::Null);
        assert_eq!(eval_sql("NULL OR 1"), Value::Integer(1));
        assert_eq!(eval_sql("NULL OR 0"), Value::Null);
        assert_eq!(eval_sql("NOT NULL"), Value::Null);
        assert_eq!(eval_sql("NOT 0"), Value::Integer(1));
    }

    #[test]
    fn comparison_across_classes() {
        assert_eq!(eval_sql("1 = 1.0"), Value::Integer(1));
        assert_eq!(eval_sql("1 = '1'"), Value::Integer(0));
        assert_eq!(eval_sql("2 < 'x'"), Value::Integer(1));
        assert_eq!(eval_sql("NULL = NULL"), Value::Null);
        assert_eq!(eval_sql("NULL IS NULL"), Value::Integer(1));
        assert_eq!(eval_sql("1 IS 1.0"), Value::Integer(1));
    }

    #[test]
    fn like_patterns() {
        assert_eq!(eval_sql("'hello' LIKE 'h%'"), Value::Integer(1));
        assert_eq!(eval_sql("'Hello' LIKE 'h_'"), Value::Integer(0));
        assert_eq!(eval_sql("'Hello' LIKE 'h%'"), Value::Integer(1));
        assert_eq!(eval_sql("NULL LIKE 'h%'"), Value::Null);
    }

    #[test]
    fn between_and_in() {
        assert_eq!(eval_sql("2 BETWEEN 1 AND 3"), Value::Integer(1));
        assert_eq!(eval_sql("4 BETWEEN 1 AND 3"), Value::Integer(0));
        assert_eq!(eval_sql("2 NOT BETWEEN 1 AND 3"), Value::Integer(0));
        assert_eq!(eval_sql("2 IN (1, 2, 3)"), Value::Integer(1));
        assert_eq!(eval_sql("5 IN (1, 2)"), Value::Integer(0));
        assert_eq!(eval_sql("5 IN (1, NULL)"), Value::Null);
        assert_eq!(eval_sql("5 NOT IN (1, 2)"), Value::Integer(1));
    }

    #[test]
    fn text_numeric_conversion() {
        assert_eq!(eval_sql("'12abc' + 1"), Value::Integer(13));
        assert_eq!(eval_sql("'abc' + 1"), Value::Integer(1));
        assert_eq!(eval_sql("'1.5e2x' + 0"), Value::Real(150.0));
    }

    #[test]
    fn date_time_functions() {
        assert_eq!(
            eval_sql("date('2024-02-29','+1 year')"),
            Value::Text("2025-03-01".into())
        );
        assert_eq!(
            eval_sql("datetime('2024-05-17T13:45:12+02:00')"),
            Value::Text("2024-05-17 11:45:12".into())
        );
        assert_eq!(
            eval_sql("julianday('2000-01-01')"),
            Value::Real(2_451_544.5)
        );
        assert_eq!(
            eval_sql("unixepoch('2024-01-01')"),
            Value::Integer(1_704_067_200)
        );
        assert_eq!(eval_sql("date(0)"), Value::Text("-4713-11-24".into()));
        assert_eq!(eval_sql("date(NULL)"), Value::Null);
        assert_eq!(eval_sql("date('2024-13-01')"), Value::Null);
        assert_eq!(eval_sql("CURRENT_DATE IS NOT NULL"), Value::Integer(1));
        assert_eq!(eval_sql("length(CURRENT_TIMESTAMP)"), Value::Integer(19));
    }

    #[test]
    fn sort_order() {
        assert_eq!(Value::Null.sort_cmp(&Value::Integer(1)), Ordering::Less);
        assert_eq!(
            Value::Integer(2).sort_cmp(&Value::Text("a".into())),
            Ordering::Less
        );
        assert_eq!(
            Value::Text("a".into()).sort_cmp(&Value::Text("b".into())),
            Ordering::Less
        );
    }

    #[test]
    fn like_match_unicode_iterative_backtracking() {
        // `like_match` works on `&[char]`; this keeps the assertions readable.
        fn m(pattern: &str, text: &str, escape: Option<char>) -> bool {
            let pattern: Vec<char> = pattern.chars().collect();
            let text: Vec<char> = text.chars().collect();
            like_match(&pattern, &text, escape)
        }

        // Basic Unicode LIKE semantics.
        assert!(m("é", "é", None));
        assert!(m("_", "é", None));
        assert!(m("%", "é", None));
        assert!(m("caf_", "café", None));
        assert!(m("caf%", "café", None));
        // `_` counts the non-ASCII `é` as exactly one character, not two bytes.
        assert!(!m("caf__", "café", None));

        // ASCII case folding still applies inside otherwise-Unicode strings,
        // but non-ASCII letters are not folded (matching SQLite's ASCII-only
        // LIKE case folding).
        assert!(m("café", "CAFé", None));
        assert!(!m("é", "É", None));

        // ESCAPE makes the following wildcard/escape character literal.
        let backslash = Some('\\');
        assert!(m(r"100\%", "100%", backslash));
        assert!(!m(r"100\%", "100x", backslash));
        assert!(m(r"a\_b", "a_b", backslash));
        assert!(!m(r"a\_b", "axb", backslash));
        assert!(m(r"a\\b", r"a\b", backslash));
        assert!(!m("abc\\", "abc", backslash)); // dangling escape never matches

        // Regression for the recursive matcher: many `%é` splits followed by a
        // suffix that cannot match made the old implementation enumerate every
        // split of every '%' (exponential time) and recurse one frame per text
        // character (~50k frames). The iterative backtracker resolves this in
        // a single bounded pass. No timing assertions: it must simply return.
        let all_acute = "é".repeat(50_000);
        let acute_then_z = format!("{}z", "é".repeat(49_999));
        assert_eq!(acute_then_z.chars().count(), 50_000);

        let repeated_acute = format!("{}%z", "%é".repeat(200));
        assert!(!m(&repeated_acute, &all_acute, None)); // no 'z' in the text
        assert!(m(&repeated_acute, &acute_then_z, None)); // trailing 'z' matches

        let impossible_suffix = format!("{}%q", "%é".repeat(200));
        assert!(!m(&impossible_suffix, &acute_then_z, None)); // 'q' absent
    }
}
