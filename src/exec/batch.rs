//! Column batches: the data unit of vectorized execution.
//!
//! A batch keeps its rows column by column in dense physical storage and
//! addresses the rows that are still alive through a selection vector. A
//! filter therefore only intersects the selection; it never copies column
//! data. [`Batch::compact`] materializes the selected rows when an operator
//! needs dense input again.

use std::rc::Rc;

use crate::storage::record::Value;

/// A block of rows stored column by column, with a selection vector.
///
/// The selection is always strictly increasing and every entry is a valid
/// index into the physical columns.
#[derive(Debug, Clone, PartialEq)]
pub struct Batch {
    /// Physical columns, one value per stored row.
    ///
    /// Each column is shared individually so that selection-only operations
    /// (filter, take) and direct column projections never copy column data.
    columns: Vec<Rc<Vec<Value>>>,
    /// Logical row `i` is physical row `selection[i]`.
    selection: Vec<u32>,
    /// Number of physically stored rows, including filtered-out ones.
    physical_rows: usize,
}

impl Batch {
    /// Builds an identity-selected batch from rows, padding short rows with
    /// NULL.
    #[must_use]
    pub fn from_rows(rows: &[Vec<Value>]) -> Self {
        let width = rows.iter().map(Vec::len).max().unwrap_or(0);
        let mut columns = vec![Vec::with_capacity(rows.len()); width];
        for row in rows {
            for (index, column) in columns.iter_mut().enumerate() {
                column.push(row.get(index).cloned().unwrap_or(Value::Null));
            }
        }
        let physical_rows = rows.len();
        Self {
            columns: columns.into_iter().map(Rc::new).collect(),
            selection: (0..rows.len() as u32).collect(),
            physical_rows,
        }
    }

    /// Builds an identity-selected batch from dense columns.
    ///
    /// Every column must have the same length; a mismatch is a programming
    /// error and panics.
    #[must_use]
    pub fn from_columns(columns: Vec<Vec<Value>>) -> Self {
        let len = columns.first().map_or(0, Vec::len);
        assert!(
            columns.iter().all(|column| column.len() == len),
            "batch columns must have equal length"
        );
        Self {
            columns: columns.into_iter().map(Rc::new).collect(),
            selection: (0..len as u32).collect(),
            physical_rows: len,
        }
    }

    /// Builds a batch over the same rows with only the given physical
    /// columns, sharing their storage instead of copying values.
    ///
    /// The selection is preserved, so logical rows stay in the same order.
    /// Every index must be in range; an out-of-range index is a programming
    /// error and panics.
    #[must_use]
    pub fn project_columns(&self, indices: &[usize]) -> Self {
        let columns = indices
            .iter()
            .map(|&index| {
                Rc::clone(
                    self.columns
                        .get(index)
                        .expect("project column out of range"),
                )
            })
            .collect();
        Self {
            columns,
            selection: self.selection.clone(),
            physical_rows: self.physical_rows,
        }
    }

    /// Number of logical rows.
    #[must_use]
    pub fn len(&self) -> usize {
        self.selection.len()
    }

