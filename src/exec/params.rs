//! Bound parameter storage and substitution.
//!
//! Parameters are numbered by the parser and then replaced with literals
//! before execution, so the executor never sees an [`Expr::Parameter`].
//! Row-valued operators are expanded into scalar expressions in the same
//! pass, since the evaluator has no row value of its own.

use std::collections::HashMap;

use crate::{
    sql::ast::{
        Compound, Delete, Expr, FrameBound, FrameSpec, Insert, InsertSource, JoinConstraint,
        Literal, ParameterKind, ParameterRef, Query, Select, SelectItem, Statement, TableDef,
        TableRef, TableSource, Update, UpsertAction, WindowSpec, With,
    },
    storage::record::Value,
};

/// Values bound to a statement's parameters.
///
/// Positional values are indexed from 1, matching `?NNN`. Named values are
/// keyed by the full spelling including the sigil (`":name"`, `"@name"`,
/// `"$name"`) and are case-sensitive.
#[derive(Debug, Clone, Default)]
pub struct Params {
    positional: Vec<Value>,
    named: HashMap<String, Value>,
}

impl Params {
    /// No bindings: every parameter evaluates to `NULL`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends a positional value for the next index (`?1`, `?2`, ...).
    pub fn push(&mut self, value: Value) {
        self.positional.push(value);
    }

    /// Binds a named parameter. `name` includes the sigil, for example
    /// `":id"` or `"$value"`.
    pub fn bind(&mut self, name: impl Into<String>, value: Value) {
        self.named.insert(name.into(), value);
    }

    /// The value for a parameter: a named binding first, then the positional
    /// value at its index, else `NULL`.
    #[must_use]
    pub fn get(&self, parameter: &ParameterRef) -> Value {
        if let ParameterKind::Named { sigil, name } = &parameter.kind
            && let Some(value) = self.named.get(&format!("{sigil}{name}"))
        {
            return value.clone();
        }
        let index = parameter.index as usize;
        if index >= 1
            && let Some(value) = self.positional.get(index - 1)
        {
            return value.clone();
        }
        Value::Null
    }
}

/// Replaces every parameter in a statement with its bound value.
pub fn bind_parameters(statement: &mut Statement, params: &Params) {
    bind_statement(statement, params);
}

fn literal_from_value(value: &Value) -> Literal {
    match value {
        Value::Null => Literal::Null,
        Value::Integer(value) => Literal::Integer(*value),
        Value::Real(value) => Literal::Real(*value),
        Value::Text(value) => Literal::Text(value.clone()),
        Value::Blob(value) => Literal::Blob(value.clone()),
    }
}

fn bind_statement(statement: &mut Statement, params: &Params) {
    match statement {
        Statement::Select(select) => bind_select(select, params),
        Statement::Compound(compound) => bind_compound(compound, params),
        Statement::Values(values) => bind_values(values, params),
        Statement::Insert(insert) => bind_insert(insert, params),
        Statement::CreateTable(create) => bind_table_def(&mut create.def, params),
        Statement::CreateView(create) => bind_query(&mut create.select, params),
        Statement::CreateTrigger(create) => {
            if let Some(when) = &mut create.when {
                bind_expr(when, params);
            }
            for statement in &mut create.body {
                bind_statement(statement, params);
            }
        }
        Statement::Update(update) => bind_update(update, params),
        Statement::Delete(delete) => bind_delete(delete, params),
        Statement::Attach(attach) => bind_expr(&mut attach.expr, params),
        Statement::Vacuum(vacuum) => {
            if let Some(into) = &mut vacuum.into {
                bind_expr(into, params);
            }
        }
        _ => {}
    }
}

fn bind_values(values: &mut crate::sql::ast::Values, params: &Params) {
    for row in &mut values.rows {
        for expr in row {
            bind_expr(expr, params);
        }
    }
}

fn bind_table_def(def: &mut TableDef, params: &Params) {
    for (_, expr) in &mut def.defaults {
        bind_expr(expr, params);
    }
    for check in &mut def.checks {
        bind_expr(&mut check.expr, params);
    }
}

