//! Predicate compilation and three-valued filtering.
//!
//! A WHERE clause is compiled once into a [`Filter`]: simple comparisons,
//! `BETWEEN`, `IN`, `IS NULL` and `LIKE` become tight kernels with the same
//! affinity and collation rules as [`eval`](crate::exec::eval), while anything
//! else stays a [`Predicate::General`] expression evaluated per row.
//! `AND`/`OR` evaluate their operands left to right and only on rows whose
//! result is still undecided.

use std::cmp::Ordering;

use crate::{
    error::Result,
    exec::{
        batch::Batch,
        eval::{self, RowContext},
        vector::{ColumnLayout, batch_row_values},
    },
    sql::ast::{BinaryOp, Expr, UnaryOp},
    storage::record::{Collation, Value},
};

/// A SQL three-valued truth value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Truth {
    /// FALSE.
    False,
    /// TRUE.
    True,
    /// NULL / UNKNOWN.
    Null,
}

impl Truth {
    fn from_bool(value: bool) -> Self {
        if value { Self::True } else { Self::False }
    }

    fn from_value(value: &Value) -> Self {
        if value.is_null() {
            Self::Null
        } else {
            Self::from_bool(eval::is_truthy(value))
        }
    }

    fn not(self) -> Self {
        match self {
            Self::False => Self::True,
            Self::True => Self::False,
            Self::Null => Self::Null,
        }
    }
}

/// A compiled predicate.
#[derive(Debug, Clone)]
enum Predicate {
    Constant(Truth),
    Compare {
        column: usize,
        constant: Value,
        op: BinaryOp,
        reversed: bool,
        collation: Collation,
        column_affinity: Option<crate::storage::record::Affinity>,
    },
    Is {
        column: usize,
        constant: Value,
        not: bool,
        collation: Collation,
    },
    IsNull {
        column: usize,
        not: bool,
    },
    Between {
        column: usize,
        low: Value,
        high: Value,
        low_collation: Collation,
        high_collation: Collation,
        not: bool,
    },
    InList {
        column: usize,
        values: Vec<Value>,
        not: bool,
        collation: Collation,
    },
    Like {
        column: usize,
        pattern: Value,
        escape: Option<Value>,
    },
    And(Vec<Self>),
    Or(Vec<Self>),
    Not(Box<Self>),
    General(Expr),
}

/// A compiled WHERE clause.
#[derive(Debug, Clone)]
pub struct Filter {
    predicate: Predicate,
}

impl Filter {
    /// Compiles an expression against a table layout.
    #[must_use]
    pub fn compile(expr: &Expr, layout: &ColumnLayout) -> Self {
        let table = layout.table_row(&[]);
        let context = RowContext::new(std::slice::from_ref(&table));
        Self {
            predicate: compile(expr, &context),
        }
    }

    /// Wraps an arbitrary expression, evaluated row by row.
    #[must_use]
    pub fn general(expr: &Expr) -> Self {
        Self {
            predicate: Predicate::General(expr.clone()),
        }
    }

    /// Evaluates the predicate for every row, keeping only TRUE.
    pub fn apply(&self, batch: &Batch, layout: &ColumnLayout) -> Result<Batch> {
        let truth = self.evaluate(batch, layout)?;
        let keep: Vec<bool> = truth.iter().map(|value| *value == Truth::True).collect();
        Ok(batch.filter(&keep))
    }

    /// Evaluates the predicate for every row of a batch.
    pub fn evaluate(&self, batch: &Batch, layout: &ColumnLayout) -> Result<Vec<Truth>> {
        let mut out = vec![Truth::Null; batch.len()];
        let rows: Vec<usize> = (0..batch.len()).collect();
        self.predicate.eval_rows(batch, layout, &rows, &mut out)?;
        Ok(out)
    }
}

