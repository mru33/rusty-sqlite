#[allow(clippy::wildcard_imports)]
use super::*;

/// Evaluates an expression for one post-grouping row.
pub(in crate::exec) fn eval_eval_row(
    expr: &Expr,
    eval_row: &EvalRow,
    source: &Source,
    outer: Option<&RowContext<'_>>,
    pager: &mut Pager,
) -> Result<Value> {
    let rows = eval_row.source_rows(source);
    if eval_row.group.is_some() {
        return eval_group(expr, &rows, source, outer, pager, eval_row.bare_row);
    }
    let scope = rows
        .first()
        .map_or_else(Vec::new, |row| row_scope(&source.tables, row));
    let context = RowContext::nested(&scope, outer);
    let mut hooks = ExecutorHooks { pager };
    eval::eval_with(expr, &context, &mut hooks)
}

/// Rewrites aggregate calls and GROUP BY expressions to synthetic columns.
///
/// Any remaining base-table column is a bare, non-grouped column, which the
/// caller turns into a fallback.
#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn substitute_vector_expr(
    expr: &Expr,
    group_by: &[Expr],
    aggregates: &[AggregateSpec],
) -> Result<Expr> {
    if let Some(index) = group_by.iter().position(|group| group == expr) {
        return Ok(Expr::Column {
            table: None,
            name: group_column_name(index),
        });
    }
    if let Expr::Function {
        name,
        args,
        distinct,
        ..
    } = expr
        && eval::is_aggregate(name, args.len())
    {
        let (arg, separator) = match args.as_slice() {
            [arg] if !name.eq_ignore_ascii_case("string_agg") => (arg.clone(), None),
            [arg, separator]
                if name.eq_ignore_ascii_case("group_concat")
                    || name.eq_ignore_ascii_case("string_agg") =>
            {
                (arg.clone(), Some(separator.clone()))
            }
            _ => return Err(Error::Function(name.clone())),
        };
        let spec = AggregateSpec {
            name: name.clone(),
            arg,
            separator,
        };
        let _ = distinct;
        let index = aggregates
            .iter()
            .position(|existing| existing.same_as(&spec))
            .ok_or(Error::Unsupported("aggregate not collected"))?;
        return Ok(Expr::Column {
            table: None,
            name: aggregate_column_name(index),
        });
    }
    Ok(match expr {
        Expr::Literal(literal) => Expr::Literal(literal.clone()),
        Expr::Parameter(parameter) => Expr::Parameter(parameter.clone()),
        Expr::Row(items) => Expr::Row(
            items
                .iter()
                .map(|item| substitute_vector_expr(item, group_by, aggregates))
                .collect::<Result<_>>()?,
        ),
        Expr::TriggerValue {
            literal,
            collation,
            affinity,
        } => Expr::TriggerValue {
            literal: literal.clone(),
            collation: collation.clone(),
            affinity: affinity.clone(),
        },
        Expr::Column { .. } => return Err(Error::Unsupported("bare column")),
        Expr::Unary { op, expr } => Expr::Unary {
            op: *op,
            expr: Box::new(substitute_vector_expr(expr, group_by, aggregates)?),
        },
        Expr::Binary { left, op, right } => Expr::Binary {
            left: Box::new(substitute_vector_expr(left, group_by, aggregates)?),
            op: *op,
            right: Box::new(substitute_vector_expr(right, group_by, aggregates)?),
        },
        Expr::Between {
            expr,
            low,
            high,
            not,
        } => Expr::Between {
            expr: Box::new(substitute_vector_expr(expr, group_by, aggregates)?),
            low: Box::new(substitute_vector_expr(low, group_by, aggregates)?),
            high: Box::new(substitute_vector_expr(high, group_by, aggregates)?),
            not: *not,
        },
        Expr::InList { expr, list, not } => Expr::InList {
            expr: Box::new(substitute_vector_expr(expr, group_by, aggregates)?),
            list: list
                .iter()
                .map(|item| substitute_vector_expr(item, group_by, aggregates))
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
                .map(|arg| substitute_vector_expr(arg, group_by, aggregates))
                .collect::<Result<_>>()?,
            distinct: *distinct,
            order_by: order_by.clone(),
        },
        Expr::Like {
            expr,
            pattern,
            escape,
        } => Expr::Like {
            expr: Box::new(substitute_vector_expr(expr, group_by, aggregates)?),
            pattern: Box::new(substitute_vector_expr(pattern, group_by, aggregates)?),
            escape: escape
                .as_ref()
                .map(|escape| substitute_vector_expr(escape, group_by, aggregates).map(Box::new))
                .transpose()?,
        },
        Expr::Parenthesized(expr) => Expr::Parenthesized(Box::new(substitute_vector_expr(
            expr, group_by, aggregates,
        )?)),
        Expr::Collate { expr, collation } => Expr::Collate {
            expr: Box::new(substitute_vector_expr(expr, group_by, aggregates)?),
            collation: collation.clone(),
        },
        Expr::Cast { expr, type_name } => Expr::Cast {
            expr: Box::new(substitute_vector_expr(expr, group_by, aggregates)?),
            type_name: type_name.clone(),
        },
        Expr::Case {
            base,
            whens,
            else_expr,
        } => Expr::Case {
            base: base
                .as_ref()
                .map(|base| substitute_vector_expr(base, group_by, aggregates).map(Box::new))
                .transpose()?,
            whens: whens
                .iter()
                .map(|(when, then)| {
                    Ok((
                        substitute_vector_expr(when, group_by, aggregates)?,
                        substitute_vector_expr(then, group_by, aggregates)?,
                    ))
                })
                .collect::<Result<_>>()?,
            else_expr: else_expr
                .as_ref()
                .map(|expr| substitute_vector_expr(expr, group_by, aggregates).map(Box::new))
                .transpose()?,
        },
        Expr::Raise { action, message } => Expr::Raise {
            action: *action,
            message: message
                .as_ref()
                .map(|message| substitute_vector_expr(message, group_by, aggregates).map(Box::new))
                .transpose()?,
        },
        Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::InSubquery { .. }
        | Expr::InTable { .. }
        | Expr::Filter { .. }
        | Expr::Window { .. } => {
            return Err(Error::Unsupported("expression in vectorized aggregate"));
        }
    })
}

// ---------------------------------------------------------------------------
// Window functions
// ---------------------------------------------------------------------------
