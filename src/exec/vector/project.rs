//! Projection: evaluates the select list over a batch.

use crate::{
    error::Result,
    exec::{
        batch::Batch,
        eval::{self, RowContext, TableRow},
        vector::{ColumnLayout, batch_row_values_into},
    },
    sql::ast::{BinaryOp, Expr, Literal},
    storage::record::{Affinity, Collation, Value, current_text_encoding},
};

/// Evaluates one expression per output column for every row.
#[derive(Debug, Clone)]
pub struct Project {
    expressions: Vec<Expr>,
}

impl Project {
    /// Creates a projection. Wildcards must already be expanded.
    #[must_use]
    pub fn new(expressions: Vec<Expr>) -> Self {
        Self { expressions }
    }

    /// Number of output columns.
    #[must_use]
    pub fn width(&self) -> usize {
        self.expressions.len()
    }

    /// Projects a batch.
    #[allow(clippy::too_many_lines)]
    pub fn apply(&self, batch: &Batch, layout: &ColumnLayout) -> Result<Batch> {
        if let [expression] = self.expressions.as_slice() {
            if let Some(index) = direct_column_index(expression, layout)
                && index < batch.width()
            {
                return Ok(batch.project_columns(&[index]));
            }
        }
        if !self.expressions.is_empty() {
            let mut indices = Vec::with_capacity(self.expressions.len());
            let mut all_direct = true;
            for expression in &self.expressions {
                match direct_column_index(expression, layout) {
                    Some(index) if index < batch.width() => indices.push(index),
                    _ => {
                        all_direct = false;
                        break;
                    }
                }
            }
            if all_direct {
                return Ok(batch.project_columns(&indices));
            }
        }
        let direct: Vec<Option<usize>> = self
            .expressions
            .iter()
            .map(|expression| direct_column_index(expression, layout))
            .collect();

        let mut needed = Vec::new();
        let mut all_columns = false;
        for (expression, index) in self.expressions.iter().zip(&direct) {
            if index.is_none() {
                collect_needed_columns(expression, layout, &mut needed, &mut all_columns);
            }
        }
        if all_columns {
            needed.clear();
        } else {
            needed.sort_unstable();
            needed.dedup();
        }

        let selection = batch.selection();
        let direct_columns: Vec<Option<&[Value]>> = direct
            .iter()
            .map(|index| index.and_then(|index| batch.physical_column(index)))
            .collect();
        let fast: Vec<FastExpr<'_>> = self
            .expressions
            .iter()
            .zip(&direct)
            .map(|(expression, index)| {
                if index.is_none() {
                    FastExpr::compile(expression, layout, batch)
                } else {
                    FastExpr::Eval
                }
            })
            .collect();
        let mut columns: Vec<Vec<Value>> = (0..self.expressions.len())
            .map(|_| Vec::with_capacity(batch.len()))
            .collect();
        let encoding = current_text_encoding();

        if all_columns {
            let mut values = Vec::with_capacity(batch.width());
            for (logical, &selected) in selection.iter().enumerate() {
                batch_row_values_into(batch, logical, &mut values);
                let table = table_row(
                    layout,
                    &layout.columns,
                    &values,
                    &layout.collations,
                    &layout.affinities,
                );
                project_row(
                    self,
                    &direct,
                    &direct_columns,
                    &fast,
                    selected as usize,
                    &mut columns,
                    &table,
                    encoding,
                )?;
            }
        } else if needed.is_empty() {
            for &selected in selection {
                let table = table_row(layout, &[], &[], &[], &[]);
                project_row(
                    self,
                    &direct,
                    &direct_columns,
                    &fast,
                    selected as usize,
                    &mut columns,
                    &table,
                    encoding,
                )?;
            }
        } else if needed.len() == 1 {
            let index = needed[0];
            let table_columns = std::slice::from_ref(&layout.columns[index]);
            let collations: &[Collation] = layout
                .collations
                .get(index)
                .map_or(&[], std::slice::from_ref);
            let affinities: &[Affinity] = layout
                .affinities
                .get(index)
                .map_or(&[], std::slice::from_ref);
            let source = if index < batch.width() {
                batch.physical_column(index)
            } else {
                None
            };
            let null = Value::Null;
            for &selected in selection {
                let physical = selected as usize;
                let value = source
                    .and_then(|column| column.get(physical))
                    .unwrap_or(&null);
                let table = table_row(
                    layout,
                    table_columns,
                    std::slice::from_ref(value),
                    collations,
                    affinities,
                );
                project_row(
                    self,
                    &direct,
                    &direct_columns,
                    &fast,
                    physical,
                    &mut columns,
                    &table,
                    encoding,
                )?;
            }
        } else if layout.collations.len() == layout.columns.len()
            && layout.affinities.len() == layout.columns.len()
        {
            let table_columns: Vec<String> = needed
                .iter()
                .map(|&index| layout.columns[index].clone())
                .collect();
            let collations: Vec<_> = needed
                .iter()
                .map(|&index| layout.collations[index])
                .collect();
            let affinities: Vec<_> = needed
                .iter()
                .map(|&index| layout.affinities[index])
                .collect();
            let sources: Vec<Option<&[Value]>> = needed
                .iter()
                .map(|&index| {
                    if index < batch.width() {
                        batch.physical_column(index)
                    } else {
                        None
                    }
                })
                .collect();
            let mut values = vec![Value::Null; needed.len()];
            for &selected in selection {
                let physical = selected as usize;
                for (slot, source) in sources.iter().enumerate() {
                    if let Some(column) = source {
                        values[slot] = column.get(physical).cloned().unwrap_or(Value::Null);
                    }
                }
                let table = table_row(layout, &table_columns, &values, &collations, &affinities);
                project_row(
                    self,
                    &direct,
                    &direct_columns,
                    &fast,
                    physical,
                    &mut columns,
                    &table,
                    encoding,
                )?;
            }
        } else {
            let mut values = vec![Value::Null; batch.width()];
            for (logical, &selected) in selection.iter().enumerate() {
                for &index in &needed {
                    if let Some(slot) = values.get_mut(index) {
                        *slot = batch.value(index, logical).cloned().unwrap_or(Value::Null);
                    }
                }
                let table = table_row(
                    layout,
                    &layout.columns,
                    &values,
                    &layout.collations,
                    &layout.affinities,
                );
                project_row(
                    self,
                    &direct,
                    &direct_columns,
                    &fast,
                    selected as usize,
                    &mut columns,
                    &table,
                    encoding,
                )?;
            }
        }
        Ok(Batch::from_columns(columns))
    }