impl Predicate {
    #[allow(clippy::too_many_lines)]
    fn eval_rows(
        &self,
        batch: &Batch,
        layout: &ColumnLayout,
        rows: &[usize],
        out: &mut [Truth],
    ) -> Result<()> {
        match self {
            Self::Constant(truth) => {
                for &row in rows {
                    out[row] = *truth;
                }
            }
            Self::Compare {
                column,
                constant,
                op,
                reversed,
                collation,
                column_affinity,
            } => {
                for &row in rows {
                    let raw = batch.value(*column, row).unwrap_or(&Value::Null);
                    let value = match column_affinity {
                        Some(affinity) => raw.apply_affinity(*affinity),
                        None => raw.clone(),
                    };
                    let value = &value;
                    let ordering = if *reversed {
                        constant.compare_with(value, *collation)
                    } else {
                        value.compare_with(constant, *collation)
                    };
                    out[row] = match ordering {
                        None => Truth::Null,
                        Some(ordering) => Truth::from_bool(compare_op(*op, ordering)),
                    };
                }
            }
            Self::Is {
                column,
                constant,
                not,
                collation,
            } => {
                for &row in rows {
                    let value = batch.value(*column, row).unwrap_or(&Value::Null);
                    let equal = match (value, constant) {
                        (Value::Null, Value::Null) => true,
                        (Value::Null, _) | (_, Value::Null) => false,
                        _ => value.compare_with(constant, *collation) == Some(Ordering::Equal),
                    };
                    out[row] = Truth::from_bool(equal != *not);
                }
            }
            Self::IsNull { column, not } => {
                for &row in rows {
                    let is_null = batch.value(*column, row).is_none_or(Value::is_null);
                    out[row] = Truth::from_bool(is_null != *not);
                }
            }
            Self::Between {
                column,
                low,
                high,
                low_collation,
                high_collation,
                not,
            } => {
                for &row in rows {
                    let value = batch.value(*column, row).unwrap_or(&Value::Null);
                    let at_least_low = compare_truth(value, low, BinaryOp::GtEq, *low_collation);
                    let at_most_high = compare_truth(value, high, BinaryOp::LtEq, *high_collation);
                    let result = and_truth(at_least_low, at_most_high);
                    out[row] = if *not { result.not() } else { result };
                }
            }
            Self::InList {
                column,
                values,
                not,
                collation,
            } => {
                for &row in rows {
                    let value = batch.value(*column, row).unwrap_or(&Value::Null);
                    let mut saw_null = value.is_null();
                    let mut found = false;
                    if !value.is_null() {
                        for item in values {
                            if item.is_null() {
                                saw_null = true;
                                continue;
                            }
                            if value.compare_with(item, *collation) == Some(Ordering::Equal) {
                                found = true;
                                break;
                            }
                        }
                    }
                    let result = if found {
                        Truth::True
                    } else if saw_null {
                        Truth::Null
                    } else {
                        Truth::False
                    };
                    out[row] = if *not { result.not() } else { result };
                }
            }
            Self::Like {
                column,
                pattern,
                escape,
            } => {
                for &row in rows {
                    let value = batch.value(*column, row).unwrap_or(&Value::Null);
                    let result = eval::like(value, pattern, escape.as_ref())?;
                    out[row] = Truth::from_value(&result);
                }
            }
            Self::And(parts) => {
                let mut pending: Vec<usize> = rows.to_vec();
                let mut saw_null = vec![false; batch.len()];
                for part in parts {
                    if pending.is_empty() {
                        break;
                    }
                    let mut part_out = vec![Truth::Null; batch.len()];
                    part.eval_rows(batch, layout, &pending, &mut part_out)?;
                    let mut next = Vec::with_capacity(pending.len());
                    for row in pending {
                        match part_out[row] {
                            Truth::False => out[row] = Truth::False,
                            Truth::True => next.push(row),
                            Truth::Null => {
                                saw_null[row] = true;
                                next.push(row);
                            }
                        }
                    }
                    pending = next;
                }
                for row in pending {
                    out[row] = if saw_null[row] {
                        Truth::Null
                    } else {
                        Truth::True
                    };
                }
            }
            Self::Or(parts) => {
                let mut pending: Vec<usize> = rows.to_vec();
                let mut saw_null = vec![false; batch.len()];
                for part in parts {
                    if pending.is_empty() {
                        break;
                    }
                    let mut part_out = vec![Truth::Null; batch.len()];
                    part.eval_rows(batch, layout, &pending, &mut part_out)?;
                    let mut next = Vec::with_capacity(pending.len());
                    for row in pending {
                        match part_out[row] {
                            Truth::True => out[row] = Truth::True,
                            Truth::False => next.push(row),
                            Truth::Null => {
                                saw_null[row] = true;
                                next.push(row);
                            }
                        }
                    }
                    pending = next;
                }
                for row in pending {
                    out[row] = if saw_null[row] {
                        Truth::Null
                    } else {
                        Truth::False
                    };
                }
            }
            Self::Not(inner) => {
                inner.eval_rows(batch, layout, rows, out)?;
                for &row in rows {
                    out[row] = out[row].not();
                }
            }
            Self::General(expr) => {
                for &row in rows {
                    let values = batch_row_values(batch, row);
                    let table = layout.table_row(&values);
                    let context = RowContext::new(std::slice::from_ref(&table));
                    let value = eval::eval(expr, &context)?;
                    out[row] = Truth::from_value(&value);
                }
            }
        }
        Ok(())
    }
}

