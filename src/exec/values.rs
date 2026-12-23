//! Value helpers shared by hashing, grouping and aggregation, plus the
//! expansion of row values into scalar expressions.

use std::cmp::Ordering;

use crate::{
    sql::ast::{BinaryOp, Expr, UnaryOp},
    storage::record::Value,
};

/// Hashes a grouping key so that values SQLite considers equal collide.
///
/// Integers and the reals they equal hash the same, NaN hashes like NULL and
/// -0.0 hashes like 0.
pub fn hash_values(values: &[Value]) -> u64 {
    use std::hash::{Hash, Hasher};

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for value in values {
        match value {
            Value::Null => 0u8.hash(&mut hasher),
            Value::Integer(integer) => {
                1u8.hash(&mut hasher);
                (*integer as f64).to_bits().hash(&mut hasher);
            }
            Value::Real(real) if real.is_nan() => 0u8.hash(&mut hasher),
            Value::Real(real) => {
                1u8.hash(&mut hasher);
                // Normalize -0.0 so it hashes like 0.
                let real = if *real == 0.0 { 0.0 } else { *real };
                real.to_bits().hash(&mut hasher);
            }
            Value::Text(text) => {
                3u8.hash(&mut hasher);
                text.hash(&mut hasher);
            }
            Value::Blob(blob) => {
                4u8.hash(&mut hasher);
                blob.hash(&mut hasher);
            }
        }
    }
    hasher.finish()
}

/// Whether two keys are equal under SQLite's value ordering.
pub fn values_equal(left: &[Value], right: &[Value]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(a, b)| a.sort_cmp(b) == Ordering::Equal)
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
            let left = as_row(left)?;
            let mut result = None;
            for item in list {
                let right = as_row(item)?;
                comparable(left, right)?;
                let equality = row_compare(left, BinaryOp::Eq, right)?;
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
            let value = as_row(value)?;
            let low = as_row(low)?;
            let high = as_row(high)?;
            comparable(value, low)?;
            comparable(value, high)?;
            let lower = row_compare(value, BinaryOp::GtEq, low)?;
            let upper = row_compare(value, BinaryOp::LtEq, high)?;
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