fn bind_select(select: &mut Select, params: &Params) {
    if let Some(with) = &mut select.with {
        bind_with(with, params);
    }
    if let Some(rows) = &mut select.values {
        for row in rows {
            for expr in row {
                bind_expr(expr, params);
            }
        }
    }
    for item in &mut select.items {
        bind_select_item(item, params);
    }
    for table in &mut select.from {
        bind_table_ref(table, params);
    }
    if let Some(filter) = &mut select.filter {
        bind_expr(filter, params);
    }
    for expr in &mut select.group_by {
        bind_expr(expr, params);
    }
    if let Some(having) = &mut select.having {
        bind_expr(having, params);
    }
    for definition in &mut select.window_defs {
        bind_window_spec(&mut definition.spec, params);
    }
    for term in &mut select.order_by {
        bind_expr(&mut term.expr, params);
    }
    if let Some(limit) = &mut select.limit {
        bind_expr(limit, params);
    }
    if let Some(offset) = &mut select.offset {
        bind_expr(offset, params);
    }
}

fn bind_select_item(item: &mut SelectItem, params: &Params) {
    if let SelectItem::Expr { expr, .. } = item {
        bind_expr(expr, params);
    }
}

fn bind_with(with: &mut With, params: &Params) {
    for cte in &mut with.ctes {
        bind_query(&mut cte.body, params);
    }
}

fn bind_table_ref(table: &mut TableRef, params: &Params) {
    match &mut table.source {
        TableSource::Subquery(query) => bind_query(query, params),
        TableSource::RecursiveCte(cte) => {
            bind_query(&mut cte.initial, params);
            bind_query(&mut cte.term, params);
            for term in &mut cte.order_by {
                bind_expr(&mut term.expr, params);
            }
            if let Some(limit) = &mut cte.limit {
                bind_expr(limit, params);
            }
            if let Some(offset) = &mut cte.offset {
                bind_expr(offset, params);
            }
        }
        TableSource::Table(_) | TableSource::CteRef(_) => {}
        TableSource::Function { args, .. } | TableSource::TableValuedFunction { args, .. } => {
            for arg in args {
                bind_expr(arg, params);
            }
        }
        TableSource::Join(tables) => {
            for table in tables {
                bind_table_ref(table, params);
            }
        }
    }
    if let JoinConstraint::On(expr) = &mut table.constraint {
        bind_expr(expr, params);
    }
    // `on` mirrors `constraint`; keep both in sync.
    if let Some(on) = &mut table.on {
        bind_expr(on, params);
    }
}

fn bind_compound(compound: &mut Compound, params: &Params) {
    if let Some(with) = &mut compound.with {
        bind_with(with, params);
    }
    for part in &mut compound.parts {
        bind_select(part, params);
    }
    for term in &mut compound.order_by {
        bind_expr(&mut term.expr, params);
    }
    if let Some(limit) = &mut compound.limit {
        bind_expr(limit, params);
    }
    if let Some(offset) = &mut compound.offset {
        bind_expr(offset, params);
    }
}

fn bind_query(query: &mut Query, params: &Params) {
    match query {
        Query::Select(select) => bind_select(select, params),
        Query::Compound(compound) => bind_compound(compound, params),
    }
}

fn bind_insert(insert: &mut Insert, params: &Params) {
    match &mut insert.source {
        InsertSource::Values(rows) => {
            for row in rows {
                for expr in row {
                    bind_expr(expr, params);
                }
            }
        }
        InsertSource::Select(query) => bind_query(query, params),
        InsertSource::DefaultValues => {}
    }
    for upsert in &mut insert.upserts {
        if let Some(target) = &mut upsert.target
            && let Some(filter) = &mut target.filter
        {
            bind_expr(filter, params);
        }
        match &mut upsert.action {
            UpsertAction::DoNothing => {}
            UpsertAction::DoUpdate {
                assignments,
                filter,
            } => {
                for (_, expr) in assignments {
                    bind_expr(expr, params);
                }
                if let Some(filter) = filter {
                    bind_expr(filter, params);
                }
            }
        }
    }
    for item in &mut insert.returning {
        bind_select_item(item, params);
    }
}