fn compile(expr: &Expr, context: &RowContext<'_>) -> Predicate {
    match expr {
        Expr::Parenthesized(inner) => compile(inner, context),
        Expr::Binary {
            left,
            op: BinaryOp::And,
            right,
        } => Predicate::And(vec![compile(left, context), compile(right, context)]),
        Expr::Binary {
            left,
            op: BinaryOp::Or,
            right,
        } => Predicate::Or(vec![compile(left, context), compile(right, context)]),
        Expr::Unary {
            op: UnaryOp::Not,
            expr,
        } => Predicate::Not(Box::new(compile(expr, context))),
        Expr::Binary { left, op, right } if is_comparison(*op) => {
            compile_compare(left, *op, right, context)
                .unwrap_or_else(|| Predicate::General(expr.clone()))
        }
        Expr::Binary {
            left,
            op: BinaryOp::Is | BinaryOp::IsNot,
            right,
        } => {
            let not = matches!(
                expr,
                Expr::Binary {
                    op: BinaryOp::IsNot,
                    ..
                }
            );
            compile_is(left, right, not, context)
                .unwrap_or_else(|| Predicate::General(expr.clone()))
        }
        Expr::Between {
            expr: value,
            low,
            high,
            not,
        } => compile_between(value, low, high, *not, context)
            .unwrap_or_else(|| Predicate::General(expr.clone())),
        Expr::InList {
            expr: value,
            list,
            not,
        } => compile_in(value, list, *not, context)
            .unwrap_or_else(|| Predicate::General(expr.clone())),
        Expr::Like {
            expr: value,
            pattern,
            escape,
        } => compile_like(value, pattern, escape.as_deref(), context)
            .unwrap_or_else(|| Predicate::General(expr.clone())),
        Expr::Literal(_) => match eval::eval(expr, context) {
            Ok(value) => Predicate::Constant(Truth::from_value(&value)),
            Err(_) => Predicate::General(expr.clone()),
        },
        _ => Predicate::General(expr.clone()),
    }
}

fn compile_compare(
    left: &Expr,
    op: BinaryOp,
    right: &Expr,
    context: &RowContext<'_>,
) -> Option<Predicate> {
    let (column, constant_expr, reversed) = match (column_index(left, context), is_constant(right))
    {
        (Some(column), true) => (column, right, false),
        _ => match (column_index(right, context), is_constant(left)) {
            (Some(column), true) => (column, left, true),
            _ => return None,
        },
    };
    let constant = eval::eval(constant_expr, context).ok()?;
    let (left_affinity, right_affinity) = eval::comparison_affinities(left, right, context);
    let affinity = if reversed {
        left_affinity
    } else {
        right_affinity
    };
    let constant = eval::apply_optional_affinity(constant, affinity);
    let collation = eval::comparison_collation(left, right, context);
    let column_affinity = if reversed {
        right_affinity
    } else {
        left_affinity
    };
    Some(Predicate::Compare {
        column,
        constant,
        op,
        reversed,
        collation,
        column_affinity,
    })
}

