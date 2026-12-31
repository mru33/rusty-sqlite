//! `sqlite3_set_authorizer`: statement authorization callbacks.
//!
//! SQLite invokes an application authorizer while a statement is prepared,
//! once for each action the statement needs. This crate walks the parsed AST
//! during `sqlite3_prepare_v2` and reports the same action codes and
//! arguments for the supported statements. Returning `SQLITE_DENY` aborts
//! preparation with `SQLITE_AUTH`.

use core::ffi::{c_char, c_int, c_void};
use std::ffi::CString;
use std::ptr;

use rusty_sqlite::sql::ast::{
    AlterTableAction, Expr, FrameBound, InsertSource, PragmaValue, Query, Select, SelectItem,
    Statement, TableRef, TableSource,
};

use crate::{
    SQLITE_AUTH, SQLITE_MISUSE, SQLITE_OK,
    db::sqlite3,
    error::cstring,
    hooks::{SQLITE_DELETE, SQLITE_INSERT, SQLITE_UPDATE},
};

/// The function pointer type of an authorizer callback (`xAuth`).
pub type AuthorizerFn = unsafe extern "C" fn(
    *mut c_void,
    c_int,
    *const c_char,
    *const c_char,
    *const c_char,
    *const c_char,
) -> c_int;
/// Authorizer callback argument accepted by `sqlite3_set_authorizer`.
pub type AuthorizerCallback = Option<AuthorizerFn>;

/// Authorizer return code: allow the action.
pub const SQLITE_OK_AUTH: c_int = 0;
/// Authorizer return code: deny the action, aborting preparation with
/// `SQLITE_AUTH`.
pub const SQLITE_DENY: c_int = 1;
/// Authorizer return code: ignore the action.
pub const SQLITE_IGNORE: c_int = 2;

/// Action code: create index.
pub const SQLITE_CREATE_INDEX: c_int = 1;
/// Action code: create table.
pub const SQLITE_CREATE_TABLE: c_int = 2;
/// Action code: create temporary index.
pub const SQLITE_CREATE_TEMP_INDEX: c_int = 3;
/// Action code: create temporary table.
pub const SQLITE_CREATE_TEMP_TABLE: c_int = 4;
/// Action code: create temporary trigger.
pub const SQLITE_CREATE_TEMP_TRIGGER: c_int = 5;
/// Action code: create temporary view.
pub const SQLITE_CREATE_TEMP_VIEW: c_int = 6;
/// Action code: create trigger.
pub const SQLITE_CREATE_TRIGGER: c_int = 7;
/// Action code: create view.
pub const SQLITE_CREATE_VIEW: c_int = 8;
/// Action code: drop index.
pub const SQLITE_DROP_INDEX: c_int = 10;
/// Action code: drop table.
pub const SQLITE_DROP_TABLE: c_int = 11;
/// Action code: drop temporary index.
pub const SQLITE_DROP_TEMP_INDEX: c_int = 12;
/// Action code: drop temporary table.
pub const SQLITE_DROP_TEMP_TABLE: c_int = 13;
/// Action code: drop temporary trigger.
pub const SQLITE_DROP_TEMP_TRIGGER: c_int = 14;
/// Action code: drop temporary view.
pub const SQLITE_DROP_TEMP_VIEW: c_int = 15;
/// Action code: drop trigger.
pub const SQLITE_DROP_TRIGGER: c_int = 16;
/// Action code: drop view.
pub const SQLITE_DROP_VIEW: c_int = 17;
/// Action code: run a pragma.
pub const SQLITE_PRAGMA: c_int = 19;
/// Action code: read a column.
pub const SQLITE_READ: c_int = 20;
/// Action code: select rows.
pub const SQLITE_SELECT: c_int = 21;
/// Action code: transaction control.
pub const SQLITE_TRANSACTION: c_int = 22;
/// Action code: attach a database.
pub const SQLITE_ATTACH: c_int = 24;
/// Action code: detach a database.
pub const SQLITE_DETACH: c_int = 25;
/// Action code: alter a table.
pub const SQLITE_ALTER_TABLE: c_int = 26;
/// Action code: reindex.
pub const SQLITE_REINDEX: c_int = 27;
/// Action code: analyze.
pub const SQLITE_ANALYZE: c_int = 28;
/// Action code: create a virtual table.
pub const SQLITE_CREATE_VTABLE: c_int = 29;
/// Action code: drop a virtual table.
pub const SQLITE_DROP_VTABLE: c_int = 30;
/// Action code: call a function.
pub const SQLITE_FUNCTION: c_int = 31;
/// Action code: savepoint control.
pub const SQLITE_SAVEPOINT: c_int = 32;
/// Action code: recursive common table expression.
pub const SQLITE_RECURSIVE: c_int = 33;

