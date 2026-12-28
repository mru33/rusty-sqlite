//! Value helpers shared by hashing, grouping and aggregation, plus the
//! expansion of row values into scalar expressions.

use crate::exec::eval::{self, Num};
use crate::sql::ast::{BinaryOp, Expr, UnaryOp};
use crate::storage::record::Value;

/// Evaluates `value % divisor` with SQLite's exact arithmetic semantics.
///
/// Canonical modulo helper for compiled fast-path key evaluation. It preserves
/// SQLite's NULL, numeric-conversion, negative-divisor, zero-divisor and
/// wrapping-remainder behavior.
#[inline]
pub(in crate::exec) fn eval_mod(value: &Value, divisor: i64) -> Value {
    match value {
        Value::Null => Value::Null,
        Value::Integer(integer) => {
            if divisor == 0 {
                Value::Null
            } else {
                Value::Integer(integer.wrapping_rem(divisor))
            }
        }
        _ => {
            let Some(left) = eval::numeric(value) else {
                return Value::Null;
            };
            if divisor == 0 {
                return Value::Null;
            }
            let result = left.to_i64().wrapping_rem(divisor);
            match left {
                Num::Real(_) => Value::Real(result as f64),
                Num::Int(_) => Value::Integer(result),
            }
        }
    }
}

/// Rewrites a row-valued comparison at the root of `expr` into the
/// equivalent scalar expression.
///
/// SQLite only allows row values as the operands of `=`, `<>`, `<`, `<=`,
/// `>`, `>=`, `IS`, `IS NOT`, `[NOT] IN (list)` and `[NOT] BETWEEN`. The
/// evaluator has no row value of its own, so the rewrite expands the
/// lexicographic comparison into ordinary scalar comparisons, which keeps
/// SQLite's three-valued NULL logic. Nested row values are left alone: the
/// reference implementation rejects those as `row value misused`.
pub fn rewrite_row_root(expr: &mut Expr) {
    let Some(mut replacement) = row_replacement(expr) else {
        return;
    };
    expand_row_values(&mut replacement);
    *expr = replacement;
}

/// Recursively rewrites every row-valued comparison in `expr`.
fn expand_row_values(expr: &mut Expr) {
    expand_children(expr);
    rewrite_row_root(expr);
}

#[allow(clippy::too_many_lines)]
fn expand_children(expr: &mut Expr) {
    match expr {
        Expr::Literal(_)
        | Expr::Parameter(_)
        | Expr::TriggerValue { .. }
        | Expr::Column { .. }
        | Expr::Subquery(_)
        | Expr::Exists { .. } => {}
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::InSubquery { expr, .. } => expand_row_values(expr),
        Expr::Binary { left, right, .. } => {
            expand_row_values(left);
            expand_row_values(right);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            expand_row_values(expr);
            expand_row_values(low);
            expand_row_values(high);
        }
        Expr::InList { expr, list, .. } => {
            expand_row_values(expr);
            for item in list {
                expand_row_values(item);
            }
        }
        Expr::Function { args, .. } => {
            for arg in args {
                expand_row_values(arg);
            }
        }
        Expr::Filter { function, filter } => {
            expand_row_values(function);
            expand_row_values(filter);
        }
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            expand_row_values(expr);
            for arg in function_args.iter_mut().flatten() {
                expand_row_values(arg);
            }
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            expand_row_values(expr);
            expand_row_values(pattern);
            if let Some(escape) = escape {
                expand_row_values(escape);
            }
        }
        Expr::Row(items) => {
            for item in items {
                expand_row_values(item);
            }
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            if let Some(base) = base {
                expand_row_values(base);
            }
            for (when, then) in whens {
                expand_row_values(when);
                expand_row_values(then);
            }
            if let Some(else_expr) = else_expr {
                expand_row_values(else_expr);
            }
        }
        Expr::Raise { message, .. } => {
            if let Some(message) = message {
                expand_row_values(message);
            }
        }
        Expr::Window {
            function,
            filter,
            window,
        } => {
            expand_row_values(function);
            if let Some(filter) = filter {
                expand_row_values(filter);
            }
            for item in &mut window.partition_by {
                expand_row_values(item);
            }
            for term in &mut window.order_by {
                expand_row_values(&mut term.expr);
            }
            if let Some(frame) = &mut window.frame {
                for bound in [&mut frame.start, &mut frame.end] {
                    if let crate::sql::ast::FrameBound::Preceding(expr)
                    | crate::sql::ast::FrameBound::Following(expr) = bound
                    {
                        expand_row_values(expr);
                    }
                }
            }
        }
    }
}

/// A row value, ignoring redundant parentheses.
fn as_row(expr: &Expr) -> Option<&[Expr]> {
    match expr {
        Expr::Row(items) => Some(items),
        Expr::Parenthesized(inner) => as_row(inner),
        _ => None,
    }
}

/// A subquery expression, ignoring redundant parentheses.
fn as_subquery(expr: &Expr) -> Option<&crate::sql::ast::Query> {
    match expr {
        Expr::Subquery(query) => Some(query),
        Expr::Parenthesized(inner) => as_subquery(inner),
        _ => None,
    }
}

/// Whether a row element is itself a row value, which SQLite rejects.
fn is_row_element(expr: &Expr) -> bool {
    as_row(expr).is_some()
}

