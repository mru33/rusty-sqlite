//! Row trigger programs: OLD/NEW substitution, `WHEN`, `RAISE` and recursion.

use crate::{
    error::{Error, Result},
    sql::{
        ast::{
            Compound, CreateTrigger, Expr, Literal, RaiseAction, Select, SelectItem, Statement,
            TableSource, TriggerEvent, TriggerTiming,
        },
        parser,
    },
    storage::{pager::Pager, record::Value, schema},
};

use super::{
    eval::{self, RowContext},
    executor,
};

/// SQLite's maximum nesting of trigger programs.
const MAX_DEPTH: usize = 1000;

/// One row image visible to a trigger as OLD or NEW.
pub(super) struct RowImage {
    pub columns: Vec<String>,
    pub values: Vec<Value>,
    pub rowid: Option<i64>,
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

fn load_triggers(pager: &mut Pager, table: &str) -> Result<Vec<CreateTrigger>> {
    let entries = schema::load(pager)?;
    entries
        .iter()
        .filter(|entry| entry.kind == "trigger" && entry.table_name.eq_ignore_ascii_case(table))
        .map(|entry| {
            let sql = entry
                .sql
                .as_deref()
                .ok_or(Error::InvalidDatabase("trigger without SQL"))?;
            parser::parse_trigger_def(sql)
        })
        .collect()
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
            let when = substitute_expr(when, old, new)?;
            let when = executor::resolve_subqueries(&when, pager)?;
            let context = RowContext { tables: &[] };
            if !eval::is_truthy(&eval::eval(&when, &context)?) {
                continue;
            }
        }