unsafe fn sqlite3_set_authorizer_inner(
    db: *mut sqlite3,
    callback: AuthorizerCallback,
    arg: *mut c_void,
) -> c_int {
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: db is live per the caller contract.
    let db = unsafe { &mut *db };
    db.authorizer = callback.map(|callback| (callback, arg));
    SQLITE_OK
}

/// Registers or removes an authorizer (`sqlite3_set_authorizer`).
///
/// Passing NULL for `callback` removes the authorizer. Returns `SQLITE_OK`,
/// or `SQLITE_MISUSE` for a NULL connection.
///
/// # Safety
///
/// `db` must be NULL or a live connection; `callback` must be NULL or a valid
/// function pointer and `arg` must remain valid while it is registered.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_set_authorizer(
    db: *mut sqlite3,
    callback: AuthorizerCallback,
    arg: *mut c_void,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_set_authorizer_inner(db, callback, arg) })
}

fn optional_cstring(text: Option<&str>) -> Option<CString> {
    text.map(cstring)
}

fn optional_ptr(text: &Option<CString>) -> *const c_char {
    text.as_ref().map_or(ptr::null(), |text| text.as_ptr())
}

struct Authorizer {
    callback: unsafe extern "C" fn(
        *mut c_void,
        c_int,
        *const c_char,
        *const c_char,
        *const c_char,
        *const c_char,
    ) -> c_int,
    arg: *mut c_void,
}

impl Authorizer {
    fn check(
        &self,
        action: c_int,
        a1: Option<&str>,
        a2: Option<&str>,
        a3: Option<&str>,
        a4: Option<&str>,
    ) -> Result<(), ()> {
        let s1 = optional_cstring(a1);
        let s2 = optional_cstring(a2);
        let s3 = optional_cstring(a3);
        let s4 = optional_cstring(a4);
        // SAFETY: the callback was registered by the C caller and each string
        // pointer is NULL or a valid NUL-terminated string alive for the call.
        let rc = unsafe {
            (self.callback)(
                self.arg,
                action,
                optional_ptr(&s1),
                optional_ptr(&s2),
                optional_ptr(&s3),
                optional_ptr(&s4),
            )
        };
        if rc == SQLITE_OK_AUTH || rc == SQLITE_IGNORE {
            Ok(())
        } else {
            Err(())
        }
    }

    fn action(
        &self,
        action: c_int,
        a1: Option<&str>,
        a2: Option<&str>,
        a3: Option<&str>,
        a4: Option<&str>,
    ) -> Result<(), ()> {
        self.check(action, a1, a2, a3, a4)
    }

    fn query(&self, query: &Query) -> Result<(), ()> {
        match query {
            Query::Select(select) => self.select(select),
            Query::Compound(compound) => {
                for part in &compound.parts {
                    self.select(part)?;
                }
                for term in &compound.order_by {
                    self.expr(&term.expr, &[], None)?;
                }
                Ok(())
            }
        }
    }

