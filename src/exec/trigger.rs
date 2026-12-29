//! Row trigger programs: OLD/NEW substitution, `WHEN`, `RAISE` and recursion.

use crate::{
    error::{Error, Result},
    sql::{
        ast::{
            Compound, CreateTrigger, Expr, InsertSource, Literal, OrderTerm, Query, RaiseAction,
            Select, SelectItem, Statement, TableRef, TableSource, TriggerEvent, TriggerTiming,
            UpsertAction, WindowSpec,
        },
        parser,
    },
    storage::{
        pager::Pager,
        record::{Collation, Value},
        schema,
    },
};

use super::{
    eval::{self, RowContext},
    executor,
};

/// SQLite's maximum nesting of trigger programs is 1000, but every nested
/// program adds executor frames on the native stack. Debug builds overflow the
/// default 2 MiB test-thread stack well before 1000, so cap nesting lower: the
/// limit must report "triggers nested too deep" rather than crash.
const MAX_DEPTH: usize = 32;

/// One row image visible to a trigger as OLD or NEW.
pub(super) struct RowImage {
    pub columns: Vec<String>,
    pub values: Vec<Value>,
    pub rowid: Option<i64>,
    /// Declared collations, parallel to `columns`.
    pub collations: Vec<Collation>,
    /// Position of the `INTEGER PRIMARY KEY` alias, which has `INTEGER`
    /// affinity even though its record field is stored as NULL.
    pub alias_index: Option<usize>,
}

impl RowImage {
    /// An image carrying each column's declared collation.
    pub(super) fn collated(
        columns: Vec<String>,
        values: Vec<Value>,
        rowid: Option<i64>,
        collations: Vec<Collation>,
    ) -> Self {
        Self {
            columns,
            values,
            rowid,
            collations,
            alias_index: None,
        }
    }

    /// Marks the `INTEGER PRIMARY KEY` alias column.
    pub(super) fn with_alias_index(mut self, alias_index: Option<usize>) -> Self {
        self.alias_index = alias_index;
        self
    }
}

/// One name visible while substituting OLD/NEW.
#[derive(Clone)]
struct ScopeName {
    name: String,
    /// Output columns of the relation, when they can be determined.
    columns: Option<Vec<String>>,
    /// Whether this is a FROM relation, which can shadow OLD/NEW. CTE
    /// definitions are visible to nested queries but never shadow by
    /// themselves: only a CTE used in FROM does.
    shadows: bool,
}

impl ScopeName {
    fn relation(name: String, columns: Option<Vec<String>>) -> Self {
        Self {
            name,
            columns,
            shadows: true,
        }
    }

    fn cte(name: String, columns: Vec<String>) -> Self {
        Self {
            name,
            columns: Some(columns),
            shadows: false,
        }
    }

    fn has_column(&self, column: &str) -> bool {
        match &self.columns {
            Some(columns) => columns
                .iter()
                .any(|candidate| candidate.eq_ignore_ascii_case(column)),
            // Unknown columns keep the old conservative shadowing.
            None => true,
        }
    }
}

/// The scope nested queries see: FROM relations of an enclosing query do not
/// shadow OLD/NEW inside a subquery, but CTE definitions stay visible.
fn inner_scope(scope: &[ScopeName]) -> Vec<ScopeName> {
    scope
        .iter()
        .filter(|entry| !entry.shadows)
        .cloned()
        .collect()
}

/// The FROM name of a table reference: alias, else table name.
fn relation_name(table: &TableRef) -> Option<String> {
    table
        .alias
        .clone()
        .or_else(|| table.table_name().map(str::to_owned))
}

/// Columns a FROM relation exposes, when they can be determined.
fn relation_columns(
    pager: &mut Pager,
    table: &TableRef,
    scope: &[ScopeName],
) -> Result<Option<Vec<String>>> {
    if !table.column_aliases.is_empty() {
        return Ok(Some(table.column_aliases.clone()));
    }
    match &table.source {
        TableSource::Table(name) => {
            if let Some(cte) = scope
                .iter()
                .rev()
                .find(|entry| !entry.shadows && entry.name.eq_ignore_ascii_case(name))
            {
                return Ok(cte.columns.clone());
            }
            if let Some(def) = pager.table_def(name)? {
                return Ok(Some(def.columns.iter().map(|c| c.name.clone()).collect()));
            }
            let entries = schema::load(pager)?;
            if entries
                .iter()
                .any(|entry| entry.kind == "view" && entry.name.eq_ignore_ascii_case(name))
            {
                return Ok(Some(executor::view_column_meta(pager, name)?.0));
            }
            Ok(None)
        }
        TableSource::Subquery(query) => Ok(Some(query_output_names(pager, query, scope)?)),
        TableSource::RecursiveCte(cte) => {
            if cte.columns.is_empty() {
                Ok(Some(query_output_names(pager, &cte.initial, scope)?))
            } else {
                Ok(Some(cte.columns.clone()))
            }
        }
        TableSource::CteRef(name) => Ok(scope
            .iter()
            .rev()
            .find(|entry| !entry.shadows && entry.name.eq_ignore_ascii_case(name))
            .and_then(|entry| entry.columns.clone())),
        TableSource::Function { .. }
        | TableSource::TableValuedFunction { .. }
        | TableSource::Join(_) => Ok(None),
    }
}

