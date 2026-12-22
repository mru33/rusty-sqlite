//! Expression evaluation with SQLite semantics.
//!
//! Covers three-valued logic, storage-class comparison, arithmetic
//! coercion, `LIKE`, `BETWEEN` and `IN`.

use std::cmp::Ordering;

use crate::{
    error::{Error, Result},
    sql::ast::{BinaryOp, Expr, Literal, UnaryOp},
    storage::record::Value,
};

/// The row an expression is evaluated against.
pub struct RowContext<'a> {
    /// Table name or alias, for qualified column references.
    pub table: Option<&'a str>,
    /// Column names, in record order.
    pub columns: &'a [String],
    /// Column values, in record order.
    pub values: &'a [Value],
    /// The rowid of the current row.
    pub rowid: i64,
}

/// Evaluates an expression against a row.
#[allow(clippy::too_many_lines)]
pub fn eval(expr: &Expr, context: &RowContext<'_>) -> Result<Value> {
    Ok(match expr {
        Expr::Literal(literal) => literal_value(literal),
        Expr::Parenthesized(inner) => eval(inner, context)?,
        Expr::Column { table, name } => {
            if let (Some(qualifier), Some(actual)) = (table, context.table)
                && !qualifier.eq_ignore_ascii_case(actual)
            {
                return Err(Error::NoSuchColumn(format!("{qualifier}.{name}")));
            }
            resolve_column(name, context)?
        }
        Expr::Unary { op, expr } => {
            let value = eval(expr, context)?;
            match op {
                UnaryOp::Plus => numeric(&value).map_or(Value::Null, Num::into_value),
                UnaryOp::Minus => negate(&value),
                UnaryOp::Not => logical_not(&value),
            }
        }
        Expr::Binary { left, op, right } => match op {
            BinaryOp::And => {
                let left = eval(left, context)?;
                if is_false(&left) {
                    return Ok(Value::Integer(0));
                }
                let right = eval(right, context)?;
                and3(&left, &right)
            }
            BinaryOp::Or => {
                let left = eval(left, context)?;
                if truthy(&left) {
                    return Ok(Value::Integer(1));
                }
                let right = eval(right, context)?;
                or3(&left, &right)
            }
            BinaryOp::Is | BinaryOp::IsNot => {
                let left = eval(left, context)?;
                let right = eval(right, context)?;
                let equal = match (&left, &right) {
                    (Value::Null, Value::Null) => true,
                    (Value::Null, _) | (_, Value::Null) => false,
                    _ => left.compare(&right) == Some(Ordering::Equal),
                };
                let equal = if *op == BinaryOp::Is { equal } else { !equal };
                Value::Integer(i64::from(equal))
            }
            BinaryOp::Like | BinaryOp::Glob => {
                let left = eval(left, context)?;
                let right = eval(right, context)?;
                if *op == BinaryOp::Glob {
                    return Err(Error::Unsupported("GLOB"));
                }
                like(&left, &right)
            }
            _ => {
                let left = eval(left, context)?;
                let right = eval(right, context)?;
                apply_binary(*op, &left, &right)
            }
        },
        Expr::Between {
            expr,
            low,
            high,
            not,
        } => {
            let value = eval(expr, context)?;
            let low = eval(low, context)?;
            let high = eval(high, context)?;
            let result = and3(
                &apply_binary(BinaryOp::GtEq, &value, &low),
                &apply_binary(BinaryOp::LtEq, &value, &high),
            );
            if *not { logical_not(&result) } else { result }
        }
        Expr::InList { expr, list, not } => {
            let value = eval(expr, context)?;
            let mut saw_null = value.is_null();
            let mut found = false;
            if !value.is_null() {
                for item in list {
                    let item = eval(item, context)?;
                    if item.is_null() {
                        saw_null = true;
                        continue;
                    }
                    if value.compare(&item) == Some(Ordering::Equal) {
                        found = true;
                        break;
                    }
                }
            }
            let result = if found {
                Value::Integer(1)
            } else if saw_null {
                Value::Null
            } else {
                Value::Integer(0)
            };
            if *not { logical_not(&result) } else { result }
        }
        Expr::Function { .. } => return Err(Error::Unsupported("SQL functions")),
    })
}

