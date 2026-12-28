//! Projection: evaluates the select list over a batch.

use crate::{
    error::Result,
    exec::{
        batch::Batch,
        eval::{self, RowContext},
        vector::{ColumnLayout, batch_row_values_into},
    },
    sql::ast::Expr,
    storage::record::Value,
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
        let direct: Vec<Option<usize>> = self
            .expressions
            .iter()
            .map(|expression| direct_column_index(expression, layout))
            .collect();
        if !self.expressions.is_empty() && direct.iter().all(Option::is_some) {
            let indices: Vec<usize> = direct.iter().flatten().copied().collect();
            if indices.iter().all(|&index| index < batch.width()) {
                return Ok(batch.project_columns(&indices));
            }
        }

        let mut columns: Vec<Vec<Value>> =
            vec![Vec::with_capacity(batch.len()); self.expressions.len()];
        let mut values = Vec::with_capacity(batch.width());
        for logical in 0..batch.len() {
            batch_row_values_into(batch, logical, &mut values);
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
            let context = RowContext::new(std::slice::from_ref(&table));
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
