//! Vectorized execution: batched operators over [`Batch`]es.
//!
//! A pipeline is a chain of [`BatchSource`]s. Each operator pulls one batch
//! at a time, so a scan can stream a whole table through a filter and into an
//! aggregate without materializing every row.

pub mod aggregate;
pub mod filter;
pub mod prefilter;
pub mod project;
pub mod scan;

use crate::{
    error::Result,
    exec::{batch::Batch, eval::TableRow},
    storage::{
        pager::Pager,
        record::{Affinity, Collation, Value},
    },
};

/// Rows per batch unless an operator asks for another size.
pub const DEFAULT_BATCH_ROWS: usize = 1024;

/// A pull-based source of batches.
///
/// The trait is object-safe: `&mut dyn BatchSource` can be drained without
/// knowing the concrete operator.
pub trait BatchSource {
    /// Returns the next batch, or `None` once the source is exhausted.
    fn next_batch(&mut self, pager: &mut Pager) -> Result<Option<Batch>>;
}

/// Runs a source to completion and returns its logical rows.
pub fn drain(source: &mut dyn BatchSource, pager: &mut Pager) -> Result<Vec<Vec<Value>>> {
    let mut rows = Vec::new();
    while let Some(batch) = source.next_batch(pager)? {
        rows.extend(batch.rows());
    }
    Ok(rows)
}

/// The metadata one base table contributes to expression evaluation.
#[derive(Debug, Clone)]
pub struct ColumnLayout {
    /// Table name or alias.
    pub table: String,
    /// Column names.
    pub columns: Vec<String>,
    /// Declared collations.
    pub collations: Vec<Collation>,
    /// Declared affinities.
    pub affinities: Vec<Affinity>,
    /// Whether this source has a rowid column at all.
    pub has_rowid: bool,
}

impl ColumnLayout {
    /// Builds the evaluation view of one row.
    #[must_use]
    pub fn table_row<'a>(&'a self, values: &'a [Value]) -> TableRow<'a> {
        TableRow {
            name: &self.table,
            columns: &self.columns,
            values,
            collations: &self.collations,
            affinities: &self.affinities,
            rowid: None,
            hidden: &[],
            has_rowid: self.has_rowid,
            merged: Vec::new(),
            aux: None,
        }
    }
}

/// The logical values of one batch row.
#[must_use]
pub fn batch_row_values(batch: &Batch, logical: usize) -> Vec<Value> {
    let mut values = Vec::with_capacity(batch.width());
    batch_row_values_into(batch, logical, &mut values);
    values
}

/// Fills `out` with the logical values of one batch row, reusing its
/// allocation across rows.
pub fn batch_row_values_into(batch: &Batch, logical: usize, out: &mut Vec<Value>) {
    out.clear();
    out.extend(
        (0..batch.width())
            .map(|column| batch.value(column, logical).cloned().unwrap_or(Value::Null)),
    );
}