fn compile_is(left: &Expr, right: &Expr, not: bool, context: &RowContext<'_>) -> Option<Predicate> {
    if let (Some(column), Expr::Literal(crate::sql::ast::Literal::Null)) =
        (column_index(left, context), right)
    {
        return Some(Predicate::IsNull { column, not });
    }
    if let (Expr::Literal(crate::sql::ast::Literal::Null), Some(column)) =
        (left, column_index(right, context))
    {
        return Some(Predicate::IsNull { column, not });
    }
    let (column, constant_expr, column_on_right) =
        match (column_index(left, context), is_constant(right)) {
            (Some(column), true) => (column, right, false),
            _ => match (column_index(right, context), is_constant(left)) {
                (Some(column), true) => (column, left, true),
                _ => return None,
            },
        };
    let constant = eval::eval(constant_expr, context).ok()?;
    let (left_affinity, right_affinity) = eval::comparison_affinities(left, right, context);
    let affinity = if column_on_right {
        left_affinity
    } else {
        right_affinity
    };
    Some(Predicate::Is {
        column,
        constant: eval::apply_optional_affinity(constant, affinity),
        not,
        collation: eval::comparison_collation(left, right, context),
    })
}

fn compile_between(
    value: &Expr,
    low: &Expr,
    high: &Expr,
    not: bool,
    context: &RowContext<'_>,
) -> Option<Predicate> {
    let column = column_index(value, context)?;
    if !is_constant(low) || !is_constant(high) {
        return None;
    }
    let low_value = eval::eval(low, context).ok()?;
    let high_value = eval::eval(high, context).ok()?;
    let (_, low_affinity) = eval::comparison_affinities(value, low, context);
    let (_, high_affinity) = eval::comparison_affinities(value, high, context);
    Some(Predicate::Between {
        column,
        low: eval::apply_optional_affinity(low_value, low_affinity),
        high: eval::apply_optional_affinity(high_value, high_affinity),
        low_collation: eval::comparison_collation(value, low, context),
        high_collation: eval::comparison_collation(value, high, context),
        not,
    })
}

fn compile_in(
    value: &Expr,
    list: &[Expr],
    not: bool,
    context: &RowContext<'_>,
) -> Option<Predicate> {
    let column = column_index(value, context)?;
    if !list.iter().all(is_constant) {
        return None;
    }
    let affinity = eval::expression_affinity(value, context);
    let values = list
        .iter()
        .map(|item| {
            let item = eval::eval(item, context).ok()?;
            Some(eval::apply_optional_affinity(item, affinity))
        })
        .collect::<Option<Vec<_>>>()?;
    Some(Predicate::InList {
        column,
        values,
        not,
        collation: eval::lhs_collation(value, context),
    })
}

fn compile_like(
    value: &Expr,
    pattern: &Expr,
    escape: Option<&Expr>,
    context: &RowContext<'_>,
) -> Option<Predicate> {
    let column = column_index(value, context)?;
    if !is_constant(pattern) || escape.is_some_and(|escape| !is_constant(escape)) {
        return None;
    }
    Some(Predicate::Like {
        column,
        pattern: eval::eval(pattern, context).ok()?,
        escape: escape
            .map(|escape| eval::eval(escape, context))
            .transpose()
            .ok()?,
    })
}

/// Whether an expression can be evaluated once, with no row values.
fn is_constant(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(_) | Expr::TriggerValue { .. } | Expr::Parameter(_) => true,
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => is_constant(expr),
        Expr::Binary { left, right, .. } => is_constant(left) && is_constant(right),
        Expr::Between {
            expr, low, high, ..
        } => is_constant(expr) && is_constant(low) && is_constant(high),
        Expr::InList { expr, list, .. } => is_constant(expr) && list.iter().all(is_constant),
        Expr::Function { args, .. } => args.iter().all(is_constant),
        Expr::Like {
            expr,
            pattern,
            escape,
        } => is_constant(expr) && is_constant(pattern) && escape.as_deref().is_none_or(is_constant),
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            base.as_deref().is_none_or(is_constant)
                && whens
                    .iter()
                    .all(|(when, then)| is_constant(when) && is_constant(then))
                && else_expr.as_deref().is_none_or(is_constant)
        }
        Expr::Filter { function, filter } => is_constant(function) && is_constant(filter),
        Expr::Column { .. }
        | Expr::InTable { .. }
        | Expr::Row(_)
        | Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::InSubquery { .. }
        | Expr::Raise { .. }
        | Expr::Window { .. } => false,
    }
}