    /// Projects an owned batch.
    ///
    /// Behaves exactly like [`Project::apply`], but direct-column projections
    /// consume the batch so the selected column buffers stay uniquely owned.
    /// A subsequent [`Batch::into_rows`] or [`Batch::into_rows_into`] can then
    /// move cell values out instead of cloning them.
    pub fn apply_owned(&self, batch: Batch, layout: &ColumnLayout) -> Result<Batch> {
        if let [expression] = self.expressions.as_slice() {
            if let Some(index) = direct_column_index(expression, layout)
                && index < batch.width()
            {
                return Ok(batch.into_project_columns(&[index]));
            }
        }
        if !self.expressions.is_empty() {
            let mut indices = Vec::with_capacity(self.expressions.len());
            let mut all_direct = true;
            for expression in &self.expressions {
                match direct_column_index(expression, layout) {
                    Some(index) if index < batch.width() => indices.push(index),
                    _ => {
                        all_direct = false;
                        break;
                    }
                }
            }
            if all_direct {
                return Ok(batch.into_project_columns(&indices));
            }
        }
        self.apply(&batch, layout)
    }
}

/// Builds the evaluation view of one row.
fn table_row<'a>(
    layout: &'a ColumnLayout,
    columns: &'a [String],
    values: &'a [Value],
    collations: &'a [Collation],
    affinities: &'a [Affinity],
) -> TableRow<'a> {
    TableRow {
        name: &layout.table,
        columns,
        values,
        collations,
        affinities,
        rowid: None,
        has_rowid: false,
        hidden: &[],
        merged: Vec::new(),
        aux: None,
    }
}