    fn select(&self, select: &Select) -> Result<(), ()> {
        self.action(SQLITE_SELECT, None, None, None, None)?;
        let scope = select
            .from
            .iter()
            .filter_map(|table| {
                table.table_name().map(|name| {
                    (
                        table.alias.clone().unwrap_or_else(|| name.to_owned()),
                        name.to_owned(),
                    )
                })
            })
            .collect::<Vec<_>>();
        for table in &select.from {
            match &table.source {
                TableSource::Subquery(query) => self.query(query)?,
                TableSource::Join(joined) => {
                    for joined_table in joined {
                        self.table_ref(joined_table)?;
                    }
                }
                TableSource::Function { args, .. }
                | TableSource::TableValuedFunction { args, .. } => {
                    for expr in args {
                        self.expr(expr, &scope, None)?;
                    }
                }
                TableSource::RecursiveCte(cte) => {
                    self.query(&cte.initial)?;
                    self.query(&cte.term)?;
                }
                TableSource::Table(_) | TableSource::CteRef(_) => {}
            }
        }
        for item in &select.items {
            match item {
                SelectItem::Expr { expr, .. } => self.expr(expr, &scope, None)?,
                SelectItem::Wildcard(qualifier) => {
                    let table = qualifier
                        .as_deref()
                        .or_else(|| scope.first().map(|(_, table)| table.as_str()));
                    if let Some(table) = table {
                        self.action(SQLITE_READ, Some(table), Some(""), Some("main"), None)?;
                    }
                }
            }
        }
        if let Some(values) = &select.values {
            for row in values {
                for expr in row {
                    self.expr(expr, &scope, None)?;
                }
            }
        }
        if let Some(filter) = &select.filter {
            self.expr(filter, &scope, None)?;
        }
        for expr in &select.group_by {
            self.expr(expr, &scope, None)?;
        }
        if let Some(having) = &select.having {
            self.expr(having, &scope, None)?;
        }
        for term in &select.order_by {
            self.expr(&term.expr, &scope, None)?;
        }
        if let Some(limit) = &select.limit {
            self.expr(limit, &scope, None)?;
        }
        if let Some(offset) = &select.offset {
            self.expr(offset, &scope, None)?;
        }
        Ok(())
    }

    fn table_ref(&self, table: &TableRef) -> Result<(), ()> {
        match &table.source {
            TableSource::Subquery(query) => self.query(query)?,
            TableSource::Join(joined) => {
                for joined_table in joined {
                    self.table_ref(joined_table)?;
                }
            }
            TableSource::Function { args, .. } | TableSource::TableValuedFunction { args, .. } => {
                for expr in args {
                    self.expr(expr, &[], None)?;
                }
            }
            TableSource::RecursiveCte(cte) => {
                self.query(&cte.initial)?;
                self.query(&cte.term)?;
            }
            TableSource::Table(_) | TableSource::CteRef(_) => {}
        }
        if let rusty_sqlite::sql::ast::JoinConstraint::On(expr) = &table.constraint {
            self.expr(expr, &[], None)?;
        }
        Ok(())
    }

    fn column_table(table: Option<&str>, scope: &[(String, String)]) -> String {
        if let Some(table) = table {
            if let Some((_, real)) = scope
                .iter()
                .find(|(alias, real)| {
                    alias.eq_ignore_ascii_case(table) || real.eq_ignore_ascii_case(table)
                })
            {
                return real.clone();
            }
            return table.to_owned();
        }
        scope
            .first()
            .map_or_else(String::new, |(_, real)| real.clone())
    }