/// Whether a value is true in a boolean context (WHERE, AND, ...).
pub fn is_truthy(value: &Value) -> bool {
    truthy(value)
}

fn literal_value(literal: &Literal) -> Value {
    match literal {
        Literal::Null => Value::Null,
        Literal::Integer(value) => Value::Integer(*value),
        Literal::Real(value) => Value::Real(*value),
        Literal::Text(value) => Value::Text(value.clone()),
        Literal::Blob(value) => Value::Blob(value.clone()),
    }
}

fn resolve_column(name: &str, context: &RowContext<'_>) -> Result<Value> {
    if let Some(index) = context
        .columns
        .iter()
        .position(|column| column.eq_ignore_ascii_case(name))
    {
        return Ok(context.values.get(index).cloned().unwrap_or(Value::Null));
    }
    if ["rowid", "_rowid_", "oid"]
        .iter()
        .any(|alias| name.eq_ignore_ascii_case(alias))
    {
        return Ok(Value::Integer(context.rowid));
    }
    Err(Error::NoSuchColumn(name.to_owned()))
}

fn apply_binary(op: BinaryOp, left: &Value, right: &Value) -> Value {
    match op {
        BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Rem => {
            arithmetic(op, left, right)
        }
        BinaryOp::Concat => match (to_text(left), to_text(right)) {
            (Some(left), Some(right)) => Value::Text(left + &right),
            _ => Value::Null,
        },
        BinaryOp::Eq => comparison(left, right, |ordering| ordering == Ordering::Equal),
        BinaryOp::NotEq => comparison(left, right, |ordering| ordering != Ordering::Equal),
        BinaryOp::Lt => comparison(left, right, |ordering| ordering == Ordering::Less),
        BinaryOp::LtEq => comparison(left, right, |ordering| ordering != Ordering::Greater),
        BinaryOp::Gt => comparison(left, right, |ordering| ordering == Ordering::Greater),
        BinaryOp::GtEq => comparison(left, right, |ordering| ordering != Ordering::Less),
        BinaryOp::Is
        | BinaryOp::IsNot
        | BinaryOp::And
        | BinaryOp::Or
        | BinaryOp::Like
        | BinaryOp::Glob => Value::Null,
    }
}

fn comparison(left: &Value, right: &Value, test: impl FnOnce(Ordering) -> bool) -> Value {
    left.compare(right).map_or(Value::Null, |ordering| {
        Value::Integer(i64::from(test(ordering)))
    })
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Integer(value) => *value != 0,
        Value::Real(value) => *value != 0.0,
        Value::Text(_) | Value::Blob(_) => numeric(value).is_some_and(|num| num.to_f64() != 0.0),
    }
}

fn is_false(value: &Value) -> bool {
    !value.is_null() && !truthy(value)
}

fn and3(left: &Value, right: &Value) -> Value {
    if is_false(left) || is_false(right) {
        Value::Integer(0)
    } else if left.is_null() || right.is_null() {
        Value::Null
    } else {
        Value::Integer(1)
    }
}

fn or3(left: &Value, right: &Value) -> Value {
    if truthy(left) || truthy(right) {
        Value::Integer(1)
    } else if left.is_null() || right.is_null() {
        Value::Null
    } else {
        Value::Integer(0)
    }
}

fn logical_not(value: &Value) -> Value {
    if value.is_null() {
        Value::Null
    } else {
        Value::Integer(i64::from(!truthy(value)))
    }
}

fn to_text(value: &Value) -> Option<String> {
    if value.is_null() {
        None
    } else {
        Some(value.to_cli_string())
    }
}

fn like(value: &Value, pattern: &Value) -> Value {
    let (Some(text), Some(pattern)) = (to_text(value), to_text(pattern)) else {
        return Value::Null;
    };
    let text: Vec<char> = text.chars().collect();
    let pattern: Vec<char> = pattern.chars().collect();
    Value::Integer(i64::from(like_match(&pattern, &text)))
}

