//! Connection-limit checks performed while preparing a statement.
//!
//! SQLite records every `sqlite3_limit` value per connection and rejects a
//! statement that exceeds a limit at prepare time. The FFI layer keeps the
//! same table on the connection; this module walks the parsed statement to
//! enforce the limits the engine's AST exposes (column count, expression
//! depth, compound terms, function arguments and attached databases).

use rusty_sqlite::sql::ast::{
    Compound, CreateIndex, CreateTable, CreateTrigger, Delete, Expr, FrameBound, Insert,
    InsertSource, OrderTerm, Query, Select, SelectItem, Statement, TableRef, TableSource, Update,
    UpsertAction, Values, With,
};

use crate::{
    SQLITE_ERROR,
    config::{
        SQLITE_LIMIT_ATTACHED, SQLITE_LIMIT_COLUMN, SQLITE_LIMIT_COMPOUND_SELECT,
        SQLITE_LIMIT_EXPR_DEPTH, SQLITE_LIMIT_FUNCTION_ARG, limit,
    },
    db::sqlite3,
};

type LimitResult = Result<(), (i32, String)>;

fn error(message: String) -> (i32, String) {
    (SQLITE_ERROR, message)
}

struct Checker {
    column: Option<i32>,
    expr_depth: Option<i32>,
    compound: Option<i32>,
    function_arg: Option<i32>,
}

impl Checker {
    fn new(db: &sqlite3) -> Self {
        let get = |id| limit(db, id).filter(|limit| *limit >= 0);
        Self {
            column: get(SQLITE_LIMIT_COLUMN),
            expr_depth: get(SQLITE_LIMIT_EXPR_DEPTH),
            compound: get(SQLITE_LIMIT_COMPOUND_SELECT),
            function_arg: get(SQLITE_LIMIT_FUNCTION_ARG),
        }
    }

    fn columns(&self, count: usize, message: impl FnOnce() -> String) -> LimitResult {
        if let Some(limit) = self.column
            && count > limit as usize
        {
            return Err(error(message()));
        }
        Ok(())
    }