/// Evaluates every output expression for one row and appends to the columns.
#[allow(clippy::too_many_arguments)]
#[inline]
fn project_row(
    project: &Project,
    direct: &[Option<usize>],
    direct_columns: &[Option<&[Value]>],
    fast: &[FastExpr<'_>],
    physical: usize,
    columns: &mut [Vec<Value>],
    table: &TableRow<'_>,
    encoding: crate::storage::pager::TextEncoding,
) -> Result<()> {
    let context = RowContext::with_encoding(std::slice::from_ref(table), encoding);
    for (output, expression) in project.expressions.iter().enumerate() {
        let value = if direct[output].is_some() {
            direct_columns[output]
                .and_then(|column| column.get(physical))
                .cloned()
                .unwrap_or(Value::Null)
        } else if let Some(value) = fast[output].eval(physical) {
            value
        } else {
            eval::eval(expression, &context)?
        };
        columns[output].push(value);
    }
    Ok(())
}

/// A simple operand whose value can be read straight from the batch.
enum FastOperand<'a> {
    /// A layout column and its physical column, or `None` when the batch
    /// does not have that column (which evaluates as NULL).
    Column(Option<&'a [Value]>),
    /// An integer literal.
    Integer(i64),
}

/// An expression shape evaluated without the generic evaluator.
///
/// Only plain integer arithmetic is handled; anything else, including a
/// column value that is not an integer, falls back to [`eval::eval`].
enum FastExpr<'a> {
    Eval,
    Arithmetic {
        left: FastOperand<'a>,
        op: BinaryOp,
        right: FastOperand<'a>,
    },
}

impl<'a> FastExpr<'a> {
    fn compile(expression: &Expr, layout: &ColumnLayout, batch: &'a Batch) -> Self {
        let expression = strip_parentheses(expression);
        let Expr::Binary { left, op, right } = expression else {
            return Self::Eval;
        };
        if !matches!(
            op,
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Rem
        ) {
            return Self::Eval;
        }
        let (Some(left), Some(right)) = (
            FastOperand::compile(left, layout, batch),
            FastOperand::compile(right, layout, batch),
        ) else {
            return Self::Eval;
        };
        Self::Arithmetic {
            left,
            op: *op,
            right,
        }
    }

    fn eval(&self, physical: usize) -> Option<Value> {
        match self {
            Self::Eval => None,
            Self::Arithmetic { left, op, right } => {
                let left = left.integer(physical)?;
                let right = right.integer(physical)?;
                let (IntOperand::Integer(left), IntOperand::Integer(right)) = (left, right) else {
                    return Some(Value::Null);
                };
                arithmetic(*op, left, right)
            }
        }
    }
}

/// The integer value of an operand, or NULL when the cell is NULL or absent.
enum IntOperand {
    Null,
    Integer(i64),
}

impl<'a> FastOperand<'a> {
    fn compile(expression: &Expr, layout: &ColumnLayout, batch: &'a Batch) -> Option<Self> {
        let expression = strip_parentheses(expression);
        match expression {
            Expr::Column { .. } => {
                let index = direct_column_index(expression, layout)?;
                let column = if index < batch.width() {
                    batch.physical_column(index)
                } else {
                    None
                };
                Some(Self::Column(column))
            }
            Expr::Literal(Literal::Integer(value)) => Some(Self::Integer(*value)),
            _ => None,
        }
    }

    /// The operand as an integer, or `None` when it must fall back to eval.
    fn integer(&self, physical: usize) -> Option<IntOperand> {
        match self {
            Self::Column(None) => Some(IntOperand::Null),
            Self::Column(Some(column)) => match column.get(physical) {
                Some(Value::Integer(value)) => Some(IntOperand::Integer(*value)),
                Some(Value::Null) | None => Some(IntOperand::Null),
                _ => None,
            },
            Self::Integer(value) => Some(IntOperand::Integer(*value)),
        }
    }
}

/// Integer arithmetic matching [`eval::eval`].
fn arithmetic(op: BinaryOp, left: i64, right: i64) -> Option<Value> {
    if op == BinaryOp::Rem {
        if right == 0 {
            return Some(Value::Null);
        }
        return Some(Value::Integer(left.wrapping_rem(right)));
    }
    if op == BinaryOp::Div && right == 0 {
        return Some(Value::Null);
    }
    let integer = match op {
        BinaryOp::Add => left.checked_add(right),
        BinaryOp::Sub => left.checked_sub(right),
        BinaryOp::Mul => left.checked_mul(right),
        BinaryOp::Div => left.checked_div(right),
        _ => return None,
    };
    Some(if let Some(value) = integer {
        Value::Integer(value)
    } else {
        let real = match op {
            BinaryOp::Add => left as f64 + right as f64,
            BinaryOp::Sub => left as f64 - right as f64,
            BinaryOp::Mul => left as f64 * right as f64,
            BinaryOp::Div => left as f64 / right as f64,
            _ => return None,
        };
        if real.is_nan() {
            Value::Null
        } else {
            Value::Real(real)
        }
    })
}

