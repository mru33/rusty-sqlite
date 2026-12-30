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
    let _active = enter_statement(ActiveStatement {
        sql: sql.to_owned(),
        ncol: statement_width(pager, &statement),
        readonly: statement_readonly(&statement),
    });
    execute_parsed(pager, &statement)
}

/// Whether a statement only reads the database, for `sqlite_stmt.ro`.
fn statement_readonly(statement: &Statement) -> bool {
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
        Statement::Explain { statement, .. } => statement_readonly(statement),
        _ => false,
    }
}

/// Result-column count of a statement when it can be known without running
/// it; used by `sqlite_stmt.ncol`.
fn statement_width(pager: &mut Pager, statement: &Statement) -> i64 {
    match statement {
        Statement::Select(select) => select_width(pager, select),
        Statement::Compound(compound) => compound
            .parts
            .first()
            .map_or(0, |select| select_width(pager, select)),
        _ => 0,
    }
}

fn select_width(pager: &mut Pager, select: &Select) -> i64 {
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
        let _active = enter_statement(ActiveStatement {
            sql: sql.to_owned(),
            ncol: statement_width(pager, &statement),
            readonly: statement_readonly(&statement),
        });
        results.push(execute_parsed(pager, &statement)?);
    }
    Ok(results)
}

pub(in crate::exec) fn execute_parsed(
    pager: &mut Pager,
    statement: &Statement,
) -> Result<QueryResult> {
    // Execution control (interrupt, progress) is consulted only while a
    // statement runs, not while it is prepared.
    pager.begin_exec();
    let result = execute_parsed_inner(pager, statement);
    pager.end_exec();
    result
}