    fn exprs<'a>(&self, exprs: impl IntoIterator<Item = &'a Expr>, depth: usize) -> LimitResult {
        for expr in exprs {
            self.expr(expr, depth)?;
        }
        Ok(())
    }

    fn order_terms(&self, terms: &[OrderTerm], depth: usize) -> LimitResult {
        self.exprs(terms.iter().map(|term| &term.expr), depth)
    }

    fn with(&self, with: &With) -> LimitResult {
        for cte in &with.ctes {
            self.query(&cte.body)?;
        }
        Ok(())
    }

    fn query(&self, query: &Query) -> LimitResult {
        match query {
            Query::Select(select) => self.select(select),
            Query::Compound(compound) => self.compound(compound),
        }
    }

    fn compound(&self, compound: &Compound) -> LimitResult {
        if let Some(limit) = self.compound
            && compound.parts.len() > limit as usize
        {
            return Err(error("too many terms in compound SELECT".to_owned()));
        }
        if let Some(with) = &compound.with {
            self.with(with)?;
        }
        for part in &compound.parts {
            self.select(part)?;
        }
        self.order_terms(&compound.order_by, 0)?;
        if let Some(limit) = &compound.limit {
            self.expr(limit, 0)?;
        }
        if let Some(offset) = &compound.offset {
            self.expr(offset, 0)?;
        }
        Ok(())
    }

    fn table_ref(&self, table: &TableRef) -> LimitResult {
        match &table.source {
            TableSource::Subquery(query) => self.query(query)?,
            TableSource::Function { args, .. } | TableSource::TableValuedFunction { args, .. } => {
                self.exprs(args, 0)?;
            }
            TableSource::Join(tables) => {
                for table in tables {
                    self.table_ref(table)?;
                }
            }
            TableSource::RecursiveCte(cte) => {
                self.query(&cte.initial)?;
                self.query(&cte.term)?;
                self.order_terms(&cte.order_by, 0)?;
                if let Some(limit) = &cte.limit {
                    self.expr(limit, 0)?;
                }
                if let Some(offset) = &cte.offset {
                    self.expr(offset, 0)?;
                }
            }
            TableSource::Table(_) | TableSource::CteRef(_) => {}
        }
        if let rusty_sqlite::sql::ast::JoinConstraint::On(expr) = &table.constraint {
            self.expr(expr, 0)?;
        }
        Ok(())
    }

    fn select_items(&self, items: &[SelectItem]) -> LimitResult {
        for item in items {
            if let SelectItem::Expr { expr, .. } = item {
                self.expr(expr, 0)?;
            }
        }
        Ok(())
    }

    fn select(&self, select: &Select) -> LimitResult {
        if let Some(with) = &select.with {
            self.with(with)?;
        }
        if let Some(rows) = &select.values {
            for row in rows {
                self.columns(row.len(), || "too many columns in result set".to_owned())?;
                self.exprs(row, 0)?;
            }
        } else {
            self.columns(select.items.len(), || {
                "too many columns in result set".to_owned()
            })?;
            self.select_items(&select.items)?;
        }
        for table in &select.from {
            self.table_ref(table)?;
        }
        if let Some(filter) = &select.filter {
            self.expr(filter, 0)?;
        }
        self.exprs(&select.group_by, 0)?;
        if let Some(having) = &select.having {
            self.expr(having, 0)?;
        }
        for window in &select.window_defs {
            self.exprs(&window.spec.partition_by, 0)?;
            self.order_terms(&window.spec.order_by, 0)?;
            if let Some(frame) = &window.spec.frame {
                for bound in [&frame.start, &frame.end] {
                    match bound {
                        FrameBound::Preceding(expr) | FrameBound::Following(expr) => {
                            self.expr(expr, 0)?;
                        }
                        FrameBound::UnboundedPreceding
                        | FrameBound::CurrentRow
                        | FrameBound::UnboundedFollowing => {}
                    }
                }
            }
        }
        self.order_terms(&select.order_by, 0)?;
        if let Some(limit) = &select.limit {
            self.expr(limit, 0)?;
        }
        if let Some(offset) = &select.offset {
            self.expr(offset, 0)?;
        }
        Ok(())
    }

    fn create_table(&self, create: &CreateTable) -> LimitResult {
        self.columns(create.def.columns.len(), || {
            format!("too many columns on {}", create.name)
        })?;
        for (_, default) in &create.def.defaults {
            self.expr(default, 0)?;
        }
        self.exprs(create.def.checks.iter().map(|check| &check.expr), 0)?;
        for column in &create.def.columns {
            if let Some(generated) = &column.generated {
                self.expr(&generated.expr, 0)?;
            }
        }
        Ok(())
    }

    fn create_index(&self, index: &CreateIndex) -> LimitResult {
        self.columns(index.columns.len(), || {
            format!("too many columns in index on {}", index.table)
        })?;
        if let Some(filter) = &index.filter {
            self.expr(filter, 0)?;
        }
        Ok(())
    }

    fn insert(&self, insert: &Insert) -> LimitResult {
        if let Some(with) = &insert.with {
            self.with(with)?;
        }
        match &insert.source {
            InsertSource::Values(rows) => {
                for row in rows {
                    self.exprs(row, 0)?;
                }
            }
            InsertSource::Select(query) => self.query(query)?,
            InsertSource::DefaultValues => {}
        }
        for upsert in &insert.upserts {
            if let Some(filter) = upsert
                .target
                .as_ref()
                .and_then(|target| target.filter.as_ref())
            {
                self.expr(filter, 0)?;
            }
            if let UpsertAction::DoUpdate {
                assignments,
                filter,
            } = &upsert.action
            {
                for (_, expr) in assignments {
                    self.expr(expr, 0)?;
                }
                if let Some(filter) = filter {
                    self.expr(filter, 0)?;
                }
            }
        }
        self.select_items(&insert.returning)
    }

    fn update(&self, update: &Update) -> LimitResult {
        if let Some(with) = &update.with {
            self.with(with)?;
        }
        for table in &update.from {
            self.table_ref(table)?;
        }
        for assignment in &update.assignments {
            self.expr(&assignment.value, 0)?;
        }
        if let Some(filter) = &update.filter {
            self.expr(filter, 0)?;
        }
        self.select_items(&update.returning)
    }

    fn delete(&self, delete: &Delete) -> LimitResult {
        if let Some(with) = &delete.with {
            self.with(with)?;
        }
        if let Some(filter) = &delete.filter {
            self.expr(filter, 0)?;
        }
        self.select_items(&delete.returning)
    }

    fn create_trigger(&self, trigger: &CreateTrigger) -> LimitResult {
        if let Some(when) = &trigger.when {
            self.expr(when, 0)?;
        }
        for statement in &trigger.body {
            self.statement(statement)?;
        }
        Ok(())
    }

    fn statement(&self, statement: &Statement) -> LimitResult {
        match statement {
            Statement::Select(select) => self.select(select),
            Statement::Compound(compound) => self.compound(compound),
            Statement::Values(Values { rows }) => {
                for row in rows {
                    self.exprs(row, 0)?;
                }
                Ok(())
            }
            Statement::Insert(insert) => self.insert(insert),
            Statement::Update(update) => self.update(update),
            Statement::Delete(delete) => self.delete(delete),
            Statement::CreateTable(create) => self.create_table(create),
            Statement::CreateTableAs(create) => self.query(&create.select),
            Statement::CreateIndex(index) => self.create_index(index),
            Statement::CreateView(view) => self.query(&view.select),
            Statement::CreateTrigger(trigger) => self.create_trigger(trigger),
            Statement::Explain { statement, .. } => self.statement(statement),
            _ => Ok(()),
        }
    }

    fn expr(&self, expr: &Expr, depth: usize) -> LimitResult {
        if let Expr::Parenthesized(inner) = expr {
            return self.expr(inner, depth);
        }
        let depth = depth + 1;
        if let Some(limit) = self.expr_depth
            && depth > limit as usize
        {
            return Err(error(format!(
                "Expression tree is too large (maximum depth {limit})"
            )));
        }
        match expr {
            Expr::Literal(_)
            | Expr::Parameter(_)
            | Expr::TriggerValue { .. }
            | Expr::Column { .. }
            | Expr::Parenthesized(_) => {}
            Expr::Unary { expr, .. }
            | Expr::Collate { expr, .. }
            | Expr::Cast { expr, .. } => self.expr(expr, depth)?,
            Expr::Binary { left, right, .. } => {
                self.expr(left, depth)?;
                self.expr(right, depth)?;
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                self.expr(expr, depth)?;
                self.expr(low, depth)?;
                self.expr(high, depth)?;
            }
            Expr::InList { expr, list, .. } => {
                self.expr(expr, depth)?;
                self.exprs(list, depth)?;
            }
            Expr::Function {
                name,
                args,
                order_by,
                ..
            } => {
                if let Some(limit) = self.function_arg
                    && args.len() > limit as usize
                {
                    return Err(error(format!("too many arguments on function {name}")));
                }
                self.exprs(args, depth)?;
                self.order_terms(order_by, depth)?;
            }
            Expr::Like {
                expr,
                pattern,
                escape,
            } => {
                self.expr(expr, depth)?;
                self.expr(pattern, depth)?;
                if let Some(escape) = escape {
                    self.expr(escape, depth)?;
                }
            }
            Expr::Subquery(query) => self.query(query)?,
            Expr::Exists { subquery, .. } => self.query(subquery)?,
            Expr::InSubquery { expr, subquery, .. } => {
                self.expr(expr, depth)?;
                self.query(subquery)?;
            }
            Expr::InTable {
                expr,
                function_args,
                ..
            } => {
                self.expr(expr, depth)?;
                if let Some(args) = function_args {
                    self.exprs(args, depth)?;
                }
            }
            Expr::Row(items) => self.exprs(items, depth)?,
            Expr::Case {
                base,
                whens,
                else_expr,
            } => {
                if let Some(base) = base {
                    self.expr(base, depth)?;
                }
                for (when, then) in whens {
                    self.expr(when, depth)?;
                    self.expr(then, depth)?;
                }
                if let Some(else_expr) = else_expr {
                    self.expr(else_expr, depth)?;
                }
            }
            Expr::Raise { message, .. } => {
                if let Some(message) = message {
                    self.expr(message, depth)?;
                }
            }
            Expr::Filter { function, filter } => {
                self.expr(function, depth)?;
                self.expr(filter, depth)?;
            }
            Expr::Window {
                function,
                filter,
                window,
            } => {
                self.expr(function, depth)?;
                if let Some(filter) = filter {
                    self.expr(filter, depth)?;
                }
                self.exprs(&window.partition_by, depth)?;
                self.order_terms(&window.order_by, depth)?;
                if let Some(frame) = &window.frame {
                    for bound in [&frame.start, &frame.end] {
                        match bound {
                            FrameBound::Preceding(expr) | FrameBound::Following(expr) => {
                                self.expr(expr, depth)?;
                            }
                            FrameBound::UnboundedPreceding
                            | FrameBound::CurrentRow
                            | FrameBound::UnboundedFollowing => {}
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

/// Enforces the connection's `sqlite3_limit` values on `statement`.
pub(crate) fn check_statement_limits(db: &sqlite3, statement: &Statement) -> LimitResult {
    if let Statement::Attach(_) = statement {
        let max = limit(db, SQLITE_LIMIT_ATTACHED).unwrap_or(10);
        let attached = db
            .pager
            .as_ref()
            .map_or(0, |pager| pager.attached_databases().len());
        if max >= 0 && attached >= max as usize {
            return Err(error(format!("too many attached databases - max {max}")));
        }
    }
    Checker::new(db).statement(statement)
}