fn strip_parentheses(mut expression: &Expr) -> &Expr {
    while let Expr::Parenthesized(inner) = expression {
        expression = inner;
    }
    expression
}

/// Collects the layout columns an expression may read.
///
/// Sets `all_columns` when the expression cannot be resolved to plain layout
/// columns, so the caller materializes the whole row.
fn collect_needed_columns(
    expression: &Expr,
    layout: &ColumnLayout,
    needed: &mut Vec<usize>,
    all_columns: &mut bool,
) {
    if *all_columns {
        return;
    }
    match expression {
        Expr::Column { .. } => match direct_column_index(expression, layout) {
            Some(index) => needed.push(index),
            None => *all_columns = true,
        },
        Expr::Literal(_) | Expr::Parameter(_) | Expr::TriggerValue { .. } => {}
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => {
            collect_needed_columns(expr, layout, needed, all_columns);
        }
        Expr::Binary { left, right, .. } => {
            collect_needed_columns(left, layout, needed, all_columns);
            collect_needed_columns(right, layout, needed, all_columns);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_needed_columns(expr, layout, needed, all_columns);
            collect_needed_columns(low, layout, needed, all_columns);
            collect_needed_columns(high, layout, needed, all_columns);
        }
        Expr::InList { expr, list, .. } => {
            collect_needed_columns(expr, layout, needed, all_columns);
            for item in list {
                collect_needed_columns(item, layout, needed, all_columns);
            }
        }
        Expr::Function { args, order_by, .. } => {
            for arg in args {
                collect_needed_columns(arg, layout, needed, all_columns);
            }
            for term in order_by {
                collect_needed_columns(&term.expr, layout, needed, all_columns);
            }
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            collect_needed_columns(expr, layout, needed, all_columns);
            collect_needed_columns(pattern, layout, needed, all_columns);
            if let Some(escape) = escape {
                collect_needed_columns(escape, layout, needed, all_columns);
            }
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            if let Some(base) = base {
                collect_needed_columns(base, layout, needed, all_columns);
            }
            for (when, then) in whens {
                collect_needed_columns(when, layout, needed, all_columns);
                collect_needed_columns(then, layout, needed, all_columns);
            }
            if let Some(else_expr) = else_expr {
                collect_needed_columns(else_expr, layout, needed, all_columns);
            }
        }
        Expr::Raise { message, .. } => {
            if let Some(message) = message {
                collect_needed_columns(message, layout, needed, all_columns);
            }
        }
        Expr::Filter { function, filter } => {
            collect_needed_columns(function, layout, needed, all_columns);
            collect_needed_columns(filter, layout, needed, all_columns);
        }
        Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::InSubquery { .. }
        | Expr::InTable { .. }
        | Expr::Row(_)
        | Expr::Window { .. } => *all_columns = true,
    }
}