        pager.push_trigger(trigger.name.clone());
        let result = run_body(pager, &trigger.body, old, new);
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
) -> Result<()> {
    for statement in body {
        let statement = substitute_statement(statement, old, new)?;
        executor::execute_statement(pager, &statement)?;
    }
    Ok(())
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

/// Resolves a qualified `OLD.x` / `NEW.x` reference to a literal.
fn resolve_pseudo(
    qualifier: &str,
    name: &str,
    old: Option<&RowImage>,
    new: Option<&RowImage>,
) -> Result<Expr> {
    let (side, image) = if qualifier.eq_ignore_ascii_case("old") {
        ("OLD", old)
    } else {
        ("NEW", new)
    };
    let Some(image) = image else {
        return Err(Error::NoSuchColumn(format!("{side}.{name}")));
    };
    if let Some(index) = image
        .columns
        .iter()
        .position(|column| column.eq_ignore_ascii_case(name))
    {
        let value = image.values.get(index).cloned().unwrap_or(Value::Null);
        return Ok(Expr::Literal(value_to_literal(value)));
    }
    if is_rowid_name(name)
        && let Some(rowid) = image.rowid
    {
        return Ok(Expr::Literal(Literal::Integer(rowid)));
    }
    Err(Error::NoSuchColumn(format!("{side}.{name}")))
}

#[allow(clippy::too_many_lines)]
fn substitute_expr(expr: &Expr, old: Option<&RowImage>, new: Option<&RowImage>) -> Result<Expr> {
    Ok(match expr {
        Expr::Column {
            table: Some(qualifier),
            name,
        } if qualifier.eq_ignore_ascii_case("old") || qualifier.eq_ignore_ascii_case("new") => {
            resolve_pseudo(qualifier, name, old, new)?
        }
        Expr::Literal(literal) => Expr::Literal(literal.clone()),
        Expr::Column { table, name } => Expr::Column {
            table: table.clone(),
            name: name.clone(),
        },
        Expr::Unary { op, expr } => Expr::Unary {
            op: *op,
            expr: Box::new(substitute_expr(expr, old, new)?),
        },
        Expr::Binary { left, op, right } => Expr::Binary {
            left: Box::new(substitute_expr(left, old, new)?),
            op: *op,
            right: Box::new(substitute_expr(right, old, new)?),
        },
        Expr::Between {
            expr,
            low,
            high,
            not,
        } => Expr::Between {
            expr: Box::new(substitute_expr(expr, old, new)?),
            low: Box::new(substitute_expr(low, old, new)?),
            high: Box::new(substitute_expr(high, old, new)?),
            not: *not,
        },
        Expr::InList { expr, list, not } => Expr::InList {
            expr: Box::new(substitute_expr(expr, old, new)?),
            list: list
                .iter()
                .map(|item| substitute_expr(item, old, new))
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
                .map(|arg| substitute_expr(arg, old, new))
                .collect::<Result<_>>()?,
            distinct: *distinct,
        },
        Expr::Like {
            expr,
            pattern,
            escape,
        } => Expr::Like {
            expr: Box::new(substitute_expr(expr, old, new)?),
            pattern: Box::new(substitute_expr(pattern, old, new)?),
            escape: escape
                .as_ref()
                .map(|escape| substitute_expr(escape, old, new).map(Box::new))
                .transpose()?,
        },
        Expr::Subquery(select) => Expr::Subquery(Box::new(substitute_select(select, old, new)?)),
        Expr::Exists { subquery, not } => Expr::Exists {
            subquery: Box::new(substitute_select(subquery, old, new)?),
            not: *not,
        },
        Expr::InSubquery {
            expr,
            subquery,
            not,
        } => Expr::InSubquery {
            expr: Box::new(substitute_expr(expr, old, new)?),
            subquery: Box::new(substitute_select(subquery, old, new)?),
            not: *not,
        },
        Expr::Parenthesized(expr) => {
            Expr::Parenthesized(Box::new(substitute_expr(expr, old, new)?))
        }
        Expr::Collate { expr, collation } => Expr::Collate {
            expr: Box::new(substitute_expr(expr, old, new)?),
            collation: collation.clone(),
        },
        Expr::Cast { expr, type_name } => Expr::Cast {
            expr: Box::new(substitute_expr(expr, old, new)?),
            type_name: type_name.clone(),
        },
        Expr::Case {
            base,
            whens,
            else_expr,
        } => Expr::Case {
            base: base
                .as_ref()
                .map(|base| substitute_expr(base, old, new).map(Box::new))
                .transpose()?,
            whens: whens
                .iter()
                .map(|(when, then)| {
                    Ok((
                        substitute_expr(when, old, new)?,
                        substitute_expr(then, old, new)?,
                    ))
                })
                .collect::<Result<_>>()?,
            else_expr: else_expr
                .as_ref()
                .map(|expr| substitute_expr(expr, old, new).map(Box::new))
                .transpose()?,
        },
        Expr::Raise { action, message } => Expr::Raise {
            action: *action,
            message: message
                .as_ref()
                .map(|message| substitute_expr(message, old, new).map(Box::new))
                .transpose()?,
        },
        Expr::Window {
            function,
            filter,
            window,
        } => Expr::Window {
            function: Box::new(substitute_expr(function, old, new)?),
            filter: filter
                .as_ref()
                .map(|filter| substitute_expr(filter, old, new).map(Box::new))
                .transpose()?,
            window: window.clone(),
        },
    })
}

#[allow(clippy::too_many_lines)]
fn substitute_select(
    select: &Select,
    old: Option<&RowImage>,
    new: Option<&RowImage>,
) -> Result<Select> {
    let mut select = select.clone();
    if let Some(with) = &mut select.with {
        for cte in &mut with.ctes {
            *cte.body = substitute_select(&cte.body, old, new)?;
        }
    }
    for item in &mut select.items {
        if let SelectItem::Expr { expr, .. } = item {
            *expr = substitute_expr(expr, old, new)?;
        }
    }
    for table in &mut select.from {
        if let Some(on) = &mut table.on {
            *on = substitute_expr(on, old, new)?;
        }
        if let TableSource::Subquery(subquery) = &mut table.source {
            **subquery = substitute_select(subquery, old, new)?;
        }
    }
    if let Some(filter) = &mut select.filter {
        *filter = substitute_expr(filter, old, new)?;
    }
    for group in &mut select.group_by {
        *group = substitute_expr(group, old, new)?;
    }
    if let Some(having) = &mut select.having {
        *having = substitute_expr(having, old, new)?;
    }
    for term in &mut select.order_by {
        term.expr = substitute_expr(&term.expr, old, new)?;
    }
    if let Some(limit) = &mut select.limit {
        *limit = substitute_expr(limit, old, new)?;
    }
    if let Some(offset) = &mut select.offset {
        *offset = substitute_expr(offset, old, new)?;
    }
    Ok(select)
}

fn substitute_compound(
    compound: &Compound,
    old: Option<&RowImage>,
    new: Option<&RowImage>,
) -> Result<Compound> {
    let mut compound = compound.clone();
    if let Some(with) = &mut compound.with {
        for cte in &mut with.ctes {
            *cte.body = substitute_select(&cte.body, old, new)?;
        }
    }
    compound.parts = compound
        .parts
        .iter()
        .map(|part| substitute_select(part, old, new))
        .collect::<Result<_>>()?;
    for term in &mut compound.order_by {
        term.expr = substitute_expr(&term.expr, old, new)?;
    }
    if let Some(limit) = &mut compound.limit {
        *limit = substitute_expr(limit, old, new)?;
    }
    if let Some(offset) = &mut compound.offset {
        *offset = substitute_expr(offset, old, new)?;
    }
    Ok(compound)
}

fn substitute_statement(
    statement: &Statement,
    old: Option<&RowImage>,
    new: Option<&RowImage>,
) -> Result<Statement> {
    Ok(match statement {
        Statement::Select(select) => Statement::Select(substitute_select(select, old, new)?),
        Statement::Compound(compound) => {
            Statement::Compound(substitute_compound(compound, old, new)?)
        }
        Statement::Insert(insert) => {
            let mut insert = insert.clone();
            match &mut insert.source {
                crate::sql::ast::InsertSource::Values(rows) => {
                    for row in rows {
                        for expr in row {
                            *expr = substitute_expr(expr, old, new)?;
                        }
                    }
                }
                crate::sql::ast::InsertSource::Select(select) => {
                    **select = substitute_select(select, old, new)?;
                }
                crate::sql::ast::InsertSource::DefaultValues => {}
            }
            Statement::Insert(insert)
        }
        Statement::Update(update) => {
            let mut update = update.clone();
            for (_, expr) in &mut update.assignments {
                *expr = substitute_expr(expr, old, new)?;
            }
            if let Some(filter) = &mut update.filter {
                *filter = substitute_expr(filter, old, new)?;
            }
            Statement::Update(update)
        }
        Statement::Delete(delete) => {
            let mut delete = delete.clone();
            if let Some(filter) = &mut delete.filter {
                *filter = substitute_expr(filter, old, new)?;
            }
            Statement::Delete(delete)
        }
        other => other.clone(),
    })
}