fn like_match(pattern: &[char], text: &[char]) -> bool {
    match pattern.split_first() {
        None => text.is_empty(),
        Some(('%', rest)) => {
            let mut rest = rest;
            while rest.first() == Some(&'%') {
                rest = &rest[1..];
            }
            (0..=text.len()).any(|skip| like_match(rest, &text[skip..]))
        }
        Some(('_', rest)) => !text.is_empty() && like_match(rest, &text[1..]),
        Some((expected, rest)) => {
            text.first()
                .is_some_and(|actual| actual.eq_ignore_ascii_case(expected))
                && like_match(rest, &text[1..])
        }
    }
}

enum Num {
    Int(i64),
    Real(f64),
}

impl Num {
    fn into_value(self) -> Value {
        match self {
            Self::Int(value) => Value::Integer(value),
            Self::Real(value) => Value::Real(value),
        }
    }

    fn to_f64(&self) -> f64 {
        match self {
            Self::Int(value) => *value as f64,
            Self::Real(value) => *value,
        }
    }

    fn to_i64(&self) -> i64 {
        match self {
            Self::Int(value) => *value,
            Self::Real(value) => *value as i64,
        }
    }
}

fn numeric(value: &Value) -> Option<Num> {
    match value {
        Value::Null => None,
        Value::Integer(value) => Some(Num::Int(*value)),
        Value::Real(value) => Some(Num::Real(*value)),
        Value::Text(text) => Some(text_to_num(text)),
        Value::Blob(_) => Some(Num::Int(0)),
    }
}

/// SQLite's numeric conversion of text: the longest numeric prefix, or 0.
fn text_to_num(text: &str) -> Num {
    let trimmed = text.trim_start();
    if !trimmed
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | '.'))
    {
        return Num::Int(0);
    }
    for end in (1..=trimmed.len()).rev() {
        if !trimmed.is_char_boundary(end) {
            continue;
        }
        let prefix = &trimmed[..end];
        if let Ok(value) = prefix.parse::<i64>() {
            return Num::Int(value);
        }
        if let Ok(value) = prefix.parse::<f64>() {
            return Num::Real(value);
        }
    }
    Num::Int(0)
}

fn negate(value: &Value) -> Value {
    match numeric(value) {
        None => Value::Null,
        Some(Num::Int(value)) => value
            .checked_neg()
            .map_or_else(|| Value::Real(-(value as f64)), Value::Integer),
        Some(Num::Real(value)) => Value::Real(-value),
    }
}

fn arithmetic(op: BinaryOp, left: &Value, right: &Value) -> Value {
    let (Some(left), Some(right)) = (numeric(left), numeric(right)) else {
        return Value::Null;
    };

    if op == BinaryOp::Rem {
        let divisor = right.to_i64();
        if divisor == 0 {
            return Value::Null;
        }
        return Value::Integer(left.to_i64().wrapping_rem(divisor));
    }

    if op == BinaryOp::Div && right.to_f64() == 0.0 {
        return Value::Null;
    }

    match (left, right) {
        (Num::Int(left), Num::Int(right)) => {
            let result = match op {
                BinaryOp::Add => left.checked_add(right),
                BinaryOp::Sub => left.checked_sub(right),
                BinaryOp::Mul => left.checked_mul(right),
                BinaryOp::Div => left.checked_div(right),
                _ => unreachable!("only arithmetic operators reach here"),
            };
            result.map_or_else(
                || Value::Real(apply_f64(op, left as f64, right as f64)),
                Value::Integer,
            )
        }
        (left, right) => Value::Real(apply_f64(op, left.to_f64(), right.to_f64())),
    }
}