/// The column index of a direct column reference.
fn column_index(expr: &Expr, context: &RowContext<'_>) -> Option<usize> {
    let Expr::Column { table, name } = expr else {
        return None;
    };
    let source = match table {
        Some(qualifier) => context
            .tables
            .iter()
            .find(|source| source.name.eq_ignore_ascii_case(qualifier))?,
        None => context.tables.first()?,
    };
    source
        .columns
        .iter()
        .position(|column| column.eq_ignore_ascii_case(name))
}

fn is_comparison(op: BinaryOp) -> bool {
    matches!(
        op,
        BinaryOp::Eq
            | BinaryOp::NotEq
            | BinaryOp::Lt
            | BinaryOp::LtEq
            | BinaryOp::Gt
            | BinaryOp::GtEq
    )
}

fn compare_op(op: BinaryOp, ordering: Ordering) -> bool {
    match op {
        BinaryOp::Eq => ordering == Ordering::Equal,
        BinaryOp::NotEq => ordering != Ordering::Equal,
        BinaryOp::Lt => ordering == Ordering::Less,
        BinaryOp::LtEq => ordering != Ordering::Greater,
        BinaryOp::Gt => ordering == Ordering::Greater,
        BinaryOp::GtEq => ordering != Ordering::Less,
        _ => false,
    }
}

fn compare_truth(left: &Value, right: &Value, op: BinaryOp, collation: Collation) -> Truth {
    match left.compare_with(right, collation) {
        None => Truth::Null,
        Some(ordering) => Truth::from_bool(compare_op(op, ordering)),
    }
}