/// The batch column index of a direct, visible column reference, if any.
fn direct_column_index(expression: &Expr, layout: &ColumnLayout) -> Option<usize> {
    let mut expression = expression;
    while let Expr::Parenthesized(inner) = expression {
        expression = inner;
    }
    let Expr::Column { table, name } = expression else {
        return None;
    };
    if let Some(qualifier) = table
        && !qualifier.eq_ignore_ascii_case(&layout.table)
    {
        return None;
    }
    layout
        .columns
        .iter()
        .position(|column| column.eq_ignore_ascii_case(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        sql::ast::{BinaryOp, Literal},
        storage::record::{Affinity, Collation},
    };

    fn layout() -> ColumnLayout {
        ColumnLayout {
            table: "t".to_owned(),
            columns: vec!["a".into(), "b".into(), "c".into()],
            collations: vec![Collation::Binary; 3],
            affinities: vec![Affinity::Integer, Affinity::Text, Affinity::Text],
            has_rowid: false,
        }
    }

    fn batch() -> Batch {
        Batch::from_rows(&[
            vec![
                Value::Integer(1),
                Value::Text("x".into()),
                Value::Text("hi".into()),
            ],
            vec![
                Value::Integer(2),
                Value::Text("y".into()),
                Value::Text("there".into()),
            ],
            vec![
                Value::Integer(3),
                Value::Text("z".into()),
                Value::Text("ok".into()),
            ],
        ])
    }

    fn column(name: &str) -> Expr {
        Expr::Column {
            table: None,
            name: name.to_owned(),
        }
    }

    #[test]
    fn mixed_projection_keeps_direct_and_evaluated_columns_in_order() {
        let project = Project::new(vec![
            Expr::Binary {
                left: Box::new(column("a")),
                op: BinaryOp::Add,
                right: Box::new(Expr::Literal(Literal::Integer(1))),
            },
            column("b"),
            Expr::Function {
                name: "upper".to_owned(),
                args: vec![column("c")],
                distinct: false,
                order_by: Vec::new(),
            },
        ]);
        let output = project.apply(&batch(), &layout()).unwrap();
        assert_eq!(
            output.rows(),
            vec![
                vec![
                    Value::Integer(2),
                    Value::Text("x".into()),
                    Value::Text("HI".into()),
                ],
                vec![
                    Value::Integer(3),
                    Value::Text("y".into()),
                    Value::Text("THERE".into()),
                ],
                vec![
                    Value::Integer(4),
                    Value::Text("z".into()),
                    Value::Text("OK".into()),
                ],
            ]
        );
    }

    #[test]
    fn direct_projection_shares_the_source_columns() {
        let batch = batch();
        let project = Project::new(vec![column("c"), column("a")]);
        let output = project.apply(&batch, &layout()).unwrap();
        assert_eq!(output.physical_column(0), batch.physical_column(2));
        assert_eq!(output.physical_column(1), batch.physical_column(0));
        assert_eq!(
            output.rows(),
            vec![
                vec![Value::Text("hi".into()), Value::Integer(1)],
                vec![Value::Text("there".into()), Value::Integer(2)],
                vec![Value::Text("ok".into()), Value::Integer(3)],
            ]
        );
    }

    #[test]
    fn apply_owned_direct_projection_matches_apply_with_order_and_duplicates() {
        let project = Project::new(vec![column("c"), column("a"), column("c")]);
        let borrowed = project.apply(&batch(), &layout()).unwrap();
        let owned = project.apply_owned(batch(), &layout()).unwrap();
        assert_eq!(owned.rows(), borrowed.rows());
        assert_eq!(owned.selection(), borrowed.selection());
        assert_eq!(owned.physical_len(), borrowed.physical_len());
        assert_eq!(
            owned.rows(),
            vec![
                vec![
                    Value::Text("hi".into()),
                    Value::Integer(1),
                    Value::Text("hi".into()),
                ],
                vec![
                    Value::Text("there".into()),
                    Value::Integer(2),
                    Value::Text("there".into()),
                ],
                vec![
                    Value::Text("ok".into()),
                    Value::Integer(3),
                    Value::Text("ok".into()),
                ],
            ]
        );
        assert_eq!(owned.into_rows(), borrowed.rows());
    }

    #[test]
    fn apply_owned_preserves_selection_for_direct_projection() {
        let batch = batch().filter(&[false, true, true]).take(&[0, 1]);
        let project = Project::new(vec![column("b"), column("a")]);
        let borrowed = project.apply(&batch, &layout()).unwrap();
        let owned = project.apply_owned(batch, &layout()).unwrap();
        assert_eq!(owned.selection(), &[1, 2]);
        assert_eq!(owned.physical_len(), 3);
        assert_eq!(owned.rows(), borrowed.rows());
        assert_eq!(
            owned.rows(),
            vec![
                vec![Value::Text("y".into()), Value::Integer(2)],
                vec![Value::Text("z".into()), Value::Integer(3)],
            ]
        );
    }

    #[test]
    fn apply_owned_matches_apply_for_mixed_expressions() {
        let project = Project::new(vec![
            Expr::Binary {
                left: Box::new(column("a")),
                op: BinaryOp::Add,
                right: Box::new(Expr::Literal(Literal::Integer(1))),
            },
            column("b"),
            Expr::Function {
                name: "upper".to_owned(),
                args: vec![column("c")],
                distinct: false,
                order_by: Vec::new(),
            },
        ]);
        let borrowed = project.apply(&batch(), &layout()).unwrap();
        let owned = project.apply_owned(batch(), &layout()).unwrap();
        assert_eq!(owned, borrowed);
        assert_eq!(
            owned.rows(),
            vec![
                vec![
                    Value::Integer(2),
                    Value::Text("x".into()),
                    Value::Text("HI".into()),
                ],
                vec![
                    Value::Integer(3),
                    Value::Text("y".into()),
                    Value::Text("THERE".into()),
                ],
                vec![
                    Value::Integer(4),
                    Value::Text("z".into()),
                    Value::Text("OK".into()),
                ],
            ]
        );
        assert_eq!(owned.into_rows().len(), 3);
    }

    #[test]
    fn apply_owned_matches_apply_for_empty_expressions_and_zero_width_batches() {
        let empty_project = Project::new(Vec::new());
        let borrowed = empty_project.apply(&batch(), &layout()).unwrap();
        let owned = empty_project.apply_owned(batch(), &layout()).unwrap();
        assert_eq!(owned, borrowed);
        assert_eq!(owned.width(), 0);
        assert!(owned.is_empty());

        let zero_width = Batch::from_rows(&[vec![], vec![]]);
        let project = Project::new(vec![column("a")]);
        let borrowed = project.apply(&zero_width, &layout()).unwrap();
        let owned = project.apply_owned(zero_width, &layout()).unwrap();
        assert_eq!(owned, borrowed);
        assert_eq!(owned.rows(), vec![vec![Value::Null], vec![Value::Null]]);
    }

    #[test]
    fn apply_owned_matches_apply_for_empty_batch_and_out_of_range_columns() {
        let empty = Batch::from_rows(&[]);
        let project = Project::new(vec![column("a")]);
        let borrowed = project.apply(&empty, &layout()).unwrap();
        let owned = project.apply_owned(empty, &layout()).unwrap();
        assert_eq!(owned, borrowed);

        let narrow = Batch::from_rows(&[vec![Value::Integer(1)], vec![Value::Integer(2)]]);
        let out_of_range = Project::new(vec![column("c"), column("a")]);
        let borrowed = out_of_range.apply(&narrow, &layout()).unwrap();
        let owned = out_of_range.apply_owned(narrow, &layout()).unwrap();
        assert_eq!(owned, borrowed);
        assert_eq!(
            owned.rows(),
            vec![
                vec![Value::Null, Value::Integer(1)],
                vec![Value::Null, Value::Integer(2)],
            ]
        );
    }

    fn eval_rows(expression: &Expr, layout: &ColumnLayout, rows: &[Vec<Value>]) -> Vec<Vec<Value>> {
        let encoding = current_text_encoding();
        rows.iter()
            .map(|row| {
                let table = TableRow {
                    name: &layout.table,
                    columns: &layout.columns,
                    values: row,
                    collations: &layout.collations,
                    affinities: &layout.affinities,
                    rowid: None,
                    has_rowid: false,
                    hidden: &[],
                    merged: Vec::new(),
                    aux: None,
                };
                let context = RowContext::with_encoding(std::slice::from_ref(&table), encoding);
                vec![eval::eval(expression, &context).unwrap()]
            })
            .collect()
    }

    #[test]
    fn mixed_integer_arithmetic_matches_eval_for_all_operators() {
        let layout = layout();
        let rows = vec![
            vec![
                Value::Integer(7),
                Value::Integer(2),
                Value::Text("a".into()),
            ],
            vec![
                Value::Integer(-7),
                Value::Integer(2),
                Value::Text("b".into()),
            ],
            vec![
                Value::Integer(i64::MAX),
                Value::Integer(1),
                Value::Text("c".into()),
            ],
            vec![
                Value::Integer(1),
                Value::Integer(0),
                Value::Text("d".into()),
            ],
            vec![
                Value::Integer(i64::MIN),
                Value::Integer(-1),
                Value::Text("e".into()),
            ],
        ];
        let batch = Batch::from_rows(&rows);
        for op in [
            BinaryOp::Add,
            BinaryOp::Sub,
            BinaryOp::Mul,
            BinaryOp::Div,
            BinaryOp::Rem,
        ] {
            let expression = Expr::Binary {
                left: Box::new(column("a")),
                op,
                right: Box::new(column("b")),
            };
            let output = Project::new(vec![expression.clone()])
                .apply(&batch, &layout)
                .unwrap();
            assert_eq!(output.rows(), eval_rows(&expression, &layout, &rows));
        }
    }

    #[test]
    fn mixed_integer_arithmetic_falls_back_for_non_integer_values() {
        let layout = layout();
        let rows = vec![
            vec![
                Value::Integer(5),
                Value::Integer(1),
                Value::Text("a".into()),
            ],
            vec![
                Value::Text("12".into()),
                Value::Integer(1),
                Value::Text("b".into()),
            ],
            vec![Value::Real(1.5), Value::Integer(1), Value::Text("c".into())],
            vec![Value::Null, Value::Integer(1), Value::Text("d".into())],
            vec![
                Value::Text("abc".into()),
                Value::Integer(1),
                Value::Text("e".into()),
            ],
        ];
        let batch = Batch::from_rows(&rows);
        for expression in [
            Expr::Binary {
                left: Box::new(column("a")),
                op: BinaryOp::Add,
                right: Box::new(Expr::Literal(Literal::Integer(1))),
            },
            Expr::Binary {
                left: Box::new(Expr::Literal(Literal::Integer(10))),
                op: BinaryOp::Sub,
                right: Box::new(column("a")),
            },
            Expr::Binary {
                left: Box::new(column("a")),
                op: BinaryOp::Div,
                right: Box::new(column("b")),
            },
        ] {
            let output = Project::new(vec![expression.clone()])
                .apply(&batch, &layout)
                .unwrap();
            assert_eq!(output.rows(), eval_rows(&expression, &layout, &rows));
        }
    }

    #[test]
    fn mixed_projection_preserves_selection_for_borrowed_and_fast_columns() {
        let batch = Batch::from_rows(&[
            vec![Value::Integer(1), Value::Text("a".into())],
            vec![Value::Integer(2), Value::Text("b".into())],
            vec![Value::Integer(3), Value::Text("c".into())],
        ])
        .filter(&[true, true, true])
        .take(&[0, 2]);
        let project = Project::new(vec![
            Expr::Binary {
                left: Box::new(column("a")),
                op: BinaryOp::Add,
                right: Box::new(Expr::Literal(Literal::Integer(1))),
            },
            column("b"),
        ]);
        let output = project.apply(&batch, &layout()).unwrap();
        assert_eq!(
            output.rows(),
            vec![
                vec![Value::Integer(2), Value::Text("a".into())],
                vec![Value::Integer(4), Value::Text("c".into())],
            ]
        );
        let expected = vec![
            vec![Value::Integer(2), Value::Text("a".into())],
            vec![Value::Integer(4), Value::Text("c".into())],
        ];
        let owned = project.apply_owned(batch, &layout()).unwrap();
        assert_eq!(owned.rows(), expected);
        assert_eq!(owned.into_rows(), expected);
    }

    #[test]
    fn mixed_projection_preserves_collation_and_affinity_for_subset_of_columns() {
        let layout = ColumnLayout {
            table: "t".to_owned(),
            columns: vec!["a".into(), "b".into(), "c".into()],
            collations: vec![Collation::Binary, Collation::NoCase, Collation::Binary],
            affinities: vec![Affinity::Integer, Affinity::Text, Affinity::Blob],
            has_rowid: false,
        };
        let batch = Batch::from_rows(&[
            vec![
                Value::Integer(1),
                Value::Text("10".into()),
                Value::Text("x".into()),
            ],
            vec![
                Value::Integer(2),
                Value::Text("abc".into()),
                Value::Text("y".into()),
            ],
            vec![
                Value::Integer(3),
                Value::Text("ABC".into()),
                Value::Text("z".into()),
            ],
        ]);
        let no_case = Expr::Binary {
            left: Box::new(column("b")),
            op: BinaryOp::Eq,
            right: Box::new(Expr::Literal(Literal::Text("ABC".into()))),
        };
        let text_affinity = Expr::Binary {
            left: Box::new(column("b")),
            op: BinaryOp::Eq,
            right: Box::new(Expr::Literal(Literal::Integer(10))),
        };
        let add = Expr::Binary {
            left: Box::new(column("a")),
            op: BinaryOp::Add,
            right: Box::new(Expr::Literal(Literal::Integer(1))),
        };
        let single_columns = Project::new(vec![no_case, text_affinity]);
        assert_eq!(
            single_columns.apply(&batch, &layout).unwrap().rows(),
            vec![
                vec![Value::Integer(0), Value::Integer(1)],
                vec![Value::Integer(1), Value::Integer(0)],
                vec![Value::Integer(1), Value::Integer(0)],
            ]
        );
        let project = Project::new(vec![
            single_columns.expressions[0].clone(),
            single_columns.expressions[1].clone(),
            add,
        ]);
        let output = project.apply(&batch, &layout).unwrap();
        assert_eq!(
            output.rows(),
            vec![
                vec![Value::Integer(0), Value::Integer(1), Value::Integer(2),],
                vec![Value::Integer(1), Value::Integer(0), Value::Integer(3),],
                vec![Value::Integer(1), Value::Integer(0), Value::Integer(4),],
            ]
        );
    }

    #[test]
    fn mixed_projection_preserves_missing_column_errors() {
        let missing = Expr::Binary {
            left: Box::new(column("missing")),
            op: BinaryOp::Add,
            right: Box::new(Expr::Literal(Literal::Integer(1))),
        };
        let fast = Expr::Binary {
            left: Box::new(column("a")),
            op: BinaryOp::Add,
            right: Box::new(Expr::Literal(Literal::Integer(1))),
        };
        let error = Project::new(vec![fast, missing])
            .apply(&batch(), &layout())
            .unwrap_err();
        assert!(matches!(
            error,
            crate::error::Error::NoSuchColumn(name) if name == "missing"
        ));
    }

    #[test]
    fn mixed_projection_falls_back_when_layout_metadata_is_incomplete() {
        let layout = ColumnLayout {
            table: "t".to_owned(),
            columns: vec!["a".into(), "b".into(), "c".into()],
            collations: vec![Collation::Binary],
            affinities: vec![Affinity::Integer],
            has_rowid: false,
        };
        let rows = vec![
            vec![
                Value::Integer(1),
                Value::Text("abc".into()),
                Value::Text("x".into()),
            ],
            vec![
                Value::Integer(2),
                Value::Text("ABC".into()),
                Value::Text("y".into()),
            ],
        ];
        let expression = Expr::Binary {
            left: Box::new(column("a")),
            op: BinaryOp::Add,
            right: Box::new(column("b")),
        };
        let output = Project::new(vec![expression.clone()])
            .apply(&Batch::from_rows(&rows), &layout)
            .unwrap();
        assert_eq!(output.rows(), eval_rows(&expression, &layout, &rows));
    }

    #[test]
    fn mixed_projection_with_out_of_range_expression_columns_is_null() {
        let narrow = Batch::from_rows(&[vec![Value::Integer(1)], vec![Value::Integer(2)]]);
        let arithmetic = Expr::Binary {
            left: Box::new(column("c")),
            op: BinaryOp::Add,
            right: Box::new(Expr::Literal(Literal::Integer(1))),
        };
        let upper = Expr::Function {
            name: "upper".to_owned(),
            args: vec![column("c")],
            distinct: false,
            order_by: Vec::new(),
        };
        let literal = Expr::Binary {
            left: Box::new(Expr::Literal(Literal::Integer(1))),
            op: BinaryOp::Add,
            right: Box::new(Expr::Literal(Literal::Integer(2))),
        };
        let multi = Expr::Binary {
            left: Box::new(column("a")),
            op: BinaryOp::Eq,
            right: Box::new(column("c")),
        };
        let project = Project::new(vec![arithmetic, upper, literal, multi, column("a")]);
        let output = project.apply(&narrow, &layout()).unwrap();
        assert_eq!(
            output.rows(),
            vec![
                vec![
                    Value::Null,
                    Value::Null,
                    Value::Integer(3),
                    Value::Null,
                    Value::Integer(1),
                ],
                vec![
                    Value::Null,
                    Value::Null,
                    Value::Integer(3),
                    Value::Null,
                    Value::Integer(2),
                ],
            ]
        );
    }
}