fn apply_f64(op: BinaryOp, left: f64, right: f64) -> f64 {
    match op {
        BinaryOp::Add => left + right,
        BinaryOp::Sub => left - right,
        BinaryOp::Mul => left * right,
        BinaryOp::Div => left / right,
        _ => unreachable!("only arithmetic operators reach here"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eval_sql(sql: &str) -> Value {
        use crate::sql::ast::{SelectItem, Statement};

        let statement = crate::sql::parser::parse_statement(&format!("SELECT {sql}")).unwrap();
        let Statement::Select(select) = statement else {
            panic!("expected a SELECT statement");
        };
        let SelectItem::Expr { expr, .. } = &select.items[0] else {
            panic!("expected an expression");
        };
        let context = RowContext {
            table: None,
            columns: &[],
            values: &[],
            rowid: 0,
        };
        eval(expr, &context).unwrap()
    }

    #[test]
    fn arithmetic_types() {
        assert_eq!(eval_sql("1 + 2"), Value::Integer(3));
        assert_eq!(eval_sql("1 + 2.5"), Value::Real(3.5));
        assert_eq!(eval_sql("7 / 2"), Value::Integer(3));
        assert_eq!(eval_sql("7 / 2.0"), Value::Real(3.5));
        assert_eq!(eval_sql("7 % 2"), Value::Integer(1));
        assert_eq!(eval_sql("1 / 0"), Value::Null);
    }

    #[test]
    fn three_valued_logic() {
        assert_eq!(eval_sql("NULL AND 0"), Value::Integer(0));
        assert_eq!(eval_sql("NULL AND 1"), Value::Null);
        assert_eq!(eval_sql("NULL OR 1"), Value::Integer(1));
        assert_eq!(eval_sql("NULL OR 0"), Value::Null);
        assert_eq!(eval_sql("NOT NULL"), Value::Null);
        assert_eq!(eval_sql("NOT 0"), Value::Integer(1));
    }

    #[test]
    fn comparison_across_classes() {
        assert_eq!(eval_sql("1 = 1.0"), Value::Integer(1));
        assert_eq!(eval_sql("1 = '1'"), Value::Integer(0));
        assert_eq!(eval_sql("2 < 'x'"), Value::Integer(1));
        assert_eq!(eval_sql("NULL = NULL"), Value::Null);
        assert_eq!(eval_sql("NULL IS NULL"), Value::Integer(1));
        assert_eq!(eval_sql("1 IS 1.0"), Value::Integer(1));
    }

    #[test]
    fn like_patterns() {
        assert_eq!(eval_sql("'hello' LIKE 'h%'"), Value::Integer(1));
        assert_eq!(eval_sql("'Hello' LIKE 'h_'"), Value::Integer(0));
        assert_eq!(eval_sql("'Hello' LIKE 'h%'"), Value::Integer(1));
        assert_eq!(eval_sql("NULL LIKE 'h%'"), Value::Null);
    }

    #[test]
    fn between_and_in() {
        assert_eq!(eval_sql("2 BETWEEN 1 AND 3"), Value::Integer(1));
        assert_eq!(eval_sql("4 BETWEEN 1 AND 3"), Value::Integer(0));
        assert_eq!(eval_sql("2 NOT BETWEEN 1 AND 3"), Value::Integer(0));
        assert_eq!(eval_sql("2 IN (1, 2, 3)"), Value::Integer(1));
        assert_eq!(eval_sql("5 IN (1, 2)"), Value::Integer(0));
        assert_eq!(eval_sql("5 IN (1, NULL)"), Value::Null);
        assert_eq!(eval_sql("5 NOT IN (1, 2)"), Value::Integer(1));
    }

    #[test]
    fn text_numeric_conversion() {
        assert_eq!(eval_sql("'12abc' + 1"), Value::Integer(13));
        assert_eq!(eval_sql("'abc' + 1"), Value::Integer(1));
        assert_eq!(eval_sql("'1.5e2x' + 0"), Value::Real(150.0));
    }

    #[test]
    fn sort_order() {
        assert_eq!(Value::Null.sort_cmp(&Value::Integer(1)), Ordering::Less);
        assert_eq!(
            Value::Integer(2).sort_cmp(&Value::Text("a".into())),
            Ordering::Less
        );
        assert_eq!(
            Value::Text("a".into()).sort_cmp(&Value::Text("b".into())),
            Ordering::Less
        );
    }
}