    fn exprs<'a>(
        &self,
        exprs: impl IntoIterator<Item = &'a Expr>,
        scope: &[(String, String)],
        _owner: Option<&str>,
    ) -> Result<(), ()> {
        for expr in exprs {
            self.expr(expr, scope, _owner)?;
        }
        Ok(())
    }

    fn expr(&self, expr: &Expr, scope: &[(String, String)], owner: Option<&str>) -> Result<(), ()> {
        match expr {
            Expr::Literal(_)
            | Expr::Parameter(_)
            | Expr::TriggerValue { .. }
            | Expr::Parenthesized(_) => {
                if let Expr::Parenthesized(inner) = expr {
                    return self.expr(inner, scope, owner);
                }
            }
            Expr::Column { table, name } => {
                let table = Self::column_table(table.as_deref(), scope);
                self.action(SQLITE_READ, Some(&table), Some(name), Some("main"), owner)?;
            }
            Expr::Unary { expr, .. }
            | Expr::Collate { expr, .. }
            | Expr::Cast { expr, .. } => self.expr(expr, scope, owner)?,
            Expr::Binary { left, right, .. } => {
                self.expr(left, scope, owner)?;
                self.expr(right, scope, owner)?;
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                self.expr(expr, scope, owner)?;
                self.expr(low, scope, owner)?;
                self.expr(high, scope, owner)?;
            }
            Expr::InList { expr, list, .. } => {
                self.expr(expr, scope, owner)?;
                self.exprs(list, scope, owner)?;
            }
            Expr::Function {
                name,
                args,
                order_by,
                ..
            } => {
                self.action(SQLITE_FUNCTION, None, Some(name), None, None)?;
                self.exprs(args, scope, owner)?;
                for term in order_by {
                    self.expr(&term.expr, scope, owner)?;
                }
            }
            Expr::Like {
                expr,
                pattern,
                escape,
            } => {
                self.expr(expr, scope, owner)?;
                self.expr(pattern, scope, owner)?;
                if let Some(escape) = escape {
                    self.expr(escape, scope, owner)?;
                }
            }
            Expr::Subquery(query) | Expr::Exists { subquery: query, .. } => self.query(query)?,
            Expr::InSubquery { expr, subquery, .. } => {
                self.expr(expr, scope, owner)?;
                self.query(subquery)?;
            }
            Expr::InTable {
                expr,
                function_args,
                ..
            } => {
                self.expr(expr, scope, owner)?;
                if let Some(args) = function_args {
                    self.exprs(args, scope, owner)?;
                }
            }
            Expr::Row(items) => self.exprs(items, scope, owner)?,
            Expr::Case {
                base,
                whens,
                else_expr,
            } => {
                if let Some(base) = base {
                    self.expr(base, scope, owner)?;
                }
                for (when, then) in whens {
                    self.expr(when, scope, owner)?;
                    self.expr(then, scope, owner)?;
                }
                if let Some(else_expr) = else_expr {
                    self.expr(else_expr, scope, owner)?;
                }
            }
            Expr::Raise { message, .. } => {
                if let Some(message) = message {
                    self.expr(message, scope, owner)?;
                }
            }
            Expr::Filter { function, filter } => {
                self.expr(function, scope, owner)?;
                self.expr(filter, scope, owner)?;
            }
            Expr::Window {
                function,
                filter,
                window,
            } => {
                self.expr(function, scope, owner)?;
                if let Some(filter) = filter {
                    self.expr(filter, scope, owner)?;
                }
                for expr in &window.partition_by {
                    self.expr(expr, scope, owner)?;
                }
                for term in &window.order_by {
                    self.expr(&term.expr, scope, owner)?;
                }
                if let Some(frame) = &window.frame {
                    for bound in [&frame.start, &frame.end] {
                        if let FrameBound::Preceding(expr) | FrameBound::Following(expr) = bound {
                            self.expr(expr, scope, owner)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn select_items(&self, items: &[SelectItem], scope: &[(String, String)]) -> Result<(), ()> {
        for item in items {
            if let SelectItem::Expr { expr, .. } = item {
                self.expr(expr, scope, None)?;
            }
        }
        Ok(())
    }

    fn statement(&self, statement: &Statement) -> Result<(), ()> {
        match statement {
            Statement::Select(select) => self.select(select)?,
            Statement::Compound(compound) => {
                for part in &compound.parts {
                    self.select(part)?;
                }
            }
            Statement::Values(values) => {
                for row in &values.rows {
                    self.exprs(row, &[], None)?;
                }
            }
            Statement::Insert(insert) => {
                self.action(SQLITE_INSERT, Some(&insert.table), None, Some("main"), None)?;
                match &insert.source {
                    InsertSource::Values(rows) => {
                        for row in rows {
                            self.exprs(row, &[], None)?;
                        }
                    }
                    InsertSource::Select(query) => self.query(query)?,
                    InsertSource::DefaultValues => {}
                }
                self.select_items(&insert.returning, &[])?;
            }
            Statement::Update(update) => {
                for assignment in &update.assignments {
                    for column in &assignment.columns {
                        self.action(
                            SQLITE_UPDATE,
                            Some(&update.table),
                            Some(column),
                            Some("main"),
                            None,
                        )?;
                    }
                    self.expr(&assignment.value, &[], None)?;
                }
                if let Some(filter) = &update.filter {
                    self.expr(filter, &[], None)?;
                }
                self.select_items(&update.returning, &[])?;
            }
            Statement::Delete(delete) => {
                self.action(SQLITE_DELETE, Some(&delete.table), None, Some("main"), None)?;
                if let Some(filter) = &delete.filter {
                    self.expr(filter, &[], None)?;
                }
                self.select_items(&delete.returning, &[])?;
            }
            Statement::CreateTable(create) => {
                let action = if create.temp {
                    SQLITE_CREATE_TEMP_TABLE
                } else {
                    SQLITE_CREATE_TABLE
                };
                self.action(action, Some(&create.name), None, None, None)?;
                self.schema_def(&create.def)?;
            }
            Statement::CreateTableAs(create) => {
                let action = if create.temp {
                    SQLITE_CREATE_TEMP_TABLE
                } else {
                    SQLITE_CREATE_TABLE
                };
                self.action(action, Some(&create.name), None, None, None)?;
                self.query(&create.select)?;
            }
            Statement::CreateIndex(index) => {
                let action = if index.schema.as_deref() == Some("temp") {
                    SQLITE_CREATE_TEMP_INDEX
                } else {
                    SQLITE_CREATE_INDEX
                };
                self.action(action, Some(&index.name), Some(&index.table), None, None)?;
            }
            Statement::CreateView(view) => {
                let action = if view.temp {
                    SQLITE_CREATE_TEMP_VIEW
                } else {
                    SQLITE_CREATE_VIEW
                };
                self.action(action, Some(&view.name), None, None, None)?;
                self.query(&view.select)?;
            }
            Statement::CreateTrigger(trigger) => {
                let action = if trigger.temp {
                    SQLITE_CREATE_TEMP_TRIGGER
                } else {
                    SQLITE_CREATE_TRIGGER
                };
                self.action(action, Some(&trigger.name), Some(&trigger.table), None, None)?;
            }
            Statement::DropTable(drop) => {
                let action = if drop.schema.as_deref() == Some("temp") {
                    SQLITE_DROP_TEMP_TABLE
                } else {
                    SQLITE_DROP_TABLE
                };
                self.action(action, Some(&drop.name), None, None, None)?;
            }
            Statement::DropIndex(drop) => {
                let action = if drop.schema.as_deref() == Some("temp") {
                    SQLITE_DROP_TEMP_INDEX
                } else {
                    SQLITE_DROP_INDEX
                };
                self.action(action, Some(&drop.name), None, None, None)?;
            }
            Statement::DropView(drop) => {
                let action = if drop.schema.as_deref() == Some("temp") {
                    SQLITE_DROP_TEMP_VIEW
                } else {
                    SQLITE_DROP_VIEW
                };
                self.action(action, Some(&drop.name), None, None, None)?;
            }
            Statement::DropTrigger(drop) => {
                let action = if drop.schema.as_deref() == Some("temp") {
                    SQLITE_DROP_TEMP_TRIGGER
                } else {
                    SQLITE_DROP_TRIGGER
                };
                self.action(action, Some(&drop.name), None, None, None)?;
            }
            Statement::AlterTable(alter) => {
                self.action(SQLITE_ALTER_TABLE, Some("main"), Some(&alter.table), None, None)?;
                match &alter.action {
                    AlterTableAction::AddColumn(_) => {}
                    AlterTableAction::RenameTo(_)
                    | AlterTableAction::DropColumn(_)
                    | AlterTableAction::RenameColumn { .. } => {}
                }
            }
            Statement::Pragma(pragma) => {
                let value = pragma.value.as_ref().map(|value| match value {
                    PragmaValue::Name(name) | PragmaValue::Text(name) => name.clone(),
                    PragmaValue::Integer(number) => number.to_string(),
                    PragmaValue::Real(number) => number.to_string(),
                    PragmaValue::Blob(bytes) => String::from_utf8_lossy(bytes).into_owned(),
                });
                self.action(
                    SQLITE_PRAGMA,
                    Some(&pragma.name),
                    value.as_deref(),
                    None,
                    None,
                )?;
            }
            Statement::Attach(attach) => {
                self.action(SQLITE_ATTACH, Some(&attach.name), None, None, None)?;
            }
            Statement::Detach(detach) => {
                self.action(SQLITE_DETACH, Some(&detach.name), None, None, None)?;
            }
            Statement::Begin(_) => {
                self.action(SQLITE_TRANSACTION, Some("BEGIN"), None, None, None)?;
            }
            Statement::Commit => {
                self.action(SQLITE_TRANSACTION, Some("COMMIT"), None, None, None)?;
            }
            Statement::Rollback => {
                self.action(SQLITE_TRANSACTION, Some("ROLLBACK"), None, None, None)?;
            }
            Statement::Savepoint(name) => {
                self.action(SQLITE_SAVEPOINT, Some("SAVEPOINT"), Some(name), None, None)?;
            }
            Statement::Release(name) => {
                self.action(SQLITE_SAVEPOINT, Some("RELEASE"), Some(name), None, None)?;
            }
            Statement::RollbackTo(name) => {
                self.action(SQLITE_SAVEPOINT, Some("ROLLBACK"), Some(name), None, None)?;
            }
            Statement::Explain { statement, .. } => self.statement(statement)?,
            Statement::Reindex { name, .. } => {
                self.action(SQLITE_REINDEX, name.as_deref(), None, None, None)?;
            }
            Statement::Analyze { name, .. } => {
                self.action(SQLITE_ANALYZE, name.as_deref(), None, None, None)?;
            }
            Statement::Vacuum(vacuum) => {
                if let Some(into) = &vacuum.into {
                    self.expr(into, &[], None)?;
                }
            }
            Statement::CreateVirtualTable(table) => {
                self.action(SQLITE_CREATE_VTABLE, Some(&table.name), Some(&table.module), None, None)?;
            }
        }
        Ok(())
    }

    fn schema_def(&self, def: &rusty_sqlite::sql::ast::TableDef) -> Result<(), ()> {
        for (_, default) in &def.defaults {
            self.expr(default, &[], None)?;
        }
        for check in &def.checks {
            self.expr(&check.expr, &[], None)?;
        }
        for column in &def.columns {
            if let Some(generated) = &column.generated {
                self.expr(&generated.expr, &[], None)?;
            }
        }
        Ok(())
    }
}

/// Runs the connection's authorizer over a parsed statement, if any.
pub(crate) fn check_authorizer(db: &mut sqlite3, statement: &Statement) -> Result<(), c_int> {
    let Some((callback, arg)) = db.authorizer else {
        return Ok(());
    };
    let authorizer = Authorizer { callback, arg };
    if authorizer.statement(statement).is_err() {
        db.set_error(SQLITE_AUTH, "not authorized");
        return Err(SQLITE_AUTH);
    }
    Ok(())
}