fn execute_parsed_inner(pager: &mut Pager, statement: &Statement) -> Result<QueryResult> {
    // `now` must be the same for every date/time function in the statement.
    let _now = eval::functions::date::StatementNowGuard::enter();
    // Shell extension functions keep per-statement state (stmtrand).
    let _shell_state = eval::functions::shell::StatementStateGuard::enter();
    // Text comparisons and encodings follow the database's encoding for the
    // whole statement, including nested subqueries and triggers.
    let _encoding = crate::storage::record::enter_text_encoding(pager.header().text_encoding);
    if let Statement::CreateView(create) = statement {
        validate_create_view(create)?;
    }
    if let Statement::CreateTrigger(create) = statement {
        validate_create_trigger(create)?;
    }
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
                    .and_then(|()| check_commit_foreign_keys_all(pager))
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

/// Checks pending foreign keys of the main database and every attached
/// database before a commit.
fn check_commit_foreign_keys_all(pager: &mut Pager) -> Result<()> {
    check_commit_foreign_keys(pager)?;
    for index in 0..pager.attached_databases().len() {
        if let Some(sub) = pager.attached_mut(index) {
            check_commit_foreign_keys(sub)?;
        }
    }
    Ok(())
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
    pager.exec_check()?;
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

/// Rejects a non-TEMP view whose body names another database.
///
/// SQLite binds every unqualified name in a view to the view's own database,
/// so a view in MAIN or an attached database may only reference that database;
/// TEMP views may reference any database.
fn validate_create_view(create: &crate::sql::ast::CreateView) -> Result<()> {
    let own_schema = create.schema.as_deref().unwrap_or("main");
    if own_schema.eq_ignore_ascii_case("temp") {
        return Ok(());
    }
    let mut query = (*create.select).clone();
    let mut other: Option<String> = None;
    rewrite_query_tables(&mut query, &mut |table| {
        if other.is_some() || !matches!(table.source, TableSource::Table(_)) {
            return;
        }
        if let Some(schema) = &table.schema
            && !schema.eq_ignore_ascii_case(own_schema)
        {
            other = Some(schema.clone());
        }
    });
    if let Some(schema) = other {
        return Err(Error::Message(format!(
            "view {} cannot reference objects in database {schema}",
            create.name
        )));
    }
    Ok(())
}

/// Rejects a non-TEMP trigger whose target lies in another database, or whose
/// body qualifies a DML target.
fn validate_create_trigger(create: &crate::sql::ast::CreateTrigger) -> Result<()> {
    let own_schema = create.schema.as_deref().unwrap_or("main");
    if create.temp || own_schema.eq_ignore_ascii_case("temp") {
        return Ok(());
    }
    if let Some(schema) = &create.table_schema
        && !schema.eq_ignore_ascii_case(own_schema)
    {
        return Err(Error::Message(format!(
            "trigger {} cannot reference objects in database {schema}",
            create.name
        )));
    }
    for body_statement in &create.body {
        let qualified = match body_statement {
            Statement::Insert(insert) => insert.schema.is_some(),
            Statement::Update(update) => update.schema.is_some(),
            Statement::Delete(delete) => delete.schema.is_some(),
            _ => false,
        };
        if qualified {
            return Err(Error::Message(
                "qualified table names are not allowed on INSERT, UPDATE, and DELETE statements within triggers"
                    .to_owned(),
            ));
        }
    }
    Ok(())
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
            check_commit_foreign_keys_all(pager)?;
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
            match schema.as_deref() {
                Some(schema_name)
                    if !schema_name.eq_ignore_ascii_case("main")
                        && !schema_name.eq_ignore_ascii_case("temp") =>
                {
                    let Some(index) = pager.attached_index(schema_name) else {
                        return Err(Error::Message(format!("unknown database {schema_name}")));
                    };
                    let () = with_database(pager, DatabaseTarget::Attached(index), |sub| {
                        execute_reindex(sub, None, name.as_deref())
                    })?;
                }
                Some(schema_name) if schema_name.eq_ignore_ascii_case("temp") => {
                    if pager.temp_pager_mut().is_some() {
                        let () = with_database(pager, DatabaseTarget::Temp, |sub| {
                            execute_reindex(sub, None, name.as_deref())
                        })?;
                    } else if name.is_some() {
                        return Err(Error::Message(
                            "unable to identify the object to be reindexed".to_owned(),
                        ));
                    }
                }
                _ => {
                    execute_reindex(pager, schema.as_deref(), name.as_deref())?;
                }
            }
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
    if schema.is_none() && pager.resolve_collation("main", name).is_some() {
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
    // A TEMP trigger always lives in the TEMP schema, even when it targets a
    // table or view in MAIN or an attached database.
    if let Statement::CreateTrigger(create) = statement
        && (create.temp
            || create
                .schema
                .as_deref()
                .is_some_and(|schema| schema.eq_ignore_ascii_case("temp")))
    {
        execute_create_temp_trigger(pager, create)?;
        return Ok(Some(empty_result()));
    }
    let Some(target) = statement_target_of(pager, statement)? else {
        return Ok(None);
    };
    // Expand CTEs and evaluate uncorrelated cross-database subqueries first.
    let mut prepared = statement.clone();
    prepare_routed_statement(pager, target, &mut prepared)?;
    let target_schema = match target {
        DatabaseTarget::Temp => Some("temp".to_owned()),
        DatabaseTarget::Attached(index) => pager
            .attached_databases()
            .get(index)
            .map(|database| database.name().to_owned()),
        DatabaseTarget::Main => None,
    };
    // INSERT ... SELECT: SQLite resolves the source query against the whole
    // connection (main first), not against the target database, so evaluate it
    // here and insert its rows into the target database.
    if let Statement::Insert(insert) = &mut prepared {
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
            insert.source = InsertSource::Values(
                rows.into_iter()
                    .map(|row| {
                        row.into_iter()
                            .map(|value| Expr::Literal(literal_value(value)))
                            .collect()
                    })
                    .collect(),
            );
        }
    }

    match target {
        DatabaseTarget::Attached(index) => {
            let target_name = target_schema
                .clone()
                .ok_or_else(|| Error::TableNotFound(String::new()))?;
            let main_alias = unique_main_alias(pager);
            rewrite_bridged_statement(pager, target, &target_name, &main_alias, &mut prepared)?;
            execute_on_attached_database(pager, index, &main_alias, &prepared).map(Some)
        }
        DatabaseTarget::Temp => execute_on_temp_database(pager, &prepared)
            .map_err(|err| match err {
                Error::TableNotFound(name) if !name.contains('.') => {
                    Error::TableNotFound(format!("temp.{name}"))
                }
                other => other,
            })
            .map(Some),
        DatabaseTarget::Main => unreachable!("main is never routed"),
    }
}

/// A database name for the original main database while it is lent to an
/// attached database, unique among the connection's attached names.
fn unique_main_alias(pager: &Pager) -> String {
    let mut alias = "__rusty_main".to_owned();
    while pager
        .attached_databases()
        .iter()
        .any(|database| database.name().eq_ignore_ascii_case(&alias))
    {
        alias.push('_');
    }
    alias
}

/// Resolves an unqualified table name against the whole connection, in
/// SQLite's TEMP, MAIN, attached order.
fn resolve_connection_table(pager: &mut Pager, name: &str) -> Result<Option<DatabaseTarget>> {
    if temp_has_object(pager, name)? {
        return Ok(Some(DatabaseTarget::Temp));
    }
    if schema_has_object(pager, name)? {
        return Ok(Some(DatabaseTarget::Main));
    }
    for index in 0..pager.attached_databases().len() {
        if let Some(sub) = pager.attached_mut(index)
            && schema_has_object(sub, name)?
        {
            return Ok(Some(DatabaseTarget::Attached(index)));
        }
    }
    Ok(None)
}

/// Rewrites table references in `statement` so they resolve the same way when
/// the statement runs inside the attached target, where the target is MAIN
/// and the rest of the connection is attached under aliases.
fn rewrite_bridged_statement(
    pager: &mut Pager,
    target: DatabaseTarget,
    target_name: &str,
    main_alias: &str,
    statement: &mut Statement,
) -> Result<()> {
    match statement {
        Statement::Insert(insert) => {
            for upsert in &mut insert.upserts {
                if let Some(filter) = upsert
                    .target
                    .as_mut()
                    .and_then(|target| target.filter.as_mut())
                {
                    rewrite_expr_for_bridge(pager, filter, target, target_name, main_alias)?;
                }
                match &mut upsert.action {
                    UpsertAction::DoNothing => {}
                    UpsertAction::DoUpdate {
                        assignments,
                        filter,
                    } => {
                        for (_, expr) in assignments {
                            rewrite_expr_for_bridge(pager, expr, target, target_name, main_alias)?;
                        }
                        if let Some(filter) = filter {
                            rewrite_expr_for_bridge(
                                pager,
                                filter,
                                target,
                                target_name,
                                main_alias,
                            )?;
                        }
                    }
                }
            }
            for item in &mut insert.returning {
                if let SelectItem::Expr { expr, .. } = item {
                    rewrite_expr_for_bridge(pager, expr, target, target_name, main_alias)?;
                }
            }
        }
        Statement::Update(update) => {
            for assignment in &mut update.assignments {
                rewrite_expr_for_bridge(
                    pager,
                    &mut assignment.value,
                    target,
                    target_name,
                    main_alias,
                )?;
            }
            if let Some(filter) = &mut update.filter {
                rewrite_expr_for_bridge(pager, filter, target, target_name, main_alias)?;
            }
            for table in &mut update.from {
                rewrite_table_ref_all(pager, table, target, target_name, main_alias)?;
            }
            for item in &mut update.returning {
                if let SelectItem::Expr { expr, .. } = item {
                    rewrite_expr_for_bridge(pager, expr, target, target_name, main_alias)?;
                }
            }
        }
        Statement::Delete(delete) => {
            if let Some(filter) = &mut delete.filter {
                rewrite_expr_for_bridge(pager, filter, target, target_name, main_alias)?;
            }
            for item in &mut delete.returning {
                if let SelectItem::Expr { expr, .. } = item {
                    rewrite_expr_for_bridge(pager, expr, target, target_name, main_alias)?;
                }
            }
        }
        Statement::CreateTableAs(create) => {
            let mut failure: Option<Error> = None;
            rewrite_query_tables(&mut create.select, &mut |table| {
                if failure.is_some() {
                    return;
                }
                if let Err(err) =
                    rewrite_bridged_table_ref(pager, table, target, target_name, main_alias)
                {
                    failure = Some(err);
                }
            });
            if let Some(err) = failure {
                return Err(err);
            }
        }
        _ => {}
    }
    Ok(())
}

fn rewrite_expr_for_bridge(
    pager: &mut Pager,
    expr: &mut Expr,
    target: DatabaseTarget,
    target_name: &str,
    main_alias: &str,
) -> Result<()> {
    let mut failure: Option<Error> = None;
    rewrite_expr_tables(expr, &mut |table| {
        if failure.is_some() {
            return;
        }
        if let Err(err) = rewrite_bridged_table_ref(pager, table, target, target_name, main_alias) {
            failure = Some(err);
        }
    });
    match failure {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

fn rewrite_table_ref_all(
    pager: &mut Pager,
    table: &mut TableRef,
    target: DatabaseTarget,
    target_name: &str,
    main_alias: &str,
) -> Result<()> {
    let mut failure: Option<Error> = None;
    rewrite_table_ref_tables(table, &mut |table| {
        if failure.is_some() {
            return;
        }
        if let Err(err) = rewrite_bridged_table_ref(pager, table, target, target_name, main_alias) {
            failure = Some(err);
        }
    });
    match failure {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// Rewrites one table reference to name its database in the bridged pager.
fn rewrite_bridged_table_ref(
    pager: &mut Pager,
    table: &mut TableRef,
    target: DatabaseTarget,
    target_name: &str,
    main_alias: &str,
) -> Result<()> {
    let TableSource::Table(name) = &table.source else {
        return Ok(());
    };
    let name = name.clone();
    let chosen = match table.schema.as_deref() {
        Some(schema) => {
            if schema.eq_ignore_ascii_case(target_name) {
                Some("main".to_owned())
            } else if schema.eq_ignore_ascii_case("main") {
                Some(main_alias.to_owned())
            } else if schema.eq_ignore_ascii_case("temp") {
                if target == DatabaseTarget::Temp {
                    Some("main".to_owned())
                } else {
                    Some("temp".to_owned())
                }
            } else {
                None
            }
        }
        None => match resolve_connection_table(pager, &name)? {
            Some(DatabaseTarget::Temp) => {
                if target == DatabaseTarget::Temp {
                    Some("main".to_owned())
                } else {
                    Some("temp".to_owned())
                }
            }
            Some(DatabaseTarget::Main) => Some(main_alias.to_owned()),
            Some(DatabaseTarget::Attached(index)) => {
                if target == DatabaseTarget::Attached(index) {
                    Some("main".to_owned())
                } else {
                    Some(
                        pager
                            .attached_databases()
                            .get(index)
                            .map(|database| database.name().to_owned())
                            .ok_or_else(|| Error::TableNotFound(name.clone()))?,
                    )
                }
            }
            None => None,
        },
    };
    if let Some(chosen) = chosen {
        table.schema = Some(chosen);
    }
    Ok(())
}

/// Runs `statement` on an attached database while lending it the rest of the
/// connection: the original main database becomes an attached alias, the
/// other attached databases keep their names, and the connection's TEMP
/// database moves along so TEMP names and TEMP triggers still resolve.
fn execute_on_attached_database(
    pager: &mut Pager,
    index: usize,
    main_alias: &str,
    statement: &Statement,
) -> Result<QueryResult> {
    let foreign_keys = pager.foreign_keys();
    let defer_foreign_keys = pager.defer_foreign_keys();
    let recursive_triggers = pager.recursive_triggers();
    let in_transaction = pager.in_transaction();
    let logical_order = pager.connection_logical_order();
    let mut original = std::mem::replace(pager, Pager::open_memory()?);
    let Some((target_name, mut sub)) = original.take_attached_database(index) else {
        *pager = original;
        return Err(Error::TableNotFound(String::new()));
    };
    original.transfer_temp_to(&mut sub);
    let siblings = original.take_all_attached_databases();
    sub.push_attached_database(main_alias.to_owned(), original);
    for (name, sibling) in siblings {
        sub.push_attached_database(name, sibling);
    }
    sub.set_connection_logical_order(logical_order);
    let inner = without_schema(statement);
    let result = (|| -> Result<QueryResult> {
        let _encoding = crate::storage::record::enter_text_encoding(sub.header().text_encoding);
        sub.set_foreign_keys(foreign_keys);
        sub.set_defer_foreign_keys(defer_foreign_keys);
        sub.set_recursive_triggers(recursive_triggers);
        let owns_transaction = !in_transaction && sub.is_writable() && may_write(&inner);
        if owns_transaction {
            sub.begin()?;
        }
        let result = execute_statement_on_target(&mut sub, &inner).and_then(|value| {
            finish_statement_foreign_keys(&mut sub)?;
            if owns_transaction {
                sub.commit_transaction()?;
            }
            Ok(value)
        });
        if result.is_err() && owns_transaction {
            let _ = sub.rollback();
        }
        result
    })();

    // Restore the original connection layout, even when the statement failed.
    if let Some(alias_index) = sub.attached_index(main_alias)
        && let Some((_, mut original)) = sub.take_attached_database(alias_index)
    {
        let siblings = sub.take_all_attached_databases();
        sub.transfer_temp_to(&mut original);
        for (name, sibling) in siblings {
            original.push_attached_database(name, sibling);
        }
        if in_transaction {
            sub.mark_accessed();
        }
        original.insert_attached_database(index, target_name, sub);
        *pager = original;
    }
    result
}

/// Runs `statement` on the connection's TEMP database while lending it the
/// rest of the connection: MAIN becomes an attached alias, the other attached
/// databases keep their names, and TEMP becomes the active MAIN.
fn execute_on_temp_database(pager: &mut Pager, statement: &Statement) -> Result<QueryResult> {
    let foreign_keys = pager.foreign_keys();
    let defer_foreign_keys = pager.defer_foreign_keys();
    let recursive_triggers = pager.recursive_triggers();
    let in_transaction = pager.in_transaction();
    let logical_order = pager.connection_logical_order();
    let main_alias = unique_main_alias(pager);
    let mut original = std::mem::replace(pager, Pager::open_memory()?);
    if original.in_transaction() {
        original.sync_temp_transaction()?;
    }
    let Some(mut temp) = original.take_temp_database() else {
        *pager = original;
        return Err(Error::Message("unknown database temp".to_owned()));
    };
    let Some(mut sub) = temp.take_pager() else {
        original.restore_temp_database(temp);
        *pager = original;
        return Err(Error::Message("unknown database temp".to_owned()));
    };
    let siblings = original.take_all_attached_databases();
    sub.push_attached_database(main_alias.clone(), original);
    for (name, sibling) in siblings {
        sub.push_attached_database(name, sibling);
    }
    sub.set_connection_logical_order(logical_order);
    let inner = without_schema(statement);
    let result = (|| -> Result<QueryResult> {
        let _encoding = crate::storage::record::enter_text_encoding(sub.header().text_encoding);
        sub.set_foreign_keys(foreign_keys);
        sub.set_defer_foreign_keys(defer_foreign_keys);
        sub.set_recursive_triggers(recursive_triggers);
        let owns_transaction = !in_transaction && sub.is_writable() && may_write(&inner);
        if owns_transaction {
            sub.begin()?;
        }
        let result = execute_statement_on_target(&mut sub, &inner).and_then(|value| {
            finish_statement_foreign_keys(&mut sub)?;
            if owns_transaction {
                sub.commit_transaction()?;
            }
            Ok(value)
        });
        if result.is_err() && owns_transaction {
            let _ = sub.rollback();
        }
        result
    })();

    if let Some(alias_index) = sub.attached_index(&main_alias)
        && let Some((_, mut original)) = sub.take_attached_database(alias_index)
    {
        let siblings = sub.take_all_attached_databases();
        for (name, sibling) in siblings {
            original.push_attached_database(name, sibling);
        }
        temp.put_pager(sub);
        original.restore_temp_database(temp);
        *pager = original;
    }
    result
}

/// Runs a statement on the pager of a routed database without routing its
/// primary target again, so a TEMP table that shadows the target's name does
/// not capture the statement.
fn execute_statement_on_target(pager: &mut Pager, statement: &Statement) -> Result<QueryResult> {
    pager.enter_statement();
    let prepared = if matches!(
        statement,
        Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_)
    ) {
        sequence::snapshot(pager)
    } else {
        Ok(())
    };
    let result = prepared.and_then(|()| execute_statement_inner(pager, statement));
    let result = match result {
        Ok(value) => sequence::finish_statement(pager).map(|()| value),
        Err(err) => Err(err),
    };
    pager.leave_statement();
    result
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

/// Prepares a statement routed to an attached database before it runs there.
///
/// CTEs are expanded and subqueries that touch another database are evaluated
/// on the whole connection, because the target database alone cannot see
/// them. The target database's own subqueries are left to the sub-pager.
fn prepare_routed_statement(
    pager: &mut Pager,
    target: DatabaseTarget,
    statement: &mut Statement,
) -> Result<()> {
    match statement {
        Statement::Insert(insert) => {
            resolve_insert_ctes(insert)?;
            for upsert in &mut insert.upserts {
                if let Some(filter) = upsert
                    .target
                    .as_mut()
                    .and_then(|target| target.filter.as_mut())
                {
                    pre_evaluate_expr(pager, target, filter, true)?;
                }
                match &mut upsert.action {
                    UpsertAction::DoNothing => {}
                    UpsertAction::DoUpdate {
                        assignments,
                        filter,
                    } => {
                        for (_, expr) in assignments {
                            pre_evaluate_expr(pager, target, expr, true)?;
                        }
                        if let Some(filter) = filter {
                            pre_evaluate_expr(pager, target, filter, true)?;
                        }
                    }
                }
            }
            for item in &mut insert.returning {
                if let SelectItem::Expr { expr, .. } = item {
                    pre_evaluate_expr(pager, target, expr, true)?;
                }
            }
        }
        Statement::Update(update) => {
            resolve_update_ctes(update)?;
            for assignment in &mut update.assignments {
                pre_evaluate_expr(pager, target, &mut assignment.value, false)?;
            }
            if let Some(filter) = &mut update.filter {
                pre_evaluate_expr(pager, target, filter, false)?;
            }
            for item in &mut update.returning {
                if let SelectItem::Expr { expr, .. } = item {
                    pre_evaluate_expr(pager, target, expr, true)?;
                }
            }
        }
        Statement::Delete(delete) => {
            resolve_delete_ctes(delete)?;
            if let Some(filter) = &mut delete.filter {
                pre_evaluate_expr(pager, target, filter, false)?;
            }
            for item in &mut delete.returning {
                if let SelectItem::Expr { expr, .. } = item {
                    pre_evaluate_expr(pager, target, expr, true)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// Replaces subqueries of `expr` that are uncorrelated and reach another
/// database with their values, evaluated on the whole connection.
#[allow(clippy::too_many_lines)]
fn pre_evaluate_expr(
    pager: &mut Pager,
    target: DatabaseTarget,
    expr: &mut Expr,
    only_other: bool,
) -> Result<()> {
    match expr {
        Expr::Subquery(query) => {
            if can_pre_evaluate(pager, target, query, only_other) {
                let result = execute_query(pager, query)?;
                let width = result.columns.len();
                if width != 1 {
                    return Err(Error::Message(format!(
                        "sub-select returns {width} columns - expected 1"
                    )));
                }
                let value = result
                    .rows
                    .first()
                    .and_then(|row| row.first())
                    .cloned()
                    .unwrap_or(Value::Null);
                *expr = Expr::Literal(literal_value(value));
            }
        }
        Expr::Exists { subquery, not } => {
            if can_pre_evaluate(pager, target, subquery, only_other) {
                let exists = !execute_query(pager, subquery)?.rows.is_empty();
                *expr = Expr::Literal(Literal::Integer(i64::from(exists != *not)));
            }
        }
        Expr::InSubquery {
            expr: inner,
            subquery,
            not,
        } => {
            pre_evaluate_expr(pager, target, inner, only_other)?;
            if can_pre_evaluate(pager, target, subquery, only_other) {
                let result = execute_query(pager, subquery)?;
                let width = result.columns.len();
                if width != 1 {
                    return Err(Error::Message(format!(
                        "sub-select returns {width} columns - expected 1"
                    )));
                }
                let list = result
                    .rows
                    .into_iter()
                    .map(|row| {
                        Expr::Literal(literal_value(row.into_iter().next().unwrap_or(Value::Null)))
                    })
                    .collect();
                let inner = std::mem::replace(inner, Box::new(Expr::Literal(Literal::Null)));
                *expr = Expr::InList {
                    expr: inner,
                    list,
                    not: *not,
                };
            }
        }
        Expr::Literal(_) | Expr::Parameter(_) | Expr::TriggerValue { .. } | Expr::Column { .. } => {
        }
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => pre_evaluate_expr(pager, target, expr, only_other)?,
        Expr::Binary { left, right, .. } => {
            pre_evaluate_expr(pager, target, left, only_other)?;
            pre_evaluate_expr(pager, target, right, only_other)?;
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            pre_evaluate_expr(pager, target, expr, only_other)?;
            pre_evaluate_expr(pager, target, low, only_other)?;
            pre_evaluate_expr(pager, target, high, only_other)?;
        }
        Expr::InList { expr, list, .. } => {
            pre_evaluate_expr(pager, target, expr, only_other)?;
            for item in list {
                pre_evaluate_expr(pager, target, item, only_other)?;
            }
        }
        Expr::Function { args, order_by, .. } => {
            for arg in args {
                pre_evaluate_expr(pager, target, arg, only_other)?;
            }
            for term in order_by {
                pre_evaluate_expr(pager, target, &mut term.expr, only_other)?;
            }
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            pre_evaluate_expr(pager, target, expr, only_other)?;
            pre_evaluate_expr(pager, target, pattern, only_other)?;
            if let Some(escape) = escape {
                pre_evaluate_expr(pager, target, escape, only_other)?;
            }
        }
        Expr::Row(items) => {
            for item in items {
                pre_evaluate_expr(pager, target, item, only_other)?;
            }
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            if let Some(base) = base {
                pre_evaluate_expr(pager, target, base, only_other)?;
            }
            for (when, then) in whens {
                pre_evaluate_expr(pager, target, when, only_other)?;
                pre_evaluate_expr(pager, target, then, only_other)?;
            }
            if let Some(else_expr) = else_expr {
                pre_evaluate_expr(pager, target, else_expr, only_other)?;
            }
        }
        Expr::Raise { message, .. } => {
            if let Some(message) = message {
                pre_evaluate_expr(pager, target, message, only_other)?;
            }
        }
        Expr::Filter { function, filter } => {
            pre_evaluate_expr(pager, target, function, only_other)?;
            pre_evaluate_expr(pager, target, filter, only_other)?;
        }
        Expr::Window {
            function,
            filter,
            window,
        } => {
            pre_evaluate_expr(pager, target, function, only_other)?;
            if let Some(filter) = filter {
                pre_evaluate_expr(pager, target, filter, only_other)?;
            }
            for item in &mut window.partition_by {
                pre_evaluate_expr(pager, target, item, only_other)?;
            }
            for term in &mut window.order_by {
                pre_evaluate_expr(pager, target, &mut term.expr, only_other)?;
            }
        }
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            pre_evaluate_expr(pager, target, expr, only_other)?;
            for arg in function_args.iter_mut().flatten() {
                pre_evaluate_expr(pager, target, arg, only_other)?;
            }
        }
    }
    Ok(())
}

/// Whether a subquery can be evaluated ahead of the routed statement: it must
/// be uncorrelated and reach a database the target pager cannot see.
fn can_pre_evaluate(
    pager: &mut Pager,
    target: DatabaseTarget,
    query: &mut Query,
    only_other: bool,
) -> bool {
    if query_has_outer_ref(pager, query, &[]).unwrap_or(true) {
        return false;
    }
    !only_other || query_touches_other_database(pager, target, query)
}

/// Whether `query` reads any database other than `target`.
fn query_touches_other_database(
    pager: &mut Pager,
    target: DatabaseTarget,
    query: &mut Query,
) -> bool {
    let mut other = false;
    rewrite_query_tables(query, &mut |table| {
        if other {
            return;
        }
        if let TableSource::Table(name) = &table.source {
            match resolve_table_database(pager, table.schema.as_deref(), name) {
                Ok(database) => {
                    if database != target {
                        other = true;
                    }
                }
                Err(_) => other = true,
            }
        }
    });
    other
}

/// One relation visible to a query, for deciding whether a subquery is
/// correlated.
#[derive(Clone)]
struct ScopeRelation {
    name: String,
    columns: Option<Vec<String>>,
}

/// Whether `query` may reference a name from outside itself.
///
/// `outer` holds the relations of enclosing queries. A reference that cannot
/// be resolved inside the query is treated as an outer reference, which keeps
/// the answer conservative.
fn query_has_outer_ref(pager: &mut Pager, query: &Query, outer: &[ScopeRelation]) -> Result<bool> {
    match query {
        Query::Select(select) => select_has_outer_ref(pager, select, outer),
        Query::Compound(compound) => {
            let mut scope = outer.to_vec();
            let outer_len = outer.to_vec().len();
            if let Some(with) = &compound.with {
                for cte in &with.ctes {
                    if query_has_outer_ref(pager, &cte.body, outer)? {
                        return Ok(true);
                    }
                    scope.push(ScopeRelation {
                        name: cte.name.clone(),
                        columns: None,
                    });
                }
            }
            for part in &compound.parts {
                if select_has_outer_ref(pager, part, &scope)? {
                    return Ok(true);
                }
            }
            for term in &compound.order_by {
                if expr_has_outer_ref(pager, &term.expr, &scope, outer_len)? {
                    return Ok(true);
                }
            }
            for expr in compound.limit.iter().chain(compound.offset.iter()) {
                if expr_has_outer_ref(pager, expr, &scope, outer_len)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
    }
}

fn select_has_outer_ref(
    pager: &mut Pager,
    select: &Select,
    outer: &[ScopeRelation],
) -> Result<bool> {
    let outer_len = outer.len();
    let mut scope = outer.to_vec();
    if let Some(with) = &select.with {
        for cte in &with.ctes {
            if query_has_outer_ref(pager, &cte.body, outer)? {
                return Ok(true);
            }
            let columns = if cte.columns.is_empty() {
                query_output_columns(pager, &cte.body)?
            } else {
                Some(cte.columns.clone())
            };
            scope.push(ScopeRelation {
                name: cte.name.clone(),
                columns,
            });
        }
    }
    let cte_scope = scope.clone();
    for table in &select.from {
        collect_from_relations(pager, table, &cte_scope, &mut scope)?;
    }
    for table in &select.from {
        if from_item_has_outer_ref(pager, table, &cte_scope, &scope, outer_len)? {
            return Ok(true);
        }
    }
    for item in &select.items {
        if let SelectItem::Expr { expr, .. } = item
            && expr_has_outer_ref(pager, expr, &scope, outer_len)?
        {
            return Ok(true);
        }
    }
    for expr in select
        .filter
        .iter()
        .chain(select.group_by.iter())
        .chain(select.having.iter())
        .chain(select.order_by.iter().map(|term| &term.expr))
        .chain(select.limit.iter())
        .chain(select.offset.iter())
    {
        if expr_has_outer_ref(pager, expr, &scope, outer_len)? {
            return Ok(true);
        }
    }
    for def in &select.window_defs {
        for expr in def
            .spec
            .partition_by
            .iter()
            .chain(def.spec.order_by.iter().map(|term| &term.expr))
        {
            if expr_has_outer_ref(pager, expr, &scope, outer_len)? {
                return Ok(true);
            }
        }
    }
    if let Some(rows) = &select.values {
        for expr in rows.iter().flatten() {
            if expr_has_outer_ref(pager, expr, &scope, outer_len)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn from_item_has_outer_ref(
    pager: &mut Pager,
    table: &TableRef,
    cte_scope: &[ScopeRelation],
    scope: &[ScopeRelation],
    outer_len: usize,
) -> Result<bool> {
    if let Some(on) = &table.on
        && expr_has_outer_ref(pager, on, scope, outer_len)?
    {
        return Ok(true);
    }
    match &table.source {
        TableSource::Join(tables) => {
            for table in tables {
                if from_item_has_outer_ref(pager, table, cte_scope, scope, outer_len)? {
                    return Ok(true);
                }
            }
        }
        TableSource::Subquery(query) => {
            // A FROM subquery cannot see its siblings.
            if query_has_outer_ref(pager, query, cte_scope)? {
                return Ok(true);
            }
        }
        TableSource::RecursiveCte(cte) => {
            if query_has_outer_ref(pager, &cte.initial, cte_scope)? {
                return Ok(true);
            }
            let mut recursive_scope = cte_scope.to_vec();
            recursive_scope.push(ScopeRelation {
                name: cte.name.clone(),
                columns: None,
            });
            if query_has_outer_ref(pager, &cte.term, &recursive_scope)? {
                return Ok(true);
            }
        }
        TableSource::Function { args, .. } | TableSource::TableValuedFunction { args, .. } => {
            for arg in args {
                if expr_has_outer_ref(pager, arg, scope, outer_len)? {
                    return Ok(true);
                }
            }
        }
        TableSource::Table(_) | TableSource::CteRef(_) => {}
    }
    Ok(false)
}

#[allow(clippy::too_many_lines)]
fn expr_has_outer_ref(
    pager: &mut Pager,
    expr: &Expr,
    scope: &[ScopeRelation],
    outer_len: usize,
) -> Result<bool> {
    let _ = outer_len;
    Ok(match expr {
        Expr::Column { table, name } => !column_resolves(scope, table.as_deref(), name),
        Expr::Literal(_) | Expr::Parameter(_) | Expr::TriggerValue { .. } => false,
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => expr_has_outer_ref(pager, expr, scope, outer_len)?,
        Expr::Binary { left, right, .. } => {
            expr_has_outer_ref(pager, left, scope, outer_len)?
                || expr_has_outer_ref(pager, right, scope, outer_len)?
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            expr_has_outer_ref(pager, expr, scope, outer_len)?
                || expr_has_outer_ref(pager, low, scope, outer_len)?
                || expr_has_outer_ref(pager, high, scope, outer_len)?
        }
        Expr::InList { expr, list, .. } => {
            expr_has_outer_ref(pager, expr, scope, outer_len)?
                || list.iter().try_fold(false, |found, item| {
                    Ok::<bool, Error>(found || expr_has_outer_ref(pager, item, scope, outer_len)?)
                })?
        }
        Expr::Function { args, order_by, .. } => {
            let mut found = false;
            for arg in args {
                found = found || expr_has_outer_ref(pager, arg, scope, outer_len)?;
            }
            for term in order_by {
                found = found || expr_has_outer_ref(pager, &term.expr, scope, outer_len)?;
            }
            found
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            expr_has_outer_ref(pager, expr, scope, outer_len)?
                || expr_has_outer_ref(pager, pattern, scope, outer_len)?
                || match escape {
                    Some(escape) => expr_has_outer_ref(pager, escape, scope, outer_len)?,
                    None => false,
                }
        }
        Expr::Subquery(query) => query_has_outer_ref(pager, query, scope)?,
        Expr::Exists { subquery, .. } => query_has_outer_ref(pager, subquery, scope)?,
        Expr::InSubquery { expr, subquery, .. } => {
            expr_has_outer_ref(pager, expr, scope, outer_len)?
                || query_has_outer_ref(pager, subquery, scope)?
        }
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            expr_has_outer_ref(pager, expr, scope, outer_len)?
                || match function_args {
                    Some(args) => {
                        let mut found = false;
                        for arg in args {
                            found = found || expr_has_outer_ref(pager, arg, scope, outer_len)?;
                        }
                        found
                    }
                    None => false,
                }
        }
        Expr::Row(items) => {
            let mut found = false;
            for item in items {
                found = found || expr_has_outer_ref(pager, item, scope, outer_len)?;
            }
            found
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            let mut found = match base {
                Some(base) => expr_has_outer_ref(pager, base, scope, outer_len)?,
                None => false,
            };
            for (when, then) in whens {
                found = found
                    || expr_has_outer_ref(pager, when, scope, outer_len)?
                    || expr_has_outer_ref(pager, then, scope, outer_len)?;
            }
            if let Some(else_expr) = else_expr {
                found = found || expr_has_outer_ref(pager, else_expr, scope, outer_len)?;
            }
            found
        }
        Expr::Raise { message, .. } => match message {
            Some(message) => expr_has_outer_ref(pager, message, scope, outer_len)?,
            None => false,
        },
        Expr::Filter { function, filter } => {
            expr_has_outer_ref(pager, function, scope, outer_len)?
                || expr_has_outer_ref(pager, filter, scope, outer_len)?
        }
        Expr::Window {
            function,
            filter,
            window,
        } => {
            let mut found = expr_has_outer_ref(pager, function, scope, outer_len)?;
            if let Some(filter) = filter {
                found = found || expr_has_outer_ref(pager, filter, scope, outer_len)?;
            }
            for expr in &window.partition_by {
                found = found || expr_has_outer_ref(pager, expr, scope, outer_len)?;
            }
            for term in &window.order_by {
                found = found || expr_has_outer_ref(pager, &term.expr, scope, outer_len)?;
            }
            found
        }
    })
}

/// Whether a column reference resolves in `scope`.
fn column_resolves(scope: &[ScopeRelation], table: Option<&str>, name: &str) -> bool {
    for relation in scope.iter().rev() {
        match table {
            Some(qualifier) => {
                if relation.name.eq_ignore_ascii_case(qualifier) {
                    return true;
                }
            }
            None => match &relation.columns {
                Some(columns) => {
                    if columns
                        .iter()
                        .any(|column| column.eq_ignore_ascii_case(name))
                    {
                        return true;
                    }
                }
                // Unknown columns could hide the name, so the answer would be
                // a guess: report a possible outer reference instead.
                None => return false,
            },
        }
    }
    table.is_none() && eval::is_rowid_name(name) && !scope.is_empty()
}

fn collect_from_relations(
    pager: &mut Pager,
    table: &TableRef,
    scope: &[ScopeRelation],
    out: &mut Vec<ScopeRelation>,
) -> Result<()> {
    if let TableSource::Join(tables) = &table.source {
        for table in tables {
            collect_from_relations(pager, table, scope, out)?;
        }
        return Ok(());
    }
    let name = table
        .alias
        .clone()
        .or_else(|| table.table_name().map(str::to_owned))
        .unwrap_or_default();
    let columns = table_ref_columns(pager, table, scope)?;
    out.push(ScopeRelation { name, columns });
    Ok(())
}

fn table_ref_columns(
    pager: &mut Pager,
    table: &TableRef,
    scope: &[ScopeRelation],
) -> Result<Option<Vec<String>>> {
    let mut columns = match &table.source {
        TableSource::Table(name) => table_scope_columns(pager, table.schema.as_deref(), name)?,
        TableSource::Subquery(query) => query_output_columns(pager, query)?,
        TableSource::RecursiveCte(cte) => {
            if cte.columns.is_empty() {
                query_output_columns(pager, &cte.initial)?
            } else {
                Some(cte.columns.clone())
            }
        }
        TableSource::CteRef(name) => scope
            .iter()
            .rev()
            .find(|relation| relation.name.eq_ignore_ascii_case(name))
            .and_then(|relation| relation.columns.clone()),
        TableSource::Function { .. }
        | TableSource::TableValuedFunction { .. }
        | TableSource::Join(_) => None,
    };
    if let Some(columns) = &mut columns {
        for (index, alias) in table.column_aliases.iter().enumerate() {
            if index < columns.len() {
                columns[index].clone_from(alias);
            } else {
                columns.push(alias.clone());
            }
        }
    }
    Ok(columns)
}

/// The column names of a named table, looked up in its database.
fn table_scope_columns(
    pager: &mut Pager,
    schema: Option<&str>,
    name: &str,
) -> Result<Option<Vec<String>>> {
    if name.eq_ignore_ascii_case("sqlite_schema") || name.eq_ignore_ascii_case("sqlite_master") {
        return Ok(Some(
            ["type", "name", "tbl_name", "rootpage", "sql"]
                .map(str::to_owned)
                .to_vec(),
        ));
    }
    let Ok(target) = resolve_table_database(pager, schema, name) else {
        return Ok(None);
    };
    with_database(pager, target, |sub| {
        Ok(sub.table_def(name)?.map(|def| {
            def.columns
                .iter()
                .map(|column| column.name.clone())
                .collect()
        }))
    })
}

/// Output column names of a query, when they can be known statically.
fn query_output_columns(pager: &mut Pager, query: &Query) -> Result<Option<Vec<String>>> {
    match query {
        Query::Select(select) => select_output_columns(pager, select),
        Query::Compound(compound) => match compound.parts.first() {
            Some(first) => select_output_columns(pager, first),
            None => Ok(Some(Vec::new())),
        },
    }
}

fn select_output_columns(pager: &mut Pager, select: &Select) -> Result<Option<Vec<String>>> {
    if let Some(rows) = &select.values {
        let width = rows.first().map_or(0, Vec::len);
        return Ok(Some(
            (1..=width).map(|index| format!("column{index}")).collect(),
        ));
    }
    let mut from_relations = Vec::new();
    for table in &select.from {
        collect_from_relations(pager, table, &[], &mut from_relations)?;
    }
    let mut columns = Vec::new();
    for item in &select.items {
        match item {
            SelectItem::Expr { expr, alias } => {
                columns.push(alias.clone().unwrap_or_else(|| output_name(expr)));
            }
            SelectItem::Wildcard(qualifier) => {
                for relation in &from_relations {
                    if qualifier
                        .as_deref()
                        .is_some_and(|qualifier| !relation.name.eq_ignore_ascii_case(qualifier))
                    {
                        continue;
                    }
                    match &relation.columns {
                        Some(relation_columns) => columns.extend(relation_columns.iter().cloned()),
                        None => return Ok(None),
                    }
                }
            }
        }
    }
    Ok(Some(columns))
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