    /// Whether the batch has no logical rows.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.selection.is_empty()
    }

    /// Number of columns.
    #[must_use]
    pub fn width(&self) -> usize {
        self.columns.len()
    }

    /// Number of physically stored rows, including filtered-out ones.
    #[must_use]
    pub fn physical_len(&self) -> usize {
        self.physical_rows
    }

    /// The selection vector: logical row -> physical row.
    #[must_use]
    pub fn selection(&self) -> &[u32] {
        &self.selection
    }

    /// One physical column, ignoring the selection.
    #[must_use]
    pub fn physical_column(&self, index: usize) -> Option<&[Value]> {
        self.columns.get(index).map(|column| column.as_slice())
    }

    /// One value: logical row `logical` of column `column`.
    #[inline]
    #[must_use]
    pub fn value(&self, column: usize, logical: usize) -> Option<&Value> {
        let physical = *self.selection.get(logical)? as usize;
        self.columns.get(column)?.get(physical)
    }

    /// One logical row, left to right.
    #[must_use]
    pub fn row(&self, logical: usize) -> Option<Vec<Value>> {
        let physical = *self.selection.get(logical)? as usize;
        Some(
            self.columns
                .iter()
                .map(|column| column[physical].clone())
                .collect(),
        )
    }

    /// Every logical row, left to right.
    #[must_use]
    pub fn rows(&self) -> Vec<Vec<Value>> {
        let width = self.columns.len();
        let mut rows: Vec<Vec<Value>> = (0..self.selection.len())
            .map(|_| Vec::with_capacity(width))
            .collect();
        for column in &self.columns {
            for (row, &physical) in rows.iter_mut().zip(&self.selection) {
                row.push(column[physical as usize].clone());
            }
        }
        rows
    }

    /// Consumes the batch and returns every logical row, left to right.
    ///
    /// Unlike [`Batch::rows`], this can move cells out of columns that are no
    /// longer shared instead of cloning them. The selection, row ordering and
    /// value semantics are identical to [`Batch::rows`].
    #[must_use]
    pub fn into_rows(self) -> Vec<Vec<Value>> {
        let Batch {
            columns, selection, ..
        } = self;
        let width = columns.len();
        // Unwrap columns that we exclusively own so their cells can be moved
        // out below. Shared columns stay behind an `Rc` and are cloned per
        // selected cell, preserving the sharing for the other holders.
        let mut columns: Vec<Result<Vec<Value>, Rc<Vec<Value>>>> =
            columns.into_iter().map(Rc::try_unwrap).collect();
        let mut rows = Vec::with_capacity(selection.len());
        for physical in selection {
            let physical = physical as usize;
            let mut row = Vec::with_capacity(width);
            for column in &mut columns {
                let value = match column {
                    Ok(values) => std::mem::replace(&mut values[physical], Value::Null),
                    Err(values) => values[physical].clone(),
                };
                row.push(value);
            }
            rows.push(row);
        }
        rows
    }

    /// Keeps the logical rows selected by `keep`, intersecting the selection.
    ///
    /// Entries of `keep` past the logical length are ignored; missing entries
    /// count as `false`.
    #[must_use]
    pub fn filter(&self, keep: &[bool]) -> Self {
        let kept = keep
            .iter()
            .take(self.selection.len())
            .filter(|&&keep| keep)
            .count();
        let mut selection = Vec::with_capacity(kept);
        for (&physical, &keep) in self.selection.iter().zip(keep) {
            if keep {
                selection.push(physical);
            }
        }
        Self {
            columns: self.columns.clone(),
            selection,
            physical_rows: self.physical_rows,
        }
    }

    /// Gathers logical rows by index, in the given order.
    ///
    /// The indexes must be strictly increasing (so the selection invariant
    /// holds) and in range.
    #[must_use]
    pub fn take(&self, indexes: &[u32]) -> Self {
        let mut previous = None;
        let selection = indexes
            .iter()
            .map(|&index| {
                let physical = *self
                    .selection
                    .get(index as usize)
                    .expect("take index out of range");
                assert!(
                    previous.is_none_or(|previous| index > previous),
                    "take indexes must be strictly increasing"
                );
                previous = Some(index);
                physical
            })
            .collect();
        Self {
            columns: self.columns.clone(),
            selection,
            physical_rows: self.physical_rows,
        }
    }

    /// Materializes the selected rows into dense columns with an identity
    /// selection.
    #[must_use]
    pub fn compact(&self) -> Self {
        let is_identity = self
            .selection
            .iter()
            .enumerate()
            .all(|(logical, &physical)| logical as u32 == physical);
        if is_identity && self.selection.len() == self.physical_rows {
            return self.clone();
        }
        let mut columns = vec![Vec::with_capacity(self.selection.len()); self.columns.len()];
        for &physical in &self.selection {
            let physical = physical as usize;
            for (column, values) in columns.iter_mut().zip(self.columns.iter()) {
                column.push(values[physical].clone());
            }
        }
        let physical_rows = self.selection.len();
        Self {
            columns: columns.into_iter().map(Rc::new).collect(),
            selection: (0..physical_rows as u32).collect(),
            physical_rows,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows() -> Vec<Vec<Value>> {
        vec![
            vec![Value::Integer(1), Value::Text("a".into())],
            vec![Value::Integer(2), Value::Null],
            vec![Value::Integer(3), Value::Text("c".into())],
        ]
    }

    #[test]
    fn round_trips_rows() {
        let batch = Batch::from_rows(&rows());
        assert_eq!(batch.len(), 3);
        assert_eq!(batch.width(), 2);
        assert_eq!(batch.rows(), rows());
    }

    #[test]
    fn reads_one_value() {
        let batch = Batch::from_rows(&rows());
        assert_eq!(batch.value(0, 1), Some(&Value::Integer(2)));
        assert_eq!(batch.value(1, 0), Some(&Value::Text("a".into())));
        assert_eq!(batch.value(0, 3), None);
    }

    #[test]
    fn filters_by_selection() {
        let batch = Batch::from_rows(&rows());
        let filtered = batch.filter(&[true, false, true]);
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered.rows(), vec![rows()[0].clone(), rows()[2].clone()]);
    }

    #[test]
    fn filter_composes_without_copying_columns() {
        let batch = Batch::from_rows(&rows());
        let filtered = batch.filter(&[true, false, true]);
        // The physical columns are untouched: only the selection shrank.
        assert_eq!(filtered.physical_len(), batch.physical_len());
        assert_eq!(filtered.selection(), &[0, 2]);
        assert_eq!(filtered.physical_column(0), batch.physical_column(0));

        // A second filter intersects with the first selection.
        let twice = filtered.filter(&[false, true]);
        assert_eq!(twice.selection(), &[2]);
        assert_eq!(twice.rows(), vec![rows()[2].clone()]);
        assert_eq!(twice.physical_len(), 3);
    }

    #[test]
    fn take_follows_the_selection() {
        let batch = Batch::from_rows(&rows());
        let filtered = batch.filter(&[false, true, true]);
        let taken = filtered.take(&[0, 1]);
        assert_eq!(taken.rows(), vec![rows()[1].clone(), rows()[2].clone()]);
    }

    #[test]
    fn compact_materializes_the_selection() {
        let batch = Batch::from_rows(&rows());
        let compacted = batch.filter(&[false, true, true]).compact();
        assert_eq!(compacted.physical_len(), 2);
        assert_eq!(compacted.selection(), &[0, 1]);
        assert_eq!(compacted.rows(), vec![rows()[1].clone(), rows()[2].clone()]);
    }

    #[test]
    fn pads_short_rows() {
        let batch = Batch::from_rows(&[
            vec![Value::Integer(1)],
            vec![Value::Integer(2), Value::Integer(3)],
        ]);
        assert_eq!(batch.row(0).unwrap(), vec![Value::Integer(1), Value::Null]);
    }

    #[test]
    fn handles_empty_input() {
        let batch = Batch::from_rows(&[]);
        assert!(batch.is_empty());
        assert_eq!(batch.width(), 0);
    }

    #[test]
    fn builds_from_columns() {
        let batch = Batch::from_columns(vec![
            vec![Value::Integer(1), Value::Integer(2)],
            vec![Value::Null, Value::Text("b".into())],
        ]);
        assert_eq!(batch.len(), 2);
        assert_eq!(batch.selection(), &[0, 1]);
        assert_eq!(
            batch.rows()[1],
            vec![Value::Integer(2), Value::Text("b".into())]
        );
    }

    #[test]
    fn into_rows_matches_rows_for_unshared_columns() {
        let batch = Batch::from_rows(&rows());
        assert!(batch.columns.iter().all(|column| Rc::strong_count(column) == 1));
        assert_eq!(batch.into_rows(), rows());
    }

    #[test]
    fn into_rows_preserves_selection_and_order() {
        let batch = Batch::from_rows(&rows());
        let taken = batch.filter(&[false, true, true]).take(&[0, 1]);
        assert_eq!(
            taken.into_rows(),
            vec![rows()[1].clone(), rows()[2].clone()]
        );
        let skipped = batch.take(&[2]);
        assert_eq!(skipped.into_rows(), vec![rows()[2].clone()]);
    }

    #[test]
    fn into_rows_clones_only_shared_columns() {
        let batch = Batch::from_rows(&rows());
        let shared = batch.clone();
        let filtered = batch.filter(&[true, false, true]);
        assert!(filtered.columns.iter().all(|column| Rc::strong_count(column) > 1));
        assert_eq!(
            filtered.into_rows(),
            vec![rows()[0].clone(), rows()[2].clone()]
        );
        // Consuming one batch leaves the other holders intact.
        assert_eq!(shared.rows(), rows());
        assert_eq!(shared.into_rows(), rows());
    }

    #[test]
    fn into_rows_respects_projected_columns() {
        let batch = Batch::from_rows(&rows());
        let projected = batch.project_columns(&[1]);
        assert_eq!(
            projected.into_rows(),
            vec![
                vec![Value::Text("a".into())],
                vec![Value::Null],
                vec![Value::Text("c".into())],
            ]
        );
    }

    #[test]
    fn into_rows_handles_empty_and_zero_width_batches() {
        assert_eq!(Batch::from_rows(&[]).into_rows(), Vec::<Vec<Value>>::new());
        let zero_width = Batch::from_rows(&[vec![], vec![]]);
        assert_eq!(zero_width.into_rows(), vec![Vec::<Value>::new(); 2]);
    }
}
