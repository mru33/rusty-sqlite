//! Per-field comparison rules for b-tree keys, SQLite's `KeyInfo`.
//!
//! Table b-trees order by rowid, but index keys are records whose fields may
//! each use a collation and a sort direction. An empty `KeyInfo` is the
//! plain ascending BINARY order.

use std::cmp::Ordering;

use super::record::{self, Collation, Value};

/// Comparison rules of one key field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KeyField {
    /// Collation for text values.
    pub collation: Collation,
    /// Whether the field is sorted descending.
    pub descending: bool,
}

impl KeyField {
    /// The default field: ascending BINARY.
    pub const ASC_BINARY: Self = Self {
        collation: Collation::Binary,
        descending: false,
    };

    /// Creates a field with the given rules.
    #[must_use]
    pub fn new(collation: Collation, descending: bool) -> Self {
        Self {
            collation,
            descending,
        }
    }
}

/// Per-field comparison rules of one b-tree key.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KeyInfo {
    fields: Vec<KeyField>,
}

impl KeyInfo {
    /// The plain ascending BINARY key.
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// Creates a key from its field rules.
    #[must_use]
    pub fn new(fields: Vec<KeyField>) -> Self {
        Self { fields }
    }

    /// Number of described fields.
    #[must_use]
    pub fn len(&self) -> usize {
        self.fields.len()
    }

    /// Whether no fields are described (plain BINARY order).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    /// Rules of field `index`; fields past the end are ascending BINARY.
    #[must_use]
    pub fn field(&self, index: usize) -> KeyField {
        self.fields.get(index).copied().unwrap_or_default()
    }

    /// Appends a field rule.
    pub fn push(&mut self, field: KeyField) {
        self.fields.push(field);
    }

    /// Compares two complete records like `sqlite3VdbeRecordCompare`.
    ///
    /// The length tie-break is not reversed: a shorter record sorts first,
    /// which is what a prefix seek needs.
    #[must_use]
    pub fn compare_values(&self, left: &[Value], right: &[Value]) -> Ordering {
        let common = left.len().min(right.len());
        for index in 0..common {
            let KeyField {
                collation,
                descending,
            } = self.field(index);
            let mut ordering = left[index].sort_cmp_with(&right[index], collation);
            if descending {
                ordering = ordering.reverse();
            }
            if ordering != Ordering::Equal {
                return ordering;
            }
        }
        left.len().cmp(&right.len())
    }

    /// Compares two encoded records.
    #[must_use]
    pub fn compare_records(&self, left: &[u8], right: &[u8]) -> Ordering {
        match (record::parse(left), record::parse(right)) {
            (Ok(left), Ok(right)) => self.compare_values(&left, &right),
            // Overflow-truncated records fall back to a byte comparison.
            _ => left.cmp(right),
        }
    }

    /// Whether `cell` starts with the values of `prefix`, ignoring any
    /// suffix (rowid or primary key columns).
    ///
    /// This is SQL equality, not grouping equality: a NULL in either side
    /// never matches (which is what UNIQUE checks want).
    #[must_use]
    pub fn matches_prefix(&self, prefix: &[Value], cell: &[Value]) -> bool {
        prefix.iter().enumerate().all(|(index, value)| {
            cell.get(index).is_some_and(|cell| {
                value.compare_with(cell, self.field(index).collation) == Some(Ordering::Equal)
            })
        })
    }

