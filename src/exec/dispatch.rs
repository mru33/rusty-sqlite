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
    // Text comparisons and encodings follow the database's encoding for the
    // whole statement, including nested subqueries and triggers.
    let _encoding = crate::storage::record::enter_text_encoding(pager.header().text_encoding);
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
            | Statement::CreateTableAs(_)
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
    vtab::fts5_clear_state();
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
    let result = prepared.and_then(|()| match execute_in_other_database(pager, statement) {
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
        DatabaseTarget::Temp => {
            let sub = pager
                .temp_pager_mut()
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

/// Whether the TEMP database holds a table or view named `name`.
pub(in crate::exec) fn temp_has_object(pager: &mut Pager, name: &str) -> Result<bool> {
    let Some(entries) = pager.temp_schema_entries()? else {
        return Ok(false);
    };
    Ok(entries.iter().any(|entry| {
        matches!(entry.kind.as_str(), "table" | "view") && entry.name.eq_ignore_ascii_case(name)
    }))
}

/// Whether the TEMP database holds any object named `name`.
pub(in crate::exec) fn temp_has_name(pager: &mut Pager, name: &str) -> Result<bool> {
    let Some(entries) = pager.temp_schema_entries()? else {
        return Ok(false);
    };
    Ok(entries
        .iter()
        .any(|entry| entry.name.eq_ignore_ascii_case(name)))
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
        } else if schema_name.eq_ignore_ascii_case("temp") {
            // Any temp reference opens the TEMP database, like SQLite's
            // in-memory temp store.
            pager.ensure_temp()?;
            DatabaseTarget::Temp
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
    // The schema tables have fixed homes: `sqlite_master` is main's and
    // `sqlite_temp_master` is temp's.
    if name.eq_ignore_ascii_case("sqlite_temp_schema")
        || name.eq_ignore_ascii_case("sqlite_temp_master")
    {
        pager.ensure_temp()?;
        return Ok(DatabaseTarget::Temp);
    }
    if name.eq_ignore_ascii_case("sqlite_schema") || name.eq_ignore_ascii_case("sqlite_master") {
        return Ok(DatabaseTarget::Main);
    }
    // Unqualified names search TEMP first, then main, then attached
    // databases in attach order.
    if temp_has_object(pager, name)? {
        return Ok(DatabaseTarget::Temp);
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
        if temp_has_object(pager, name)? || schema_has_object(pager, name)? {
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
    if schema_name.eq_ignore_ascii_case("main") || schema_name.eq_ignore_ascii_case("temp") {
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
    if schema_name.eq_ignore_ascii_case("main") || schema_name.eq_ignore_ascii_case("temp") {
        return Ok(());
    }
    if pager.attached_index(schema_name).is_some() {
        return Err(Error::Message(
            "attempt to write a readonly database".to_owned(),
        ));
    }
    Err(Error::Message(format!("unknown database {schema_name}")))
}

/// Runs a statement on the TEMP or an attached database when it targets one.
///
/// The schema qualifier is removed first: inside the target pager its
/// database is the main one. Connection-wide settings (foreign keys,
/// recursive triggers) are copied across because every database is a
/// separate pager.
fn execute_in_other_database(
    pager: &mut Pager,
    statement: &Statement,
) -> Result<Option<QueryResult>> {
    let Some(target) = statement_target_of(pager, statement)? else {
        return Ok(None);
    };
    // A TEMP trigger on a main table is written into the TEMP schema while
    // its target is resolved in main.
    if target == DatabaseTarget::Temp
        && let Statement::CreateTrigger(create) = statement
        && !temp_has_object(pager, &create.table)?
        && schema_has_object(pager, &create.table)?
    {
        execute_create_temp_trigger_on_main(pager, create)?;
        return Ok(Some(empty_result()));
    }
    // INSERT ... SELECT: SQLite resolves the source query against the whole
    // connection (main first), not against the target database, so evaluate it
    // here and insert its rows into the target database.
    if let Statement::Insert(insert) = statement {
        // The source of an INSERT sees the whole connection (TEMP, main and
        // attached), while the target database alone cannot. Evaluate it here
        // and hand the rows to the target as literals.
        let evaluated = match &insert.source {
            InsertSource::Select(query) => Some(execute_query(pager, query)?.rows),
            InsertSource::Values(rows) => {
                let mut evaluated = Vec::with_capacity(rows.len());
                for row in rows {
                    let mut values = Vec::with_capacity(row.len());
                    for expr in row {
                        values.push(eval_constant_query(pager, expr)?);
                    }
                    evaluated.push(values);
                }
                Some(evaluated)
            }
            InsertSource::DefaultValues => None,
        };
        if let Some(rows) = evaluated {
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
            return execute_on_database(pager, target, &Statement::Insert(inner)).map(Some);
        }
    }
    execute_on_database(pager, target, statement).map(Some)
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

/// Runs `statement` on the target database.
fn execute_on_database(
    pager: &mut Pager,
    target: DatabaseTarget,
    statement: &Statement,
) -> Result<QueryResult> {
    let inner = without_schema(statement);
    let foreign_keys = pager.foreign_keys();
    let defer_foreign_keys = pager.defer_foreign_keys();
    let recursive_triggers = pager.recursive_triggers();
    let in_transaction = pager.in_transaction();
    if target == DatabaseTarget::Temp {
        // The TEMP database may have been created after BEGIN.
        pager.sync_temp_transaction()?;
    }
    let result = with_database(pager, target, |sub| {
        // The target database can have its own text encoding.
        let _encoding = crate::storage::record::enter_text_encoding(sub.header().text_encoding);
        sub.set_foreign_keys(foreign_keys);
        sub.set_defer_foreign_keys(defer_foreign_keys);
        sub.set_recursive_triggers(recursive_triggers);
        // A read-only main database never opens a transaction, so a writable
        // target database runs the statement in its own.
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
    });
    // Inside the TEMP database its schema is the main one, so restore the
    // qualifier in errors that name a missing object.
    if target == DatabaseTarget::Temp {
        return result.map_err(|err| match err {
            Error::TableNotFound(name) if !name.contains('.') => {
                Error::TableNotFound(format!("temp.{name}"))
            }
            other => other,
        });
    }
    result
}

/// Resolves an explicit schema qualifier to a target database.
///
/// `main` stays on the main pager and is reported as `None`; `temp` opens the
/// TEMP database; anything else must be attached.
fn explicit_target(pager: &mut Pager, schema: Option<&str>) -> Result<Option<DatabaseTarget>> {
    let Some(schema) = schema else {
        return Ok(None);
    };
    if schema.eq_ignore_ascii_case("main") {
        return Ok(None);
    }
    if schema.eq_ignore_ascii_case("temp") {
        pager.ensure_temp()?;
        return Ok(Some(DatabaseTarget::Temp));
    }
    // An unknown qualifier is left to the statement itself, which reports
    // SQLite's message for its kind ("unknown database" for DDL, "no such
    // table" for DML).
    Ok(pager.attached_index(schema).map(DatabaseTarget::Attached))
}

/// The database a statement targets, when it is not the main one.
///
/// A qualified name routes to the named database. Unqualified names search
/// TEMP first, then main, then attached databases in attach order, matching
/// SQLite's resolution. DDL without a qualifier stays in main unless it
/// belongs to a TEMP object (an index or trigger on a temp table, or a drop
/// of a temp object).
fn statement_target_of(pager: &mut Pager, statement: &Statement) -> Result<Option<DatabaseTarget>> {
    match statement {
        Statement::Insert(insert) => {
            if insert.schema.is_some() {
                return explicit_target(pager, insert.schema.as_deref());
            }
            named_table_target(pager, &insert.table)
        }
        Statement::Update(update) => {
            if update.schema.is_some() {
                return explicit_target(pager, update.schema.as_deref());
            }
            named_table_target(pager, &update.table)
        }
        Statement::Delete(delete) => {
            if delete.schema.is_some() {
                return explicit_target(pager, delete.schema.as_deref());
            }
            named_table_target(pager, &delete.table)
        }
        Statement::CreateTable(create) => explicit_target(pager, create.schema.as_deref()),
        Statement::CreateTableAs(create) => explicit_target(pager, create.schema.as_deref()),
        Statement::CreateView(create) => explicit_target(pager, create.schema.as_deref()),
        Statement::CreateIndex(create) => {
            if create.schema.is_some() {
                let target = explicit_target(pager, create.schema.as_deref())?;
                if target == Some(DatabaseTarget::Temp)
                    && !temp_has_object(pager, &create.table)?
                    && schema_has_object(pager, &create.table)?
                {
                    return Err(Error::Message(format!(
                        "cannot create a TEMP index on non-TEMP table \"{}\"",
                        create.table
                    )));
                }
                return Ok(target);
            }
            named_temp_table_target(pager, &create.table)
        }
        Statement::CreateTrigger(create) => {
            if create.schema.is_some() {
                return explicit_target(pager, create.schema.as_deref());
            }
            if create.table_schema.is_some() {
                return explicit_target(pager, create.table_schema.as_deref());
            }
            named_temp_table_target(pager, &create.table)
        }
        Statement::DropTable(drop) => {
            if drop.schema.is_some() {
                return explicit_target(pager, drop.schema.as_deref());
            }
            named_object_target(pager, &drop.name)
        }
        Statement::DropIndex(drop) => {
            if drop.schema.is_some() {
                return explicit_target(pager, drop.schema.as_deref());
            }
            named_object_target(pager, &drop.name)
        }
        Statement::DropView(drop) => {
            if drop.schema.is_some() {
                return explicit_target(pager, drop.schema.as_deref());
            }
            named_object_target(pager, &drop.name)
        }
        Statement::DropTrigger(drop) => {
            if drop.schema.is_some() {
                return explicit_target(pager, drop.schema.as_deref());
            }
            named_object_target(pager, &drop.name)
        }
        Statement::AlterTable(alter) => {
            if alter.schema.is_some() {
                return explicit_target(pager, alter.schema.as_deref());
            }
            named_temp_table_target(pager, &alter.table)
        }
        _ => Ok(None),
    }
}

/// A table target for unqualified DDL: only TEMP is searched, because
/// unqualified DDL otherwise stays in main.
fn named_temp_table_target(pager: &mut Pager, table: &str) -> Result<Option<DatabaseTarget>> {
    if temp_has_object(pager, table)? {
        return Ok(Some(DatabaseTarget::Temp));
    }
    Ok(None)
}

/// A table target for unqualified DML/DDL: TEMP shadows main and attached.
fn named_table_target(pager: &mut Pager, table: &str) -> Result<Option<DatabaseTarget>> {
    if temp_has_object(pager, table)? {
        return Ok(Some(DatabaseTarget::Temp));
    }
    if schema_has_object(pager, table)? {
        return Ok(None);
    }
    for index in 0..pager.attached_databases().len() {
        if let Some(sub) = pager.attached_mut(index)
            && schema_has_object(sub, table)?
        {
            return Ok(Some(DatabaseTarget::Attached(index)));
        }
    }
    Ok(None)
}

/// A named-object target (used by DROP): TEMP is searched first.
fn named_object_target(pager: &mut Pager, name: &str) -> Result<Option<DatabaseTarget>> {
    if temp_has_name(pager, name)? {
        return Ok(Some(DatabaseTarget::Temp));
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
        Statement::CreateTableAs(create) => create.schema = None,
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
    crate::exec::executor::check_attached_databases(pager.attached_databases().len())?;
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