/// A select's scope: inherited names, its CTEs, then its FROM relations.
fn select_local_scope(
    pager: &mut Pager,
    select: &Select,
    scope: &[ScopeName],
) -> Result<Vec<ScopeName>> {
    let mut local = scope.to_vec();
    if let Some(with) = &select.with {
        for cte in &with.ctes {
            let columns = if cte.columns.is_empty() {
                query_output_names(pager, &cte.body, &local)?
            } else {
                cte.columns.clone()
            };
            local.push(ScopeName::cte(cte.name.clone(), columns));
        }
    }
    for table in &select.from {
        let columns = relation_columns(pager, table, &local)?;
        if let Some(name) = relation_name(table) {
            local.push(ScopeName::relation(name, columns));
        }
    }
    Ok(local)
}

/// Output column names of a query, used when a relation is a subquery or CTE.
fn query_output_names(
    pager: &mut Pager,
    query: &Query,
    scope: &[ScopeName],
) -> Result<Vec<String>> {
    match query {
        Query::Select(select) => {
            let local = select_local_scope(pager, select, &inner_scope(scope))?;
            let mut out = Vec::new();
            for item in &select.items {
                match item {
                    SelectItem::Wildcard(_) => {
                        for table in &select.from {
                            let Some(name) = relation_name(table) else {
                                continue;
                            };
                            if let Some(entry) = local.iter().rev().find(|entry| {
                                entry.shadows && entry.name.eq_ignore_ascii_case(&name)
                            }) {
                                out.extend(entry.columns.clone().unwrap_or_default());
                            }
                        }
                    }
                    SelectItem::Expr { expr, alias } => {
                        out.push(alias.clone().unwrap_or_else(|| executor::output_name(expr)));
                    }
                }
            }
            Ok(out)
        }
        Query::Compound(compound) => match compound.parts.first() {
            Some(first) => query_output_names(pager, &Query::Select(first.clone()), scope),
            None => Ok(Vec::new()),
        },
    }
}

/// Columns of a named table or view, when it exists.
fn table_columns_by_name(pager: &mut Pager, name: &str) -> Result<Option<Vec<String>>> {
    if let Some(def) = pager.table_def(name)? {
        return Ok(Some(def.columns.iter().map(|c| c.name.clone()).collect()));
    }
    let entries = schema::load(pager)?;
    if entries
        .iter()
        .any(|entry| entry.kind == "view" && entry.name.eq_ignore_ascii_case(name))
    {
        return Ok(Some(executor::view_column_meta(pager, name)?.0));
    }
    Ok(None)
}

/// The row change that is firing triggers.
pub(super) enum Event<'a> {
    Insert,
    Delete,
    Update(&'a [String]),
}

/// What happened while running one phase of triggers.
pub(super) enum Outcome {
    Continue,
    Ignore,
}