fn and_truth(left: Truth, right: Truth) -> Truth {
    match (left, right) {
        (Truth::False, _) | (_, Truth::False) => Truth::False,
        (Truth::Null, _) | (_, Truth::Null) => Truth::Null,
        (Truth::True, Truth::True) => Truth::True,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        exec::vector::batch_row_values,
        sql::{ast::Statement, parser},
        storage::record::Affinity,
    };

    fn layout() -> ColumnLayout {
        ColumnLayout {
            table: "t".to_owned(),
            columns: vec!["a".into(), "b".into(), "c".into()],
            collations: vec![Collation::Binary, Collation::NoCase, Collation::Binary],
            affinities: vec![Affinity::Integer, Affinity::Text, Affinity::Real],
            has_rowid: true,
        }
    }

    fn batch() -> Batch {
        Batch::from_rows(&[
            vec![
                Value::Integer(1),
                Value::Text("abc".into()),
                Value::Real(1.5),
            ],
            vec![
                Value::Integer(2),
                Value::Text("ABC".into()),
                Value::Real(2.0),
            ],
            vec![Value::Null, Value::Text("xyz".into()), Value::Null],
            vec![Value::Integer(10), Value::Null, Value::Integer(3)],
            vec![
                Value::Integer(3),
                Value::Text("a_c".into()),
                Value::Real(-1.0),
            ],
        ])
    }

    fn parse_filter(sql: &str) -> Expr {
        let statement = parser::parse_statement(&format!("SELECT * FROM t WHERE {sql}")).unwrap();
        let Statement::Select(select) = statement else {
            panic!("expected a select");
        };
        select.filter.unwrap()
    }

    fn eval_truth(expr: &Expr, batch: &Batch, layout: &ColumnLayout, row: usize) -> Truth {
        let values = batch_row_values(batch, row);
        let table = layout.table_row(&values);
        let context = RowContext::new(std::slice::from_ref(&table));
        Truth::from_value(&eval::eval(expr, &context).unwrap())
    }

    #[test]
    fn kernels_match_eval() {
        let layout = layout();
        let batch = batch();
        let corpus = [
            "a = 1",
            "a > 1",
            "1 < a",
            "a <> 2",
            "a = '2'",
            "b = 2",
            "b = 'abc'",
            "c = 1",
            "c = '1'",
            "a BETWEEN 1 AND 3",
            "a NOT BETWEEN 1 AND 3",
            "b BETWEEN 'a' AND 'b'",
            "a IN (1, 2, NULL)",
            "a NOT IN (1, 2)",
            "b IN ('abc', 'nope')",
            "a IS NULL",
            "a IS NOT NULL",
            "a IS 1",
            "a IS NOT 1",
            "a IS '1'",
            "b IS 'abc'",
            "a IS NULL AND b IS NOT NULL",
            "b LIKE 'a%'",
            "b NOT LIKE 'a%'",
            "b LIKE 'a_c'",
            "a = 1 AND b = 'abc'",
            "a = 1 OR b = 'xyz'",
            "NOT (a = 1)",
            "a = 1 AND (b = 'abc' OR c > 1)",
            "a + 1 > 2",
            "coalesce(a, 0) = 0",
            "a = 1 AND 1 = 1",
        ];
        for sql in corpus {
            let expr = parse_filter(sql);
            let compiled = Filter::compile(&expr, &layout);
            let actual = compiled.evaluate(&batch, &layout).unwrap();
            let expected: Vec<Truth> = (0..batch.len())
                .map(|row| eval_truth(&expr, &batch, &layout, row))
                .collect();
            assert_eq!(actual, expected, "mismatch for {sql}");
        }
    }

    #[test]
    fn where_keeps_only_true() {
        let layout = layout();
        let batch = batch();
        let compiled = Filter::compile(&parse_filter("a > 1"), &layout);
        let filtered = compiled.apply(&batch, &layout).unwrap();
        assert_eq!(
            filtered.rows(),
            vec![
                vec![
                    Value::Integer(2),
                    Value::Text("ABC".into()),
                    Value::Real(2.0)
                ],
                vec![Value::Integer(10), Value::Null, Value::Integer(3)],
                vec![
                    Value::Integer(3),
                    Value::Text("a_c".into()),
                    Value::Real(-1.0)
                ],
            ]
        );
    }

    #[test]
    fn null_rows_are_dropped_by_and() {
        let layout = layout();
        let batch = batch();
        // Row 2 has NULL a: `a = 1` is NULL there and AND keeps it undecided,
        // but the result is still not TRUE, so WHERE drops it.
        let compiled = Filter::compile(&parse_filter("a = 1 AND b IS NOT NULL"), &layout);
        let truth = compiled.evaluate(&batch, &layout).unwrap();
        assert_eq!(truth[0], Truth::True);
        assert_eq!(truth[2], Truth::Null);
        let filtered = compiled.apply(&batch, &layout).unwrap();
        assert_eq!(filtered.len(), 1);
    }

    #[test]
    fn and_short_circuits_decided_rows() {
        let layout = layout();
        let batch = Batch::from_rows(&[
            vec![Value::Integer(2), Value::Null, Value::Null],
            vec![Value::Integer(3), Value::Null, Value::Null],
        ]);
        // `abs(i64::MIN)` overflows and would be an error if it ran, but the
        // first conjunct is already FALSE for every row.
        let expr = parse_filter("a = 1 AND abs(-9223372036854775807 - 1) = 0");
        let compiled = Filter::compile(&expr, &layout);
        assert_eq!(
            compiled.evaluate(&batch, &layout).unwrap(),
            vec![Truth::False, Truth::False]
        );
    }

    #[test]
    fn selection_is_preserved() {
        let layout = layout();
        let batch = batch().filter(&[false, true, true, false, true]);
        let compiled = Filter::compile(&parse_filter("a IS NOT NULL"), &layout);
        let filtered = compiled.apply(&batch, &layout).unwrap();
        assert_eq!(
            filtered.rows(),
            vec![
                vec![
                    Value::Integer(2),
                    Value::Text("ABC".into()),
                    Value::Real(2.0)
                ],
                vec![
                    Value::Integer(3),
                    Value::Text("a_c".into()),
                    Value::Real(-1.0)
                ],
            ]
        );
    }
}
