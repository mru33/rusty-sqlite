#[allow(clippy::wildcard_imports)]
use super::*;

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

pub(in crate::exec) fn execute_parsed(
    pager: &mut Pager,
    statement: &Statement,
) -> Result<QueryResult> {
    // `now` must be the same for every date/time function in the statement.
    let _now = eval::functions::date::StatementNowGuard::enter();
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

pub(in crate::exec) fn raise_action(err: &Error) -> Option<RaiseAction> {
    match err {
        Error::Raise { action, .. } => Some(*action),
        _ => None,
    }
}

pub(in crate::exec) fn conflict_action(err: &Error) -> Option<ConflictAction> {
    match err {
        Error::Conflict { action, .. } => Some(*action),
        _ => None,
    }
}

pub(in crate::exec) fn may_write(statement: &Statement) -> bool {
    matches!(
        statement,
        Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_)
            | Statement::CreateTable(_)
            | Statement::CreateVirtualTable(_)
            | Statement::CreateIndex(_)
            | Statement::CreateView(_)
            | Statement::CreateTrigger(_)
            | Statement::DropTable(_)
            | Statement::DropIndex(_)
            | Statement::DropView(_)
            | Statement::DropTrigger(_)
            | Statement::AlterTable(_)
            | Statement::Analyze { .. }
            | Statement::Pragma(_)
    )
}

pub(in crate::exec) fn is_transaction_control(statement: &Statement) -> bool {
    matches!(
        statement,
        Statement::Begin(_)
            | Statement::Commit
            | Statement::Rollback
            | Statement::Savepoint(_)
            | Statement::Release(_)
            | Statement::RollbackTo(_)
    )
}

#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn execute_statement(
    pager: &mut Pager,
    statement: &Statement,
) -> Result<QueryResult> {
    // Every statement level is tracked so nested trigger programs share the
    // outermost statement's AUTOINCREMENT counters, and only that outermost
    // level writes them back to sqlite_sequence.
    pager.enter_statement();
    let prepared = if matches!(
        statement,
        Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_)
    ) {
        sequence::snapshot(pager)
    } else {
        Ok(())
    };
    let result = prepared.and_then(|()| match execute_in_attached(pager, statement) {
        Ok(Some(result)) => Ok(result),
        Ok(None) => execute_statement_inner(pager, statement),
        Err(err) => Err(err),
    });
    let result = match result {
        Ok(value) => sequence::finish_statement(pager).map(|()| value),
        Err(err) => Err(err),
    };
    pager.leave_statement();
    result
}

#[allow(clippy::too_many_lines)]
fn execute_statement_inner(pager: &mut Pager, statement: &Statement) -> Result<QueryResult> {
    match statement {
        Statement::Select(select) => execute_select(pager, select),
        Statement::Compound(compound) => execute_compound(pager, compound),
        Statement::Insert(insert) => {
            if let Some(vtab) = virtual_target(pager, insert.schema.as_deref(), &insert.table)? {
                execute_insert_virtual(pager, &vtab, insert)
            } else {
                execute_insert(pager, insert)
            }
        }
        Statement::CreateVirtualTable(create) => {
            execute_create_virtual_table(pager, create)?;
            Ok(QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            })
        }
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
        Statement::Update(update) => {
            if let Some(vtab) = virtual_target(pager, update.schema.as_deref(), &update.table)? {
                execute_update_virtual(pager, &vtab, update)
            } else {
                execute_update(pager, update)
            }
        }
        Statement::Delete(delete) => {
            if let Some(vtab) = virtual_target(pager, delete.schema.as_deref(), &delete.table)? {
                execute_delete_virtual(pager, &vtab, delete)
            } else {
                execute_delete(pager, delete)
            }
        }
        Statement::Begin(_) => {
            pager.begin()?;
            pager.mark_explicit_transaction();
            Ok(QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            })
        }
        Statement::Commit => {
            check_commit_foreign_keys(pager)?;
            for index in 0..pager.attached_databases().len() {
                if let Some(sub) = pager.attached_mut(index) {
                    check_commit_foreign_keys(sub)?;
                }
            }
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
        Statement::Values(values) => execute_select(pager, &Select::values(values.rows.clone())),
        Statement::CreateTableAs(create) => {
            execute_create_table_as(pager, create)?;
            Ok(empty_result())
        }
        Statement::Explain {
            query_plan,
            statement,
        } => {
            if *query_plan {
                explain_query_plan(pager, statement)
            } else {
                // The VDBE bytecode listing is not modelled.
                Err(Error::Unsupported("EXPLAIN"))
            }
        }
        Statement::Analyze { schema, name } => {
            match schema.as_deref() {
                Some(schema_name)
                    if !schema_name.eq_ignore_ascii_case("main")
                        && !schema_name.eq_ignore_ascii_case("temp") =>
                {
                    let Some(index) = pager.attached_index(schema_name) else {
                        return Err(Error::TableNotFound(format!(
                            "{schema_name}.{}",
                            name.as_deref().unwrap_or("")
                        )));
                    };
                    let _ = with_database(pager, DatabaseTarget::Attached(index), |sub| {
                        analyze(sub, None, name.as_deref())
                    })?;
                }
                _ => {
                    let _ = analyze(pager, schema.as_deref(), name.as_deref())?;
                }
            }
            Ok(empty_result())
        }
        Statement::Reindex { schema, name } => {
            execute_reindex(pager, schema.as_deref(), name.as_deref())?;
            Ok(empty_result())
        }
    }
}