    /// Orders `prefix` against `cell` over the prefix's fields only;
    /// `Equal` means the prefix matched even when `cell` is longer.
    #[must_use]
    pub fn compare_prefix(&self, prefix: &[Value], cell: &[Value]) -> Ordering {
        for (index, value) in prefix.iter().enumerate() {
            let Some(cell) = cell.get(index) else {
                return Ordering::Greater;
            };
            let KeyField {
                collation,
                descending,
            } = self.field(index);
            let mut ordering = value.sort_cmp_with(cell, collation);
            if descending {
                ordering = ordering.reverse();
            }
            if ordering != Ordering::Equal {
                return ordering;
            }
        }
        Ordering::Equal
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(value: &str) -> Value {
        Value::Text(value.to_owned())
    }

    #[test]
    fn empty_key_is_binary_ascending() {
        let key = KeyInfo::empty();
        assert_eq!(
            key.compare_values(&[text("a")], &[text("b")]),
            Ordering::Less
        );
        assert_eq!(
            key.compare_values(&[text("B")], &[text("a")]),
            Ordering::Less
        );
        assert_eq!(
            key.compare_values(&[Value::Integer(1)], &[Value::Real(1.0)]),
            Ordering::Equal
        );
    }

    #[test]
    fn prefix_sorts_before_a_longer_record() {
        let key = KeyInfo::empty();
        assert_eq!(
            key.compare_values(
                &[Value::Integer(1)],
                &[Value::Integer(1), Value::Integer(2)]
            ),
            Ordering::Less
        );
    }

    #[test]
    fn nocase_and_rtrim() {
        let key = KeyInfo::new(vec![KeyField::new(Collation::NoCase, false)]);
        assert_eq!(
            key.compare_values(&[text("A")], &[text("a")]),
            Ordering::Equal
        );
        assert_eq!(
            key.compare_values(&[text("A")], &[text("b")]),
            Ordering::Less
        );

        let key = KeyInfo::new(vec![KeyField::new(Collation::RTrim, false)]);
        assert_eq!(
            key.compare_values(&[text("a ")], &[text("a")]),
            Ordering::Equal
        );
    }

    #[test]
    fn descending_reverses_including_nulls() {
        let key = KeyInfo::new(vec![KeyField::new(Collation::Binary, true)]);
        assert_eq!(
            key.compare_values(&[Value::Integer(1)], &[Value::Integer(2)]),
            Ordering::Greater
        );
        // NULL sorts last when descending.
        assert_eq!(
            key.compare_values(&[Value::Null], &[Value::Integer(1)]),
            Ordering::Greater
        );
    }

    #[test]
    fn prefix_matching() {
        let key = KeyInfo::new(vec![KeyField::new(Collation::NoCase, false)]);
        assert!(key.matches_prefix(&[text("ab")], &[text("AB"), Value::Integer(7)]));
        assert!(!key.matches_prefix(&[text("ab")], &[text("ba"), Value::Integer(7)]));
        assert_eq!(
            key.compare_prefix(&[text("ab")], &[text("AB"), Value::Integer(7)]),
            Ordering::Equal
        );
    }

    #[test]
    fn null_and_nan_never_match_a_prefix() {
        let key = KeyInfo::empty();
        assert!(!key.matches_prefix(&[Value::Null], &[Value::Null]));
        assert!(!key.matches_prefix(&[Value::Real(f64::NAN)], &[Value::Real(f64::NAN)]));
        // Grouping/sorting still treats NULL and NaN as equal to each other.
        assert_eq!(
            Value::Null.sort_cmp_with(&Value::Real(f64::NAN), Collation::Binary),
            Ordering::Equal
        );
    }

    #[test]
    fn a_shorter_probe_sorts_first_even_with_descending_fields() {
        let key = KeyInfo::new(vec![KeyField::new(Collation::Binary, true)]);
        // The length tie-break is not reversed.
        assert_eq!(
            key.compare_values(
                &[Value::Integer(1)],
                &[Value::Integer(1), Value::Integer(2)]
            ),
            Ordering::Less
        );
    }

    #[test]
    fn records_compare_by_their_values() {
        let left = record::encode(&[Value::Integer(1), text("a")]);
        let right = record::encode(&[Value::Integer(1), text("b")]);
        assert_eq!(
            KeyInfo::empty().compare_records(&left, &right),
            Ordering::Less
        );
        let key = KeyInfo::new(vec![
            KeyField::ASC_BINARY,
            KeyField::new(Collation::Binary, true),
        ]);
        assert_eq!(key.compare_records(&left, &right), Ordering::Greater);
    }
}
