//! Column batches: the data unit of vectorized execution.
//!
//! Rows are decoded once into columns so operators can work on one column
//! at a time. Values still use the general [`Value`] type; typed, SIMD-friendly
//! columns come later, once the operators exist.

use crate::storage::record::Value;

/// A block of rows stored column by column.
#[derive(Debug, Clone, PartialEq)]
pub struct Batch {
    columns: Vec<Vec<Value>>,
    len: usize,
}

impl Batch {
    /// Builds a batch from rows, padding short rows with NULL.
    #[must_use]
    pub fn from_rows(rows: &[Vec<Value>]) -> Self {
        let width = rows.iter().map(Vec::len).max().unwrap_or(0);
        let mut columns = vec![Vec::with_capacity(rows.len()); width];
        for row in rows {
            for (index, column) in columns.iter_mut().enumerate() {
                column.push(row.get(index).cloned().unwrap_or(Value::Null));
            }
        }
        Self {
            columns,
            len: rows.len(),
        }
    }

    /// Number of rows.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the batch has no rows.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Number of columns.
    #[must_use]
    pub fn width(&self) -> usize {
        self.columns.len()
    }

    /// One column, top to bottom.
    #[must_use]
    pub fn column(&self, index: usize) -> Option<&[Value]> {
        self.columns.get(index).map(Vec::as_slice)
    }

    /// One row, left to right.
    #[must_use]
    pub fn row(&self, index: usize) -> Option<Vec<Value>> {
        (index < self.len).then(|| {
            self.columns
                .iter()
                .map(|column| column[index].clone())
                .collect()
        })
    }

    /// Every row, left to right.
    #[must_use]
    pub fn rows(&self) -> Vec<Vec<Value>> {
        (0..self.len).filter_map(|index| self.row(index)).collect()
    }

    /// Keeps the rows selected by `keep` (a predicate's result).
    #[must_use]
    pub fn filter(&self, keep: &[bool]) -> Self {
        let mut columns = vec![Vec::new(); self.columns.len()];
        let mut len = 0;
        for (index, selected) in keep.iter().enumerate() {
            if !selected || index >= self.len {
                continue;
            }
            for (column, values) in columns.iter_mut().zip(&self.columns) {
                column.push(values[index].clone());
            }
            len += 1;
        }
        Self { columns, len }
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
    fn reads_one_column() {
        let batch = Batch::from_rows(&rows());
        assert_eq!(
            batch.column(0).unwrap(),
            &[Value::Integer(1), Value::Integer(2), Value::Integer(3)]
        );
    }

    #[test]
    fn filters_by_selection() {
        let batch = Batch::from_rows(&rows());
        let filtered = batch.filter(&[true, false, true]);
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered.rows(), vec![rows()[0].clone(), rows()[2].clone()]);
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
}
