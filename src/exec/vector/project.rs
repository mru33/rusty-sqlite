//! Projection: evaluates the select list over a batch.

use crate::{
    error::Result,
    exec::{
        batch::Batch,
        eval::{self, RowContext},
        vector::{ColumnLayout, batch_row_values_into},
    },
    sql::ast::Expr,
    storage::record::{Value, current_text_encoding},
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
    pub fn apply(&self, batch: &Batch, layout: &ColumnLayout) -> Result<Batch> {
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
            needed.retain(|&index| index < batch.width());
        }

        let mut columns: Vec<Vec<Value>> =
            vec![Vec::with_capacity(batch.len()); self.expressions.len()];
        let encoding = current_text_encoding();
        let mut values = vec![Value::Null; batch.width()];
        for logical in 0..batch.len() {
            if all_columns {
                batch_row_values_into(batch, logical, &mut values);
            } else {
                for &index in &needed {
                    values[index] = batch.value(index, logical).cloned().unwrap_or(Value::Null);
                }
            }
            let table = crate::exec::eval::TableRow {
                name: &layout.table,
                columns: &layout.columns,
                values: &values,
                collations: &layout.collations,
                affinities: &layout.affinities,
                rowid: None,
                has_rowid: false,
                hidden: &[],
                merged: Vec::new(),
                aux: None,
            };
            let context = RowContext::with_encoding(std::slice::from_ref(&table), encoding);
            for ((column, expression), index) in columns
                .iter_mut()
                .zip(&self.expressions)
                .zip(&direct)
            {
                let value = match index {
                    Some(index) => batch.value(*index, logical).cloned().unwrap_or(Value::Null),
                    None => eval::eval(expression, &context)?,
                };
                column.push(value);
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
}
