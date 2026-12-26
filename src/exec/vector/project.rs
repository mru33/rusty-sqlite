//! Projection: evaluates the select list over a batch.

use crate::{
    error::Result,
    exec::{
        batch::Batch,
        eval::{self, RowContext},
        vector::{ColumnLayout, batch_row_values},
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
        let mut columns: Vec<Vec<Value>> =
            vec![Vec::with_capacity(batch.len()); self.expressions.len()];
        for logical in 0..batch.len() {
            let values = batch_row_values(batch, logical);
            let table = crate::exec::eval::TableRow {
                name: &layout.table,
                columns: &layout.columns,
                values: &values,
                collations: &layout.collations,
                affinities: &layout.affinities,
                rowid: None,
                has_rowid: false,
                hidden: &[],
                merged: vec![None; values.len()],
                aux: None,
            };
            let context = RowContext::new(std::slice::from_ref(&table));
            for (column, expression) in columns.iter_mut().zip(&self.expressions) {
                column.push(eval::eval(expression, &context)?);
            }
        }
        Ok(Batch::from_columns(columns))
    }
}