fn bind_update(update: &mut Update, params: &Params) {
    for assignment in &mut update.assignments {
        bind_expr(&mut assignment.value, params);
    }
    if let Some(filter) = &mut update.filter {
        bind_expr(filter, params);
    }
    for item in &mut update.returning {
        bind_select_item(item, params);
    }
}

fn bind_delete(delete: &mut Delete, params: &Params) {
    if let Some(filter) = &mut delete.filter {
        bind_expr(filter, params);
    }
    for item in &mut delete.returning {
        bind_select_item(item, params);
    }
}

fn bind_window_spec(spec: &mut WindowSpec, params: &Params) {
    for expr in &mut spec.partition_by {
        bind_expr(expr, params);
    }
    for term in &mut spec.order_by {
        bind_expr(&mut term.expr, params);
    }
    if let Some(frame) = &mut spec.frame {
        bind_frame(frame, params);
    }
}

fn bind_frame(frame: &mut FrameSpec, params: &Params) {
    for bound in [&mut frame.start, &mut frame.end] {
        match bound {
            FrameBound::Preceding(expr) | FrameBound::Following(expr) => {
                bind_expr(expr, params);
            }
            FrameBound::UnboundedPreceding
            | FrameBound::CurrentRow
            | FrameBound::UnboundedFollowing => {}
        }
    }
}

#[allow(clippy::too_many_lines)]
fn bind_expr(expr: &mut Expr, params: &Params) {
    match expr {
        Expr::Literal(_) | Expr::TriggerValue { .. } | Expr::Column { .. } => {}
        Expr::Parameter(parameter) => {
            let literal = literal_from_value(&params.get(parameter));
            *expr = Expr::Literal(literal);
        }
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => bind_expr(expr, params),
        Expr::Binary { left, right, .. } => {
            bind_expr(left, params);
            bind_expr(right, params);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            bind_expr(expr, params);
            bind_expr(low, params);
            bind_expr(high, params);
        }
        Expr::InList { expr, list, .. } => {
            bind_expr(expr, params);
            for item in list {
                bind_expr(item, params);
            }
        }
        Expr::Function { args, order_by, .. } => {
            for arg in args {
                bind_expr(arg, params);
            }
            for term in order_by {
                bind_expr(&mut term.expr, params);
            }
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            bind_expr(expr, params);
            bind_expr(pattern, params);
            if let Some(escape) = escape {
                bind_expr(escape, params);
            }
        }
        Expr::Subquery(query) => bind_query(query, params),
        Expr::Exists { subquery, .. } => bind_query(subquery, params),
        Expr::InSubquery { expr, subquery, .. } => {
            bind_expr(expr, params);
            bind_query(subquery, params);
        }
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            bind_expr(expr, params);
            for arg in function_args.iter_mut().flatten() {
                bind_expr(arg, params);
            }
        }
        Expr::Filter { function, filter } => {
            bind_expr(function, params);
            bind_expr(filter, params);
        }
        Expr::Row(items) => {
            for item in items {
                bind_expr(item, params);
            }
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            if let Some(base) = base {
                bind_expr(base, params);
            }
            for (when, then) in whens {
                bind_expr(when, params);
                bind_expr(then, params);
            }
            if let Some(else_expr) = else_expr {
                bind_expr(else_expr, params);
            }
        }
        Expr::Raise { message, .. } => {
            if let Some(message) = message {
                bind_expr(message, params);
            }
        }
        Expr::Window {
            function,
            filter,
            window,
        } => {
            bind_expr(function, params);
            if let Some(filter) = filter {
                bind_expr(filter, params);
            }
            bind_window_spec(window, params);
        }
    }
    // Row values have no runtime representation; expand the operators
    // SQLite accepts into scalar comparisons now that parameters are bound.
    super::values::rewrite_row_root(expr);
}