/// The scalar expression equivalent to a row-valued operator, if the shape
/// is one SQLite accepts.
fn row_replacement(expr: &Expr) -> Option<Expr> {
    match expr {
        Expr::Binary { left, op, right } => {
            let left = as_row(left)?;
            let right = as_row(right)?;
            comparable(left, right)?;
            Some(row_compare(left, *op, right)?)
        }
        Expr::InList {
            expr: left,
            list,
            not,
        } => {
            let left_row = as_row(left)?;
            // A single subquery item is row-valued by its result columns,
            // not by its syntactic shape: `(a,b) IN ((SELECT a,b ...))`.
            if list.len() == 1
                && as_row(&list[0]).is_none()
                && let Some(subquery) = as_subquery(&list[0])
            {
                return Some(Expr::InSubquery {
                    expr: left.clone(),
                    subquery: Box::new(subquery.clone()),
                    not: *not,
                });
            }
            let mut result = None;
            for item in list {
                let right = as_row(item)?;
                comparable(left_row, right)?;
                let equality = row_compare(left_row, BinaryOp::Eq, right)?;
                result = Some(match result {
                    Some(previous) => or(previous, equality),
                    None => equality,
                });
            }
            let result = result?;
            Some(if *not { negate(result) } else { result })
        }
        Expr::Between {
            expr: value,
            low,
            high,
            not,
        } => {
            let value_row = as_row(value)?;
            let low_row = as_row(low);
            let high_row = as_row(high);
            let (lower, upper) = match (low_row, high_row) {
                (Some(lr), Some(hr)) => {
                    comparable(value_row, lr)?;
                    comparable(value_row, hr)?;
                    (
                        row_compare(value_row, BinaryOp::GtEq, lr)?,
                        row_compare(value_row, BinaryOp::LtEq, hr)?,
                    )
                }
                (Some(lr), None) if as_subquery(high).is_some() => {
                    comparable(value_row, lr)?;
                    (
                        row_compare(value_row, BinaryOp::GtEq, lr)?,
                        binary((**value).clone(), BinaryOp::LtEq, (**high).clone()),
                    )
                }
                (None, Some(hr)) if as_subquery(low).is_some() => {
                    comparable(value_row, hr)?;
                    (
                        binary((**value).clone(), BinaryOp::GtEq, (**low).clone()),
                        row_compare(value_row, BinaryOp::LtEq, hr)?,
                    )
                }
                (None, None)
                    if as_subquery(low).is_some() && as_subquery(high).is_some() =>
                {
                    (
                        binary((**value).clone(), BinaryOp::GtEq, (**low).clone()),
                        binary((**value).clone(), BinaryOp::LtEq, (**high).clone()),
                    )
                }
                _ => return None,
            };
            let result = and(lower, upper);
            Some(if *not { negate(result) } else { result })
        }
        _ => None,
    }
}

/// Rows must have the same width, at least two columns, and no nested rows.
fn comparable(left: &[Expr], right: &[Expr]) -> Option<()> {
    if left.len() < 2 || left.len() != right.len() {
        return None;
    }
    if left.iter().chain(right).any(is_row_element) {
        return None;
    }
    Some(())
}

fn row_compare(left: &[Expr], op: BinaryOp, right: &[Expr]) -> Option<Expr> {
    let conjunction = |op| {
        left.iter()
            .zip(right)
            .map(|(left, right)| binary(left.clone(), op, right.clone()))
            .reduce(and)
    };
    let lexicographic = |op: BinaryOp| {
        let mut result = None;
        for index in 0..left.len() {
            let mut term = binary(left[index].clone(), op, right[index].clone());
            for prefix in 0..index {
                term = and(
                    binary(left[prefix].clone(), BinaryOp::Eq, right[prefix].clone()),
                    term,
                );
            }
            result = Some(match result {
                Some(previous) => or(previous, term),
                None => term,
            });
        }
        result
    };
    let equal = || conjunction(BinaryOp::Eq);
    match op {
        BinaryOp::Eq => equal(),
        BinaryOp::NotEq => equal().map(negate),
        BinaryOp::Is => conjunction(BinaryOp::Is),
        BinaryOp::IsNot => conjunction(BinaryOp::Is).map(negate),
        BinaryOp::Lt => lexicographic(BinaryOp::Lt),
        BinaryOp::Gt => lexicographic(BinaryOp::Gt),
        // `a <= b` is `a < b OR a = b`, and NULL propagates through both.
        BinaryOp::LtEq => Some(or(lexicographic(BinaryOp::Lt)?, equal()?)),
        BinaryOp::GtEq => Some(or(lexicographic(BinaryOp::Gt)?, equal()?)),
        _ => None,
    }
}

fn binary(left: Expr, op: BinaryOp, right: Expr) -> Expr {
    Expr::Binary {
        left: Box::new(left),
        op,
        right: Box::new(right),
    }
}

fn and(left: Expr, right: Expr) -> Expr {
    binary(left, BinaryOp::And, right)
}

fn or(left: Expr, right: Expr) -> Expr {
    binary(left, BinaryOp::Or, right)
}

fn negate(expr: Expr) -> Expr {
    Expr::Unary {
        op: UnaryOp::Not,
        expr: Box::new(expr),
    }
}