/// `REINDEX`: our b-trees are always consistent, so this validates the target
/// and does nothing.
fn execute_reindex(pager: &mut Pager, schema: Option<&str>, name: Option<&str>) -> Result<()> {
    ensure_writable_schema(pager, schema)?;
    let Some(name) = name else {
        return Ok(());
    };
    let entries = schema::load(pager)?;
    if entries
        .iter()
        .any(|entry| entry.name.eq_ignore_ascii_case(name))
    {
        return Ok(());
    }
    if schema.is_none() && Collation::from_name(name).is_some() {
        return Ok(());
    }
    Err(Error::Message(
        "unable to identify the object to be reindexed".to_owned(),
    ))
}

/// Runs `f` against the pager of `target`.
pub(in crate::exec) fn with_database<R>(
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
pub(in crate::exec) fn schema_has_object(pager: &mut Pager, name: &str) -> Result<bool> {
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
pub(in crate::exec) fn resolve_table_database(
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
    crate::exec::executor::vtab::ensure_builtins();
    if crate::ext::find_module(name).is_some_and(crate::ext::Module::eponymous) {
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
pub(in crate::exec) fn ensure_writable_target(
    pager: &mut Pager,
    schema_name: Option<&str>,
    name: &str,
) -> Result<()> {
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
pub(in crate::exec) fn ensure_writable_schema(
    pager: &Pager,
    schema_name: Option<&str>,
) -> Result<()> {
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

/// Runs a statement on an attached database when it targets one.
///
/// The schema qualifier is removed first: inside the attached pager its
/// database is the main one. Connection-wide settings (foreign keys,
/// recursive triggers) are copied across because each attached database is a
/// separate pager.
fn execute_in_attached(pager: &mut Pager, statement: &Statement) -> Result<Option<QueryResult>> {
    let Some(index) = attached_target_of(pager, statement)? else {
        return Ok(None);
    };
    // INSERT ... SELECT: SQLite resolves the source query against the whole
    // connection (main first), not against the target database, so evaluate it
    // here and insert its rows into the attached database.
    if let Statement::Insert(insert) = statement
        && let InsertSource::Select(query) = &insert.source
    {
        let rows = execute_query(pager, query)?.rows;
        let values: Vec<Vec<Expr>> = rows
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|value| Expr::Literal(literal_value(value)))
                    .collect()
            })
            .collect();
        let mut inner = insert.clone();
        inner.schema = None;
        inner.source = InsertSource::Values(values);
        return execute_on_attached(pager, index, &Statement::Insert(inner)).map(Some);
    }
    execute_on_attached(pager, index, statement).map(Some)
}

/// The AST literal for a stored value.
fn literal_value(value: Value) -> Literal {
    match value {
        Value::Null => Literal::Null,
        Value::Integer(value) => Literal::Integer(value),
        Value::Real(value) => Literal::Real(value),
        Value::Text(value) => Literal::Text(value),
        Value::Blob(value) => Literal::Blob(value),
    }
}

/// Runs `statement` on the attached database at `index`.
fn execute_on_attached(
    pager: &mut Pager,
    index: usize,
    statement: &Statement,
) -> Result<QueryResult> {
    let inner = without_schema(statement);
    let foreign_keys = pager.foreign_keys();
    let defer_foreign_keys = pager.defer_foreign_keys();
    let recursive_triggers = pager.recursive_triggers();
    let in_transaction = pager.in_transaction();
    let Some(sub) = pager.attached_mut(index) else {
        return Err(Error::TableNotFound(String::new()));
    };
    sub.set_foreign_keys(foreign_keys);
    sub.set_defer_foreign_keys(defer_foreign_keys);
    sub.set_recursive_triggers(recursive_triggers);
    // A read-only main database never opens a transaction, so a writable
    // attached database runs the statement in its own.
    let owns_transaction = !in_transaction && sub.is_writable() && may_write(&inner);
    if owns_transaction {
        sub.begin()?;
    }
    let result = execute_statement(sub, &inner).and_then(|value| {
        finish_statement_foreign_keys(sub)?;
        if owns_transaction {
            sub.commit_transaction()?;
        }
        Ok(value)
    });
    if result.is_err() && owns_transaction {
        let _ = sub.rollback();
    }
    result
}

/// The attach-order index of the database a statement targets, if any.
///
/// A qualified name routes to the named database. Unqualified DML routes to
/// the first attached database that holds the table, but only when main does
/// not (SQLite searches main first). DDL without a qualifier always stays in
/// main.
fn attached_target_of(pager: &mut Pager, statement: &Statement) -> Result<Option<usize>> {
    let (schema, table, is_dml) = match statement {
        Statement::Insert(insert) => (insert.schema.as_deref(), Some(insert.table.as_str()), true),
        Statement::Update(update) => (update.schema.as_deref(), Some(update.table.as_str()), true),
        Statement::Delete(delete) => (delete.schema.as_deref(), Some(delete.table.as_str()), true),
        Statement::CreateTable(create) => (create.schema.as_deref(), None, false),
        Statement::CreateIndex(create) => (create.schema.as_deref(), None, false),
        Statement::CreateView(create) => (create.schema.as_deref(), None, false),
        Statement::CreateTrigger(create) => (create.schema.as_deref(), None, false),
        Statement::DropTable(drop) => (drop.schema.as_deref(), None, false),
        Statement::DropIndex(drop) => (drop.schema.as_deref(), None, false),
        Statement::DropView(drop) => (drop.schema.as_deref(), None, false),
        Statement::DropTrigger(drop) => (drop.schema.as_deref(), None, false),
        Statement::AlterTable(alter) => (alter.schema.as_deref(), None, false),
        _ => return Ok(None),
    };
    if let Some(schema) = schema {
        if schema.eq_ignore_ascii_case("main") || schema.eq_ignore_ascii_case("temp") {
            return Ok(None);
        }
        return Ok(pager.attached_index(schema));
    }
    if !is_dml {
        return Ok(None);
    }
    let Some(table) = table else {
        return Ok(None);
    };
    if schema_has_object(pager, table)? {
        return Ok(None);
    }
    for index in 0..pager.attached_databases().len() {
        if let Some(sub) = pager.attached_mut(index)
            && schema_has_object(sub, table)?
        {
            return Ok(Some(index));
        }
    }
    Ok(None)
}

/// A copy of `statement` with every database qualifier on its primary object
/// removed.
fn without_schema(statement: &Statement) -> Statement {
    let mut statement = statement.clone();
    match &mut statement {
        Statement::Insert(insert) => insert.schema = None,
        Statement::Update(update) => update.schema = None,
        Statement::Delete(delete) => delete.schema = None,
        Statement::CreateTable(create) => create.schema = None,
        Statement::CreateIndex(create) => create.schema = None,
        Statement::CreateView(create) => create.schema = None,
        Statement::CreateTrigger(create) => {
            create.schema = None;
            create.table_schema = None;
        }
        Statement::DropTable(drop) => drop.schema = None,
        Statement::DropIndex(drop) => drop.schema = None,
        Statement::DropView(drop) => drop.schema = None,
        Statement::DropTrigger(drop) => drop.schema = None,
        Statement::AlterTable(alter) => alter.schema = None,
        _ => {}
    }
    statement
}

/// Runs `ATTACH`: evaluates the file expression and opens the database.
pub(in crate::exec) fn execute_attach(
    pager: &mut Pager,
    attach: &crate::sql::ast::Attach,
) -> Result<()> {
    let value = eval_constant(&attach.expr)?;
    let path = match value {
        // A NULL or empty filename is SQLite's temporary database.
        Value::Null => return pager.attach_memory(&attach.name),
        Value::Text(text) => text,
        Value::Integer(integer) => integer.to_string(),
        Value::Real(real) => real.to_string(),
        Value::Blob(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
    };
    if path.is_empty() || path.eq_ignore_ascii_case(":memory:") {
        return pager.attach_memory(&attach.name);
    }
    pager.attach(&attach.name, &path)
}

/// An empty statement result.
pub(in crate::exec) fn empty_result() -> QueryResult {
    QueryResult {
        columns: Vec::new(),
        rows: Vec::new(),
    }
}
