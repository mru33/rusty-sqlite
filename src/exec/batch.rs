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
        let mut columns: Vec<Vec<Value>> = (0..width)
            .map(|_| Vec::with_capacity(rows.len()))
            .collect();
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

    /// Consumes the batch and keeps only the given physical columns.
    ///
    /// This has the same result as [`Batch::project_columns`], but moves the
    /// uniquely owned column buffers out of `self` instead of cloning their
    /// `Rc`s, so a direct projection does not keep a second strong reference
    /// alive. Duplicate indices remain shared and are therefore cloned per
    /// selected cell by [`Batch::into_rows`].
    ///
    /// The selection is preserved, so logical rows stay in the same order.
    /// Every index must be in range; an out-of-range index is a programming
    /// error and panics.
    #[must_use]
    pub fn into_project_columns(self, indices: &[usize]) -> Self {
        let Batch {
            mut columns,
            selection,
            physical_rows,
        } = self;
        if indices.len() == columns.len()
            && indices
                .iter()
                .enumerate()
                .all(|(position, &index)| position == index)
        {
            return Self {
                columns,
                selection,
                physical_rows,
            };
        }
        if indices.is_empty() {
            return Self {
                columns: Vec::new(),
                selection,
                physical_rows,
            };
        }
        if let [index] = *indices {
            assert!(index < columns.len(), "project column out of range");
            let column = columns.swap_remove(index);
            return Self {
                columns: vec![column],
                selection,
                physical_rows,
            };
        }
        let mut remaining: Vec<Option<Rc<Vec<Value>>>> = columns.into_iter().map(Some).collect();
        let mut taken_at: Vec<Option<usize>> = vec![None; remaining.len()];
        let mut selected: Vec<Rc<Vec<Value>>> = Vec::with_capacity(indices.len());
        for &index in indices {
            let slot = remaining
                .get_mut(index)
                .expect("project column out of range");
            if let Some(column) = slot.take() {
                taken_at[index] = Some(selected.len());
                selected.push(column);
            } else {
                let position = taken_at[index].expect("project column out of range");
                let duplicate = Rc::clone(&selected[position]);
                selected.push(duplicate);
            }
        }
        Self {
            columns: selected,
            selection,
            physical_rows,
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
        let mut rows = Vec::with_capacity(self.selection.len());
        self.into_rows_into(&mut rows);
        rows
    }

    /// Consumes the batch and appends every logical row to `rows`, left to
    /// right.
    ///
    /// The values, ordering and ownership behavior are identical to
    /// [`Batch::rows`] and [`Batch::into_rows`]; only the destination differs,
    /// so callers can avoid a transient outer row vector per batch.
    pub fn into_rows_into(self, rows: &mut Vec<Vec<Value>>) {
        let Batch {
            columns, selection, ..
        } = self;
        rows.reserve(selection.len());
        if columns.len() == 1 {
            let column = columns.into_iter().next().expect("one column");
            match Rc::try_unwrap(column) {
                Ok(mut values) => {
                    for physical in selection {
                        let value =
                            std::mem::replace(&mut values[physical as usize], Value::Null);
                        rows.push(vec![value]);
                    }
                }
                Err(values) => {
                    for physical in selection {
                        rows.push(vec![values[physical as usize].clone()]);
                    }
                }
            }
            return;
        }
        let width = columns.len();
        // Unwrap columns that we exclusively own so their cells can be moved
        // out below. Shared columns stay behind an `Rc` and are cloned per
        // selected cell, preserving the sharing for the other holders.
        let mut columns: Vec<Result<Vec<Value>, Rc<Vec<Value>>>> =
            columns.into_iter().map(Rc::try_unwrap).collect();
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
    }

    /// Consumes the batch and visits every logical row in order, reusing one
    /// scratch row buffer instead of allocating a `Vec<Value>` per row.
    #[allow(clippy::too_many_lines)]
    pub fn for_each_row(
        self,
        mut visit: impl FnMut(&[Value]) -> crate::error::Result<()>,
    ) -> crate::error::Result<()> {
        let Batch {
            columns,
            selection,
            physical_rows,
        } = self;
        // The selection is strictly increasing with entries in
        // `0..physical_rows`, so a selection as long as the physical batch is
        // the identity permutation. In that common case rows can be visited
        // by index without touching the selection vector at all.
        let identity = selection.len() == physical_rows;
        if columns.len() == 1 {
            // A one-column row is already contiguous in the column, so borrow
            // it directly instead of building and tearing down a scratch row
            // (and avoid cloning shared column cells altogether).
            let column = columns.into_iter().next().expect("one column");
            if identity {
                for value in column.iter() {
                    visit(std::slice::from_ref(value))?;
                }
            } else {
                for physical in selection {
                    let value = column.get(physical as usize).ok_or_else(|| {
                        crate::error::Error::Message("batch selection out of range".into())
                    })?;
                    visit(std::slice::from_ref(value))?;
                }
            }
            return Ok(());
        }
        let width = columns.len();
        if width == 0 {
            let rows = if identity {
                physical_rows
            } else {
                selection.len()
            };
            for _ in 0..rows {
                visit(&[])?;
            }
            return Ok(());
        }
        // Unwrap columns that we exclusively own so their cells can be moved
        // out below. Shared columns stay behind an `Rc` and are cloned per
        // selected cell, preserving the sharing for the other holders.
        let unwrapped: Vec<Result<Vec<Value>, Rc<Vec<Value>>>> =
            columns.into_iter().map(Rc::try_unwrap).collect();
        let mut row = vec![Value::Null; width];
        if unwrapped.iter().all(Result::is_ok) {
            let mut columns: Vec<Vec<Value>> =
                unwrapped.into_iter().map(Result::unwrap).collect();
            if identity {
                for physical in 0..physical_rows {
                    for (slot, column) in row.iter_mut().zip(&mut columns) {
                        let value = column.get_mut(physical).ok_or_else(|| {
                            crate::error::Error::Message("batch selection out of range".into())
                        })?;
                        *slot = std::mem::replace(value, Value::Null);
                    }
                    visit(&row)?;
                }
            } else {
                for physical in selection {
                    let physical = physical as usize;
                    for (slot, column) in row.iter_mut().zip(&mut columns) {
                        let value = column.get_mut(physical).ok_or_else(|| {
                            crate::error::Error::Message("batch selection out of range".into())
                        })?;
                        *slot = std::mem::replace(value, Value::Null);
                    }
                    visit(&row)?;
                }
            }
            return Ok(());
        }
        let mut columns = unwrapped;
        if identity {
            for physical in 0..physical_rows {
                for (slot, column) in row.iter_mut().zip(&mut columns) {
                    *slot = match column {
                        Ok(values) => {
                            let value = values.get_mut(physical).ok_or_else(|| {
                                crate::error::Error::Message("batch selection out of range".into())
                            })?;
                            std::mem::replace(value, Value::Null)
                        }
                        Err(values) => values
                            .get(physical)
                            .ok_or_else(|| {
                                crate::error::Error::Message("batch selection out of range".into())
                            })?
                            .clone(),
                    };
                }
                visit(&row)?;
            }
        } else {
            for physical in selection {
                let physical = physical as usize;
                for (slot, column) in row.iter_mut().zip(&mut columns) {
                    *slot = match column {
                        Ok(values) => {
                            let value = values.get_mut(physical).ok_or_else(|| {
                                crate::error::Error::Message("batch selection out of range".into())
                            })?;
                            std::mem::replace(value, Value::Null)
                        }
                        Err(values) => values
                            .get(physical)
                            .ok_or_else(|| {
                                crate::error::Error::Message("batch selection out of range".into())
                            })?
                            .clone(),
                    };
                }
                visit(&row)?;
            }
        }
        Ok(())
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
                // INVARIANT: `indexes` must be strictly increasing. All
                // callers supply them in ascending logical-row order: the
                // filter `kept` vectors in `vector/filter.rs` are pushed from
                // ordered `0..len` row scans (order-preserving filtering),
                // and `executor.rs` passes single-index slices. Debug-only so
                // this per-row check and its loop-carried `previous` read do
                // not serialize / block auto-vectorization of the gather.
                debug_assert!(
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
        let mut columns: Vec<Vec<Value>> = (0..self.columns.len())
            .map(|_| Vec::with_capacity(self.selection.len()))
            .collect();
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

    #[test]
    fn into_rows_into_appends_to_existing_destination() {
        let mut destination = vec![vec![Value::Text("existing".into())]];
        let batch = Batch::from_rows(&rows()).filter(&[false, true, true]);
        batch.into_rows_into(&mut destination);
        assert_eq!(
            destination,
            vec![
                vec![Value::Text("existing".into())],
                rows()[1].clone(),
                rows()[2].clone(),
            ]
        );
    }

    #[test]
    fn into_rows_into_matches_into_rows_for_selection_and_projection() {
        let batch = Batch::from_rows(&rows());
        let filtered = batch.filter(&[true, false, true]).take(&[0, 1]);
        let expected = filtered.clone().into_project_columns(&[1, 0]).into_rows();
        let mut destination = Vec::new();
        filtered
            .into_project_columns(&[1, 0])
            .into_rows_into(&mut destination);
        assert_eq!(destination, expected);
        assert_eq!(
            destination,
            vec![
                vec![Value::Text("a".into()), Value::Integer(1)],
                vec![Value::Text("c".into()), Value::Integer(3)],
            ]
        );
    }

    #[test]
    fn into_rows_into_handles_empty_and_zero_width_batches() {
        let mut destination = vec![vec![Value::Integer(9)]];
        Batch::from_rows(&[]).into_rows_into(&mut destination);
        assert_eq!(destination, vec![vec![Value::Integer(9)]]);

        Batch::from_rows(&[vec![], vec![]]).into_rows_into(&mut destination);
        assert_eq!(
            destination,
            vec![
                vec![Value::Integer(9)],
                Vec::<Value>::new(),
                Vec::<Value>::new(),
            ]
        );
    }

    #[test]
    fn into_project_columns_moves_unique_columns_without_extra_refs() {
        let batch = Batch::from_rows(&rows());
        let projected = batch.into_project_columns(&[1]);
        assert_eq!(projected.selection(), &[0, 1, 2]);
        assert_eq!(projected.physical_len(), 3);
        assert_eq!(projected.len(), 3);
        assert!(
            projected
                .columns
                .iter()
                .all(|column| Rc::strong_count(column) == 1)
        );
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
    fn into_project_columns_preserves_selection_order_and_reordering() {
        let batch = Batch::from_rows(&rows());
        let filtered = batch.filter(&[false, true, true]).take(&[0, 1]);
        let projected = filtered.into_project_columns(&[1, 0]);
        assert_eq!(projected.selection(), &[1, 2]);
        assert_eq!(projected.physical_len(), 3);
        assert_eq!(projected.len(), 2);
        assert_eq!(
            projected.into_rows(),
            vec![
                vec![Value::Null, Value::Integer(2)],
                vec![Value::Text("c".into()), Value::Integer(3)],
            ]
        );
    }

    #[test]
    fn into_project_columns_keeps_duplicate_indices_shared() {
        let batch = Batch::from_rows(&rows());
        let projected = batch.into_project_columns(&[0, 0, 1]);
        assert!(Rc::ptr_eq(&projected.columns[0], &projected.columns[1]));
        assert_eq!(Rc::strong_count(&projected.columns[0]), 2);
        assert_eq!(projected.selection(), &[0, 1, 2]);
        assert_eq!(
            projected.into_rows(),
            vec![
                vec![
                    Value::Integer(1),
                    Value::Integer(1),
                    Value::Text("a".into()),
                ],
                vec![Value::Integer(2), Value::Integer(2), Value::Null],
                vec![
                    Value::Integer(3),
                    Value::Integer(3),
                    Value::Text("c".into()),
                ],
            ]
        );
    }

    #[test]
    fn into_project_columns_keeps_shared_source_intact() {
        let batch = Batch::from_rows(&rows());
        let shared = batch.clone();
        let projected = batch.into_project_columns(&[1]);
        assert!(
            projected
                .columns
                .iter()
                .all(|column| Rc::strong_count(column) == 2)
        );
        assert_eq!(
            projected.into_rows(),
            vec![
                vec![Value::Text("a".into())],
                vec![Value::Null],
                vec![Value::Text("c".into())],
            ]
        );
        assert_eq!(shared.rows(), rows());
        assert_eq!(shared.into_rows(), rows());
    }

    #[test]
    fn into_project_columns_handles_empty_and_zero_width_batches() {
        let empty = Batch::from_rows(&[]).into_project_columns(&[]);
        assert_eq!(empty.width(), 0);
        assert_eq!(empty.len(), 0);
        assert_eq!(empty.into_rows(), Vec::<Vec<Value>>::new());

        let zero_width = Batch::from_rows(&[vec![], vec![]]).into_project_columns(&[]);
        assert_eq!(zero_width.width(), 0);
        assert_eq!(zero_width.len(), 2);
        assert_eq!(zero_width.selection(), &[0, 1]);
        assert_eq!(zero_width.into_rows(), vec![Vec::<Value>::new(); 2]);
    }

    #[test]
    #[should_panic(expected = "project column out of range")]
    fn into_project_columns_panics_out_of_range() {
        let _ = Batch::from_rows(&rows()).into_project_columns(&[2]);
    }

    #[test]
    fn for_each_row_matches_into_rows() {
        let batch = Batch::from_rows(&rows());
        let mut visited = Vec::new();
        batch
            .clone()
            .for_each_row(|row| {
                visited.push(row.to_vec());
                Ok(())
            })
            .unwrap();
        assert_eq!(visited, batch.clone().into_rows());

        let filtered = batch.filter(&[false, true, true]).take(&[0, 1]);
        let mut visited = Vec::new();
        filtered
            .clone()
            .for_each_row(|row| {
                visited.push(row.to_vec());
                Ok(())
            })
            .unwrap();
        assert_eq!(
            visited,
            vec![rows()[1].clone(), rows()[2].clone()]
        );
        assert_eq!(visited, filtered.into_rows());
    }

    #[test]
    fn for_each_row_handles_shared_projection_columns() {
        let batch = Batch::from_rows(&rows());
        let shared = batch.clone();
        let projected = batch.into_project_columns(&[1]);
        assert!(projected.columns.iter().all(|column| Rc::strong_count(column) == 2));
        let mut visited = Vec::new();
        projected
            .for_each_row(|row| {
                visited.push(row.to_vec());
                Ok(())
            })
            .unwrap();
        assert_eq!(
            visited,
            vec![
                vec![Value::Text("a".into())],
                vec![Value::Null],
                vec![Value::Text("c".into())],
            ]
        );
        assert_eq!(shared.rows(), rows());
    }

    #[test]
    fn for_each_row_handles_empty_and_zero_width_batches() {
        let mut visits = 0usize;
        Batch::from_rows(&[])
            .for_each_row(|_| {
                visits += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(visits, 0);

        let mut widths = Vec::new();
        Batch::from_rows(&[vec![], vec![]])
            .for_each_row(|row| {
                widths.push(row.len());
                Ok(())
            })
            .unwrap();
        assert_eq!(widths, vec![0, 0]);
    }

    #[test]
    fn for_each_row_stops_and_propagates_callback_error() {
        let mut visited = Vec::new();
        let result = Batch::from_rows(&rows()).for_each_row(|row| {
            visited.push(row.to_vec());
            if visited.len() == 2 {
                return Err(crate::error::Error::Message("stop".into()));
            }
            Ok(())
        });
        assert!(matches!(result, Err(crate::error::Error::Message(message)) if message == "stop"));
        assert_eq!(visited, vec![rows()[0].clone(), rows()[1].clone()]);
    }
}