/// Ensures sqlite_sequence counters exist for AUTOINCREMENT tables that
/// matching triggers for `event` on `table` may insert into, even when the
/// DML processes no rows.
pub(super) fn ensure_autoinc_counters(
    pager: &mut Pager,
    table: &str,
    event: &Event<'_>,
) -> Result<()> {
    fn is_autoinc_table(pager: &mut Pager, name: &str) -> Result<bool> {
        let entries = schema::load(pager)?;
        let Some(entry) = entries
            .iter()
            .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(name))
            .cloned()
        else {
            if let Some(entries) = pager.temp_schema_entries()? {
                if let Some(entry) = entries
                    .iter()
                    .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(name))
                {
                    let Some(sql) = entry.sql.as_deref() else {
                        return Ok(false);
                    };
                    let Statement::CreateTable(def) = parser::parse_statement(sql)? else {
                        return Ok(false);
                    };
                    return Ok(def.def.autoincrement);
                }
            }
            return Ok(false);
        };
        let Some(sql) = entry.sql.as_deref() else {
            return Ok(false);
        };
        let Statement::CreateTable(def) = parser::parse_statement(sql)? else {
            return Ok(false);
        };
        Ok(def.def.autoincrement)
    }

    fn ensure_for_stmt(
        pager: &mut Pager,
        stmt: &Statement,
        seen: &mut std::collections::HashSet<String>,
    ) -> Result<()> {
        match stmt {
            Statement::Insert(insert) => {
                let name = insert.table.clone();
                if is_autoinc_table(pager, &name)? {
                    super::sequence::begin(pager, &name)?;
                }
                let key = format!("insert:{}", name.to_ascii_lowercase());
                if seen.insert(key) {
                    let inner_event = Event::Insert;
                    for trigger in load_triggers(pager, &name)? {
                        if !event_matches(&trigger.event, &inner_event) {
                            continue;
                        }
                        for body_stmt in &trigger.body {
                            ensure_for_stmt(pager, body_stmt, seen)?;
                        }
                    }
                }
            }
            Statement::Update(update) => {
                let name = update.table.clone();
                let key = format!("update:{}", name.to_ascii_lowercase());
                if seen.insert(key) {
                    let assigned: Vec<String> = update
                        .assignments
                        .iter()
                        .flat_map(|a| a.columns.iter().cloned())
                        .collect();
                    let inner_event = Event::Update(&assigned);
                    for trigger in load_triggers(pager, &name)? {
                        let dominated = match &trigger.event {
                            TriggerEvent::Update(cols) => {
                                cols.is_empty() || event_matches(&trigger.event, &inner_event)
                            }
                            _ => false,
                        };
                        if !dominated {
                            continue;
                        }
                        for body_stmt in &trigger.body {
                            ensure_for_stmt(pager, body_stmt, seen)?;
                        }
                    }
                }
            }
            Statement::Delete(delete) => {
                let name = delete.table.clone();
                let key = format!("delete:{}", name.to_ascii_lowercase());
                if seen.insert(key) {
                    let inner_event = Event::Delete;
                    for trigger in load_triggers(pager, &name)? {
                        if !event_matches(&trigger.event, &inner_event) {
                            continue;
                        }
                        for body_stmt in &trigger.body {
                            ensure_for_stmt(pager, body_stmt, seen)?;
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    let mut seen = std::collections::HashSet::new();
    for trigger in load_triggers(pager, table)? {
        if !event_matches(&trigger.event, event) {
            continue;
        }
        for body_stmt in &trigger.body {
            ensure_for_stmt(pager, body_stmt, &mut seen)?;
        }
    }
    Ok(())
}

fn load_triggers(pager: &mut Pager, table: &str) -> Result<Vec<CreateTrigger>> {
    let entries = schema::load(pager)?;
    let temp_entries = pager.temp_schema_entries()?;
    // When this pager is itself the connection's TEMP database, the triggers
    // in its schema are TEMP triggers and still carry their real target.
    let current_is_temp = pager.logical_name().eq_ignore_ascii_case("temp");
    let mut triggers = Vec::new();
    for entry in entries
        .iter()
        .filter(|entry| entry.kind == "trigger" && entry.table_name.eq_ignore_ascii_case(table))
    {
        if current_is_temp
            && pager
                .trigger_target(&entry.name)
                .is_some_and(|target| !target.eq_ignore_ascii_case("temp"))
        {
            continue;
        }
        let sql = entry
            .sql
            .as_deref()
            .ok_or(Error::InvalidDatabase("trigger without SQL"))?;
        let mut trigger = parser::parse_trigger_def(sql)?;
        trigger.temp = current_is_temp;
        triggers.push(trigger);
    }
    if let Some(temp_entries) = &temp_entries {
        let logical = pager.logical_name().to_owned();
        for entry in temp_entries
            .iter()
            .filter(|entry| entry.kind == "trigger" && entry.table_name.eq_ignore_ascii_case(table))
        {
            // A TEMP trigger only fires for the database it was attached to.
            if pager
                .temp_trigger_target(&entry.name)
                .is_some_and(|target| !target.eq_ignore_ascii_case(&logical))
            {
                continue;
            }
            let sql = entry
                .sql
                .as_deref()
                .ok_or(Error::InvalidDatabase("trigger without SQL"))?;
            let mut trigger = parser::parse_trigger_def(sql)?;
            trigger.temp = true;
            triggers.push(trigger);
        }
    }
    Ok(triggers)
}

fn event_matches(trigger: &TriggerEvent, event: &Event<'_>) -> bool {
    match (trigger, event) {
        (TriggerEvent::Insert, Event::Insert) | (TriggerEvent::Delete, Event::Delete) => true,
        (TriggerEvent::Update(columns), Event::Update(assigned)) => {
            columns.is_empty()
                || columns.iter().any(|column| {
                    assigned
                        .iter()
                        .any(|name| name.eq_ignore_ascii_case(column))
                })
        }
        _ => false,
    }
}

/// Whether any trigger fires for this table, timing and event.
pub(super) fn has(
    pager: &mut Pager,
    table: &str,
    timing: TriggerTiming,
    event: &Event<'_>,
) -> Result<bool> {
    Ok(load_triggers(pager, table)?
        .iter()
        .any(|trigger| trigger.timing == timing && event_matches(&trigger.event, event)))
}

/// Runs every matching trigger for one phase, newest first.
pub(super) fn fire(
    pager: &mut Pager,
    table: &str,
    timing: TriggerTiming,
    event: &Event<'_>,
    old: Option<&RowImage>,
    new: Option<&RowImage>,
) -> Result<Outcome> {
    let triggers = load_triggers(pager, table)?;
    for trigger in triggers.iter().rev() {
        if trigger.timing != timing || !event_matches(&trigger.event, event) {
            continue;
        }
        // With recursion off, a trigger already running does not fire again.
        if !pager.recursive_triggers() && pager.trigger_active(&trigger.name) {
            continue;
        }
        if pager.trigger_depth() >= MAX_DEPTH {
            return Err(Error::Message("triggers nested too deep".to_owned()));
        }

        if let Some(when) = &trigger.when {
            let mut when = substitute_expr(pager, when, old, new, &[])?;
            rewrite_expr_for_trigger(pager, &mut when, trigger.temp)?;
            let context = RowContext::new(&[]);
            // Resolving a subquery can itself raise, so both steps share
            // the IGNORE handling.
            let evaluated = executor::resolve_subqueries(&when, pager)
                .and_then(|when| eval::eval(&when, &context));
            match evaluated {
                Ok(value) => {
                    if !eval::is_truthy(&value) {
                        continue;
                    }
                }
                Err(Error::Raise {
                    action: RaiseAction::Ignore,
                    ..
                }) => return Ok(Outcome::Ignore),
                Err(err) => return Err(err),
            }
        }

        pager.push_trigger(trigger.name.clone());
        let result = run_body(pager, &trigger.body, old, new, trigger.temp);
        pager.pop_trigger();
        match result {
            Ok(()) => {}
            Err(Error::Raise {
                action: RaiseAction::Ignore,
                ..
            }) => return Ok(Outcome::Ignore),
            Err(err) => return Err(err),
        }
    }
    Ok(Outcome::Continue)
}

fn run_body(
    pager: &mut Pager,
    body: &[Statement],
    old: Option<&RowImage>,
    new: Option<&RowImage>,
    is_temp: bool,
) -> Result<()> {
    for statement in body {
        // The parser already refuses RETURNING in a trigger body; keep the
        // executor honest too for programs built some other way.
        if has_returning(statement) {
            return Err(Error::Message(
                "cannot use RETURNING in a trigger".to_owned(),
            ));
        }
        let mut statement = substitute_statement(pager, statement, old, new, &[])?;
        rewrite_statement_for_trigger(pager, &mut statement, is_temp)?;
        executor::execute_statement(pager, &statement)?;
    }
    Ok(())
}

/// Whether `schema` holds a table or view named `name`.
fn schema_has_table(pager: &mut Pager, schema: &str, name: &str) -> Result<bool> {
    if schema.eq_ignore_ascii_case("main") {
        return executor::schema_has_object(pager, name);
    }
    if schema.eq_ignore_ascii_case("temp") {
        return executor::temp_has_object(pager, name);
    }
    if let Some(index) = pager.attached_index(schema)
        && let Some(sub) = pager.attached_mut(index)
    {
        return executor::schema_has_object(sub, name);
    }
    Ok(false)
}

/// The current pager schema name an unqualified table reference resolves to in
/// the connection's logical search order (TEMP, MAIN, attached in order).
fn resolve_unqualified_schema(pager: &mut Pager, name: &str) -> Result<Option<String>> {
    let order = pager.connection_logical_order();
    for logical in order {
        let schema = if logical.eq_ignore_ascii_case("temp") {
            if pager.temp_schema_entries()?.is_some() {
                Some("temp".to_owned())
            } else {
                None
            }
        } else {
            pager.schema_for_logical_name(&logical)
        };
        let Some(schema) = schema else {
            continue;
        };
        if schema_has_table(pager, &schema, name)? {
            return Ok(Some(schema));
        }
    }
    Ok(None)
}

/// Resolves a table reference for a trigger body.
///
/// Non-TEMP triggers are bound to the trigger's own database, which is the
/// current pager's MAIN. TEMP triggers resolve unqualified names against the
/// whole connection in SQLite's search order.
fn rewrite_trigger_table_ref(pager: &mut Pager, table: &mut TableRef, is_temp: bool) -> Result<()> {
    let TableSource::Table(name) = &table.source else {
        return Ok(());
    };
    let name = name.clone();
    let chosen = match table.schema.as_deref() {
        Some(schema) => pager
            .schema_for_logical_name(schema)
            .or_else(|| Some(schema.to_owned())),
        None if is_temp => resolve_unqualified_schema(pager, &name)?,
        None => {
            if !schema_has_table(pager, "main", &name)? {
                return Err(Error::TableNotFound(format!(
                    "{}.{}",
                    pager.logical_name(),
                    name
                )));
            }
            Some("main".to_owned())
        }
    };
    if let Some(chosen) = chosen {
        table.schema = Some(chosen);
    }
    Ok(())
}

fn rewrite_expr_for_trigger(pager: &mut Pager, expr: &mut Expr, is_temp: bool) -> Result<()> {
    let mut failure: Option<Error> = None;
    executor::rewrite_expr_tables(expr, &mut |table| {
        if failure.is_some() {
            return;
        }
        if let Err(err) = rewrite_trigger_table_ref(pager, table, is_temp) {
            failure = Some(err);
        }
    });
    match failure {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

fn rewrite_query_for_trigger(pager: &mut Pager, query: &mut Query, is_temp: bool) -> Result<()> {
    let mut failure: Option<Error> = None;
    executor::rewrite_query_tables(query, &mut |table| {
        if failure.is_some() {
            return;
        }
        if let Err(err) = rewrite_trigger_table_ref(pager, table, is_temp) {
            failure = Some(err);
        }
    });
    match failure {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// Rewrites a trigger body statement so its database names and unqualified
/// tables resolve the way the trigger's own database expects.
#[allow(clippy::too_many_lines)]
fn rewrite_statement_for_trigger(
    pager: &mut Pager,
    statement: &mut Statement,
    is_temp: bool,
) -> Result<()> {
    let primary_schema = |pager: &mut Pager, table: &str| -> Result<Option<String>> {
        if is_temp {
            resolve_unqualified_schema(pager, table)
        } else {
            if !schema_has_table(pager, "main", table)? {
                return Err(Error::TableNotFound(format!(
                    "{}.{}",
                    pager.logical_name(),
                    table
                )));
            }
            Ok(Some("main".to_owned()))
        }
    };
    match statement {
        Statement::Insert(insert) => {
            executor::resolve_insert_ctes(insert)?;
            insert.schema = match insert.schema.as_deref() {
                Some(schema) => pager
                    .schema_for_logical_name(schema)
                    .or_else(|| Some(schema.to_owned())),
                None => primary_schema(pager, &insert.table)?,
            };
            match &mut insert.source {
                InsertSource::Select(query) => rewrite_query_for_trigger(pager, query, is_temp)?,
                InsertSource::Values(rows) => {
                    for row in rows {
                        for expr in row {
                            rewrite_expr_for_trigger(pager, expr, is_temp)?;
                        }
                    }
                }
                InsertSource::DefaultValues => {}
            }
            for upsert in &mut insert.upserts {
                if let Some(filter) = upsert
                    .target
                    .as_mut()
                    .and_then(|target| target.filter.as_mut())
                {
                    rewrite_expr_for_trigger(pager, filter, is_temp)?;
                }
                match &mut upsert.action {
                    UpsertAction::DoNothing => {}
                    UpsertAction::DoUpdate {
                        assignments,
                        filter,
                    } => {
                        for (_, expr) in assignments {
                            rewrite_expr_for_trigger(pager, expr, is_temp)?;
                        }
                        if let Some(filter) = filter {
                            rewrite_expr_for_trigger(pager, filter, is_temp)?;
                        }
                    }
                }
            }
            for item in &mut insert.returning {
                if let SelectItem::Expr { expr, .. } = item {
                    rewrite_expr_for_trigger(pager, expr, is_temp)?;
                }
            }
        }
        Statement::Update(update) => {
            executor::resolve_update_ctes(update)?;
            update.schema = match update.schema.as_deref() {
                Some(schema) => pager
                    .schema_for_logical_name(schema)
                    .or_else(|| Some(schema.to_owned())),
                None => primary_schema(pager, &update.table)?,
            };
            for assignment in &mut update.assignments {
                rewrite_expr_for_trigger(pager, &mut assignment.value, is_temp)?;
            }
            if let Some(filter) = &mut update.filter {
                rewrite_expr_for_trigger(pager, filter, is_temp)?;
            }
            for table in &mut update.from {
                let mut query = Query::Select(Select {
                    with: None,
                    distinct: false,
                    items: Vec::new(),
                    from: vec![table.clone()],
                    filter: None,
                    group_by: Vec::new(),
                    having: None,
                    window_defs: Vec::new(),
                    order_by: Vec::new(),
                    limit: None,
                    offset: None,
                    values: None,
                });
                rewrite_query_for_trigger(pager, &mut query, is_temp)?;
                if let Query::Select(select) = query
                    && let Some(rewritten) = select.from.into_iter().next()
                {
                    *table = rewritten;
                }
            }
            for item in &mut update.returning {
                if let SelectItem::Expr { expr, .. } = item {
                    rewrite_expr_for_trigger(pager, expr, is_temp)?;
                }
            }
        }
        Statement::Delete(delete) => {
            executor::resolve_delete_ctes(delete)?;
            delete.schema = match delete.schema.as_deref() {
                Some(schema) => pager
                    .schema_for_logical_name(schema)
                    .or_else(|| Some(schema.to_owned())),
                None => primary_schema(pager, &delete.table)?,
            };
            if let Some(filter) = &mut delete.filter {
                rewrite_expr_for_trigger(pager, filter, is_temp)?;
            }
            for item in &mut delete.returning {
                if let SelectItem::Expr { expr, .. } = item {
                    rewrite_expr_for_trigger(pager, expr, is_temp)?;
                }
            }
        }
        Statement::Select(select) => {
            let mut query = Query::Select(select.clone());
            executor::resolve_query_ctes(&mut query)?;
            rewrite_query_for_trigger(pager, &mut query, is_temp)?;
            if let Query::Select(rewritten) = query {
                *select = rewritten;
            }
        }
        Statement::Compound(compound) => {
            let mut query = Query::Compound(compound.clone());
            executor::resolve_query_ctes(&mut query)?;
            rewrite_query_for_trigger(pager, &mut query, is_temp)?;
            if let Query::Compound(rewritten) = query {
                *compound = rewritten;
            }
        }
        _ => {}
    }
    Ok(())
}

fn has_returning(statement: &Statement) -> bool {
    match statement {
        Statement::Insert(insert) => !insert.returning.is_empty(),
        Statement::Update(update) => !update.returning.is_empty(),
        Statement::Delete(delete) => !delete.returning.is_empty(),
        _ => false,
    }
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

fn is_rowid_name(name: &str) -> bool {
    ["rowid", "_rowid_", "oid"]
        .iter()
        .any(|alias| name.eq_ignore_ascii_case(alias))
}

fn collation_name(collation: Collation) -> std::borrow::Cow<'static, str> {
    collation.name()
}

/// A substituted pseudo-column value, keeping its declared collation and
/// affinity.
fn pseudo_value(value: Value, collation: Collation, affinity: Option<&str>) -> Expr {
    let literal = value_to_literal(value);
    if collation == Collation::Binary && affinity.is_none() {
        Expr::Literal(literal)
    } else {
        Expr::TriggerValue {
            literal,
            collation: (collation != Collation::Binary)
                .then(|| collation_name(collation).into_owned()),
            affinity: affinity.map(str::to_owned),
        }
    }
}

/// Resolves a qualified `OLD.x` / `NEW.x` reference to a literal.
///
/// A relation of the same name in `scope` (a FROM alias, table or CTE)
/// shadows the pseudo-table, in which case the reference is left alone.
fn resolve_pseudo(
    qualifier: &str,
    name: &str,
    old: Option<&RowImage>,
    new: Option<&RowImage>,
    scope: &[ScopeName],
) -> Result<Expr> {
    // A FROM relation of the same name shadows the pseudo-table, but only
    // when it actually has the column; otherwise resolution falls through to
    // NEW/OLD, exactly like SQLite's column search.
    if scope.iter().any(|relation| {
        relation.shadows
            && relation.name.eq_ignore_ascii_case(qualifier)
            && relation.has_column(name)
    }) {
        return Ok(Expr::Column {
            table: Some(qualifier.to_owned()),
            name: name.to_owned(),
        });
    }
    let image = if qualifier.eq_ignore_ascii_case("old") {
        old
    } else {
        new
    };
    let Some(image) = image else {
        return Err(Error::NoSuchColumn(format!("{qualifier}.{name}")));
    };
    if let Some(index) = image
        .columns
        .iter()
        .position(|column| column.eq_ignore_ascii_case(name))
    {
        let value = image.values.get(index).cloned().unwrap_or(Value::Null);
        let collation = image.collations.get(index).copied().unwrap_or_default();
        // The INTEGER PRIMARY KEY alias keeps INTEGER affinity.
        let affinity = (image.alias_index == Some(index)).then_some("INTEGER");
        return Ok(pseudo_value(value, collation, affinity));
    }
    if is_rowid_name(name)
        && let Some(rowid) = image.rowid
    {
        return Ok(Expr::TriggerValue {
            literal: Literal::Integer(rowid),
            collation: None,
            affinity: Some("INTEGER".to_owned()),
        });
    }
    Err(Error::NoSuchColumn(format!("{qualifier}.{name}")))
}

#[allow(clippy::too_many_lines)]
fn substitute_expr(
    pager: &mut Pager,
    expr: &Expr,
    old: Option<&RowImage>,
    new: Option<&RowImage>,
    scope: &[ScopeName],
) -> Result<Expr> {
    Ok(match expr {
        Expr::Column {
            table: Some(qualifier),
            name,
        } if qualifier.eq_ignore_ascii_case("old") || qualifier.eq_ignore_ascii_case("new") => {
            resolve_pseudo(qualifier, name, old, new, scope)?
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
            expr: Box::new(substitute_expr(pager, expr, old, new, scope)?),
        },
        Expr::Binary { left, op, right } => Expr::Binary {
            left: Box::new(substitute_expr(pager, left, old, new, scope)?),
            op: *op,
            right: Box::new(substitute_expr(pager, right, old, new, scope)?),
        },
        Expr::Between {
            expr,
            low,
            high,
            not,
        } => Expr::Between {
            expr: Box::new(substitute_expr(pager, expr, old, new, scope)?),
            low: Box::new(substitute_expr(pager, low, old, new, scope)?),
            high: Box::new(substitute_expr(pager, high, old, new, scope)?),
            not: *not,
        },
        Expr::InList { expr, list, not } => Expr::InList {
            expr: Box::new(substitute_expr(pager, expr, old, new, scope)?),
            list: list
                .iter()
                .map(|item| substitute_expr(pager, item, old, new, scope))
                .collect::<Result<_>>()?,
            not: *not,
        },
        Expr::Function {
            name,
            args,
            distinct,
            order_by,
        } => Expr::Function {
            name: name.clone(),
            args: args
                .iter()
                .map(|arg| substitute_expr(pager, arg, old, new, scope))
                .collect::<Result<_>>()?,
            distinct: *distinct,
            order_by: order_by
                .iter()
                .map(|term| {
                    Ok(OrderTerm {
                        expr: substitute_expr(pager, &term.expr, old, new, scope)?,
                        ..term.clone()
                    })
                })
                .collect::<Result<_>>()?,
        },
        Expr::Like {
            expr,
            pattern,
            escape,
        } => Expr::Like {
            expr: Box::new(substitute_expr(pager, expr, old, new, scope)?),
            pattern: Box::new(substitute_expr(pager, pattern, old, new, scope)?),
            escape: escape
                .as_ref()
                .map(|escape| substitute_expr(pager, escape, old, new, scope).map(Box::new))
                .transpose()?,
        },
        Expr::Subquery(query) => {
            Expr::Subquery(Box::new(substitute_query(pager, query, old, new, scope)?))
        }
        Expr::Exists { subquery, not } => Expr::Exists {
            subquery: Box::new(substitute_query(pager, subquery, old, new, scope)?),
            not: *not,
        },
        Expr::InSubquery {
            expr,
            subquery,
            not,
        } => Expr::InSubquery {
            expr: Box::new(substitute_expr(pager, expr, old, new, scope)?),
            subquery: Box::new(substitute_query(pager, subquery, old, new, scope)?),
            not: *not,
        },
        Expr::Row(items) => Expr::Row(
            items
                .iter()
                .map(|item| substitute_expr(pager, item, old, new, scope))
                .collect::<Result<_>>()?,
        ),
        Expr::Parenthesized(expr) => {
            Expr::Parenthesized(Box::new(substitute_expr(pager, expr, old, new, scope)?))
        }
        Expr::Collate { expr, collation } => Expr::Collate {
            expr: Box::new(substitute_expr(pager, expr, old, new, scope)?),
            collation: collation.clone(),
        },
        Expr::Cast { expr, type_name } => Expr::Cast {
            expr: Box::new(substitute_expr(pager, expr, old, new, scope)?),
            type_name: type_name.clone(),
        },
        Expr::Case {
            base,
            whens,
            else_expr,
        } => Expr::Case {
            base: base
                .as_ref()
                .map(|base| substitute_expr(pager, base, old, new, scope).map(Box::new))
                .transpose()?,
            whens: whens
                .iter()
                .map(|(when, then)| {
                    Ok((
                        substitute_expr(pager, when, old, new, scope)?,
                        substitute_expr(pager, then, old, new, scope)?,
                    ))
                })
                .collect::<Result<_>>()?,
            else_expr: else_expr
                .as_ref()
                .map(|expr| substitute_expr(pager, expr, old, new, scope).map(Box::new))
                .transpose()?,
        },
        Expr::Raise { action, message } => Expr::Raise {
            action: *action,
            message: message
                .as_ref()
                .map(|message| substitute_expr(pager, message, old, new, scope).map(Box::new))
                .transpose()?,
        },
        Expr::Filter { function, filter } => Expr::Filter {
            function: Box::new(substitute_expr(pager, function, old, new, scope)?),
            filter: Box::new(substitute_expr(pager, filter, old, new, scope)?),
        },
        Expr::InTable {
            expr,
            table,
            function_args,
            not,
        } => Expr::InTable {
            expr: Box::new(substitute_expr(pager, expr, old, new, scope)?),
            table: table.clone(),
            function_args: function_args
                .as_ref()
                .map(|args| {
                    args.iter()
                        .map(|arg| substitute_expr(pager, arg, old, new, scope))
                        .collect::<Result<Vec<_>>>()
                })
                .transpose()?,
            not: *not,
        },
        Expr::Window {
            function,
            filter,
            window,
        } => Expr::Window {
            function: Box::new(substitute_expr(pager, function, old, new, scope)?),
            filter: filter
                .as_ref()
                .map(|filter| substitute_expr(pager, filter, old, new, scope).map(Box::new))
                .transpose()?,
            window: substitute_window(pager, window, old, new, scope)?,
        },
    })
}

/// Substitutes OLD/NEW in the parts of a window specification that SQLite
/// substitutes: the `PARTITION BY` and `ORDER BY` expressions.
///
/// Frame offsets are left as written because SQLite rejects OLD/NEW there
/// with "frame starting offset must be a non-negative integer".
fn substitute_window(
    pager: &mut Pager,
    window: &WindowSpec,
    old: Option<&RowImage>,
    new: Option<&RowImage>,
    scope: &[ScopeName],
) -> Result<WindowSpec> {
    let mut window = window.clone();
    for expr in &mut window.partition_by {
        *expr = substitute_expr(pager, expr, old, new, scope)?;
    }
    for term in &mut window.order_by {
        term.expr = substitute_expr(pager, &term.expr, old, new, scope)?;
    }
    Ok(window)
}

#[allow(clippy::too_many_lines)]
fn substitute_select(
    pager: &mut Pager,
    select: &Select,
    old: Option<&RowImage>,
    new: Option<&RowImage>,
    scope: &[ScopeName],
) -> Result<Select> {
    let mut select = select.clone();
    // CTE bodies are separate query scopes: enclosing FROM names do not
    // shadow OLD/NEW there, though inherited CTE definitions remain visible.
    if let Some(with) = &mut select.with {
        let body_scope = inner_scope(scope);
        for cte in &mut with.ctes {
            *cte.body = substitute_query(pager, &cte.body, old, new, &body_scope)?;
        }
    }
    let local = select_local_scope(pager, &select, &inner_scope(scope))?;
    for item in &mut select.items {
        if let SelectItem::Expr { expr, .. } = item {
            *expr = substitute_expr(pager, expr, old, new, &local)?;
        }
    }
    for table in &mut select.from {
        if let Some(on) = &mut table.on {
            *on = substitute_expr(pager, on, old, new, &local)?;
        }
        if let TableSource::Subquery(subquery) = &mut table.source {
            // A FROM subquery cannot see its siblings (no LATERAL), and
            // OLD/NEW shadowing starts over inside it.
            **subquery = substitute_query(pager, subquery, old, new, &inner_scope(&local))?;
        }
    }
    if let Some(filter) = &mut select.filter {
        *filter = substitute_expr(pager, filter, old, new, &local)?;
    }
    for group in &mut select.group_by {
        *group = substitute_expr(pager, group, old, new, &local)?;
    }
    if let Some(having) = &mut select.having {
        *having = substitute_expr(pager, having, old, new, &local)?;
    }
    for def in &mut select.window_defs {
        def.spec = substitute_window(pager, &def.spec, old, new, &local)?;
    }
    for term in &mut select.order_by {
        term.expr = substitute_expr(pager, &term.expr, old, new, &local)?;
    }
    if let Some(limit) = &mut select.limit {
        *limit = substitute_expr(pager, limit, old, new, &local)?;
    }
    if let Some(offset) = &mut select.offset {
        *offset = substitute_expr(pager, offset, old, new, &local)?;
    }
    Ok(select)
}

fn substitute_query(
    pager: &mut Pager,
    query: &Query,
    old: Option<&RowImage>,
    new: Option<&RowImage>,
    scope: &[ScopeName],
) -> Result<Query> {
    Ok(match query {
        Query::Select(select) => Query::Select(substitute_select(pager, select, old, new, scope)?),
        Query::Compound(compound) => {
            Query::Compound(substitute_compound(pager, compound, old, new, scope)?)
        }
    })
}

fn substitute_compound(
    pager: &mut Pager,
    compound: &Compound,
    old: Option<&RowImage>,
    new: Option<&RowImage>,
    scope: &[ScopeName],
) -> Result<Compound> {
    let mut compound = compound.clone();
    // See substitute_select: CTE bodies start a new query scope.
    let mut part_scope = inner_scope(scope);
    if let Some(with) = &mut compound.with {
        for cte in &mut with.ctes {
            *cte.body = substitute_query(pager, &cte.body, old, new, &part_scope)?;
            let columns = if cte.columns.is_empty() {
                query_output_names(pager, &cte.body, &part_scope)?
            } else {
                cte.columns.clone()
            };
            part_scope.push(ScopeName::cte(cte.name.clone(), columns));
        }
    }
    compound.parts = compound
        .parts
        .iter()
        .map(|part| substitute_select(pager, part, old, new, &part_scope))
        .collect::<Result<_>>()?;
    for term in &mut compound.order_by {
        term.expr = substitute_expr(pager, &term.expr, old, new, &part_scope)?;
    }
    if let Some(limit) = &mut compound.limit {
        *limit = substitute_expr(pager, limit, old, new, &part_scope)?;
    }
    if let Some(offset) = &mut compound.offset {
        *offset = substitute_expr(pager, offset, old, new, &part_scope)?;
    }
    Ok(compound)
}

fn substitute_statement(
    pager: &mut Pager,
    statement: &Statement,
    old: Option<&RowImage>,
    new: Option<&RowImage>,
    scope: &[ScopeName],
) -> Result<Statement> {
    Ok(match statement {
        Statement::Select(select) => {
            Statement::Select(substitute_select(pager, select, old, new, scope)?)
        }
        Statement::Compound(compound) => {
            Statement::Compound(substitute_compound(pager, compound, old, new, scope)?)
        }
        Statement::Insert(insert) => {
            let mut insert = insert.clone();
            match &mut insert.source {
                crate::sql::ast::InsertSource::Values(rows) => {
                    for row in rows {
                        for expr in row {
                            *expr = substitute_expr(pager, expr, old, new, scope)?;
                        }
                    }
                }
                crate::sql::ast::InsertSource::Select(query) => {
                    **query = substitute_query(pager, query, old, new, scope)?;
                }
                crate::sql::ast::InsertSource::DefaultValues => {}
            }
            let mut local = scope.to_vec();
            local.push(ScopeName::relation(
                insert.table.clone(),
                table_columns_by_name(pager, &insert.table)?,
            ));
            for upsert in &mut insert.upserts {
                if let Some(filter) = upsert
                    .target
                    .as_mut()
                    .and_then(|target| target.filter.as_mut())
                {
                    *filter = substitute_expr(pager, filter, old, new, &local)?;
                }
                if let UpsertAction::DoUpdate {
                    assignments,
                    filter,
                } = &mut upsert.action
                {
                    for (_, expr) in assignments {
                        *expr = substitute_expr(pager, expr, old, new, &local)?;
                    }
                    if let Some(filter) = filter {
                        *filter = substitute_expr(pager, filter, old, new, &local)?;
                    }
                }
            }
            Statement::Insert(insert)
        }
        Statement::Update(update) => {
            let mut update = update.clone();
            let mut local = scope.to_vec();
            local.push(ScopeName::relation(
                update.table.clone(),
                table_columns_by_name(pager, &update.table)?,
            ));
            // FROM relations are in scope for shadowing and may contain NEW/OLD.
            for table in &update.from {
                let columns = relation_columns(pager, table, &local)?;
                if let Some(name) = relation_name(table) {
                    local.push(ScopeName::relation(name, columns));
                }
            }
            for assignment in &mut update.assignments {
                assignment.value = substitute_expr(pager, &assignment.value, old, new, &local)?;
            }
            if let Some(filter) = &mut update.filter {
                *filter = substitute_expr(pager, filter, old, new, &local)?;
            }
            for table in &mut update.from {
                if let Some(on) = &mut table.on {
                    *on = substitute_expr(pager, on, old, new, &local)?;
                }
                if let TableSource::Subquery(subquery) = &mut table.source {
                    // A FROM subquery cannot see its siblings, and OLD/NEW
                    // shadowing starts over inside it.
                    **subquery =
                        substitute_query(pager, subquery, old, new, &inner_scope(&local))?;
                }
            }
            Statement::Update(update)
        }
        Statement::Delete(delete) => {
            let mut delete = delete.clone();
            let mut local = scope.to_vec();
            local.push(ScopeName::relation(
                delete.table.clone(),
                table_columns_by_name(pager, &delete.table)?,
            ));
            if let Some(filter) = &mut delete.filter {
                *filter = substitute_expr(pager, filter, old, new, &local)?;
            }
            Statement::Delete(delete)
        }
        other => other.clone(),
    })
}
