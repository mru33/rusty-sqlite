//! Per-field comparison rules for b-tree keys, SQLite's `KeyInfo`.
//!
//! Table b-trees order by rowid, but index keys are records whose fields may
//! each use a collation and a sort direction. An empty `KeyInfo` is the
//! plain ascending BINARY order.

use std::cmp::Ordering;

use super::{
    pager::TextEncoding,
    record::{self, Collation, Value},
};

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
    /// Text encoding of the records this key is compared in.
    encoding: TextEncoding,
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
        Self {
            fields,
            encoding: TextEncoding::Utf8,
        }
    }

    /// Sets the text encoding the compared records are stored in.
    #[must_use]
    pub fn with_encoding(mut self, encoding: TextEncoding) -> Self {
        self.encoding = encoding;
        self
    }

    /// The text encoding the compared records are stored in.
    #[must_use]
    pub fn encoding(&self) -> TextEncoding {
        self.encoding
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
            let mut ordering =
                left[index].sort_cmp_with_encoding(&right[index], collation, self.encoding);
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
        match (
            record::parse_with(left, self.encoding),
            record::parse_with(right, self.encoding),
        ) {
            (Ok(left), Ok(right)) => self.compare_values(&left, &right),
            // Overflow-truncated records fall back to a byte comparison.
            // For a single DESC BINARY field, reverse the byte order so the
            // fallback preserves the key's direction.
            _ => {
                let ord = left.cmp(right);
                if self.fields.len() == 1
                    && self.fields[0].descending
                    && self.fields[0].collation == Collation::Binary
                {
                    ord.reverse()
                } else {
                    ord
                }
            }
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
                value.compare_with_encoding(cell, self.field(index).collation, self.encoding)
                    == Some(Ordering::Equal)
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
            let mut ordering = value.sort_cmp_with_encoding(cell, collation, self.encoding);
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

    #[test]
    fn each_field_uses_its_own_collation() {
        let key = KeyInfo::new(vec![
            KeyField::new(Collation::NoCase, false),
            KeyField::new(Collation::RTrim, false),
            KeyField::new(Collation::Binary, false),
        ]);
        // Field 0 ignores ASCII case.
        assert_eq!(
            key.compare_values(
                &[text("A"), text("x"), text("q")],
                &[text("a"), text("x"), text("q")]
            ),
            Ordering::Equal
        );
        // Field 1 ignores trailing spaces.
        assert_eq!(
            key.compare_values(
                &[text("A"), text("x "), text("q")],
                &[text("a"), text("x"), text("q")]
            ),
            Ordering::Equal
        );
        // Field 2 is binary: case and trailing spaces matter.
        assert_eq!(
            key.compare_values(
                &[text("a"), text("x"), text("Q")],
                &[text("a"), text("x"), text("q")]
            ),
            Ordering::Less
        );
        assert_eq!(
            key.compare_values(
                &[text("a"), text("x"), text("q ")],
                &[text("a"), text("x"), text("q")]
            ),
            Ordering::Greater
        );
    }

    #[test]
    fn nocase_stops_at_a_nul_in_the_left_operand() {
        // SQLite's sqlite3_strnicmp stops when the left operand hits a NUL,
        // then compares lengths only if the folded bytes were equal.
        assert_eq!(Collation::NoCase.compare(b"a\0b", b"a\0c"), Ordering::Equal);
        assert_eq!(Collation::NoCase.compare(b"a\0b", b"ab"), Ordering::Less);
        assert_eq!(Collation::NoCase.compare(b"ab", b"a\0b"), Ordering::Greater);
        assert_eq!(Collation::NoCase.compare(b"AB", b"ab"), Ordering::Equal);
    }

    #[test]
    fn decimal_orders_text_as_numbers() {
        let cmp =
            |left: &str, right: &str| Collation::Decimal.compare(left.as_bytes(), right.as_bytes());
        assert_eq!(cmp("10", "9"), Ordering::Greater);
        assert_eq!(cmp("1.5", "1.10"), Ordering::Greater);
        assert_eq!(cmp("0010", "10"), Ordering::Equal);
        assert_eq!(cmp("+10", "10"), Ordering::Equal);
        assert_eq!(cmp(" 10", "10"), Ordering::Equal);
        assert_eq!(cmp("1e2", "100"), Ordering::Equal);
        assert_eq!(cmp("1.5e1", "15"), Ordering::Equal);
        // Negatives compare by magnitude, reversed.
        assert_eq!(cmp("-3", "-5"), Ordering::Greater);
        assert_eq!(cmp("-5", "-3"), Ordering::Less);
        assert_eq!(cmp("-3", "0"), Ordering::Less);
        assert_eq!(cmp("-3", "-3.0"), Ordering::Equal);
        // Non-numeric text parses as zero.
        assert_eq!(cmp("abc", ""), Ordering::Equal);
        assert_eq!(cmp("abc", "0.0"), Ordering::Equal);
    }

    #[test]
    fn uint_compares_embedded_integers_numerically() {
        let cmp =
            |left: &str, right: &str| Collation::Uint.compare(left.as_bytes(), right.as_bytes());
        assert_eq!(cmp("x00123y", "x123y"), Ordering::Equal);
        assert_eq!(cmp("x9y", "x10y"), Ordering::Less);
        assert_eq!(cmp("x10y", "x9y"), Ordering::Greater);
        assert_eq!(cmp("a", "b"), Ordering::Less);
        assert_eq!(cmp("a", "A"), Ordering::Greater);
        // Signs and decimal points are ordinary characters.
        assert_eq!(cmp("-123", "123"), Ordering::Less);
        assert_eq!(cmp("12.5", "12.10"), Ordering::Less);
        // Leading zeros do not change magnitude.
        assert_eq!(cmp("a0b", "a00b"), Ordering::Equal);
        assert_eq!(cmp("999", "1000"), Ordering::Less);
    }

    #[test]
    fn collation_names_round_trip() {
        for collation in super::super::record::BUILTIN_COLLATIONS {
            assert_eq!(Collation::from_name(collation.name().as_ref()), Some(collation));
        }
        assert_eq!(Collation::from_name("decimal"), Some(Collation::Decimal));
        assert_eq!(Collation::from_name("UiNt"), Some(Collation::Uint));
    }

    #[test]
    fn descending_reverses_only_its_own_field() {
        let key = KeyInfo::new(vec![
            KeyField::new(Collation::Binary, false),
            KeyField::new(Collation::Binary, true),
        ]);
        // The first field still ascends...
        assert_eq!(
            key.compare_values(
                &[Value::Integer(1), Value::Integer(2)],
                &[Value::Integer(2), Value::Integer(3)]
            ),
            Ordering::Less
        );
        // ...while the second descends.
        assert_eq!(
            key.compare_values(
                &[Value::Integer(1), Value::Integer(2)],
                &[Value::Integer(1), Value::Integer(3)]
            ),
            Ordering::Greater
        );
    }

    #[test]
    fn null_orders_first_ascending_and_last_descending() {
        for descending in [false, true] {
            let key = KeyInfo::new(vec![KeyField::new(Collation::Binary, descending)]);
            let null_first = if descending {
                Ordering::Greater
            } else {
                Ordering::Less
            };
            assert_eq!(
                key.compare_values(&[Value::Null], &[Value::Integer(1)]),
                null_first
            );
            assert_eq!(
                key.compare_values(&[Value::Integer(1)], &[Value::Null]),
                null_first.reverse()
            );
            assert_eq!(
                key.compare_values(&[Value::Null], &[Value::Null]),
                Ordering::Equal
            );
            // A NULL in an earlier field wins over every later field.
            let key = KeyInfo::new(vec![
                KeyField::new(Collation::Binary, descending),
                KeyField::new(Collation::Binary, false),
            ]);
            assert_eq!(
                key.compare_values(
                    &[Value::Null, Value::Integer(9)],
                    &[Value::Null, Value::Integer(1)]
                ),
                Ordering::Greater
            );
        }
    }

    #[test]
    fn numeric_and_text_follow_storage_class_order() {
        let key = KeyInfo::empty();
        assert_eq!(
            key.compare_values(&[Value::Integer(9)], &[text("0")]),
            Ordering::Less
        );
        assert_eq!(
            key.compare_values(&[Value::Real(9.5)], &[text("0")]),
            Ordering::Less
        );
        assert_eq!(
            key.compare_values(&[text("z")], &[Value::Blob(vec![0])]),
            Ordering::Less
        );
        assert_eq!(
            key.compare_values(&[Value::Null], &[Value::Integer(0)]),
            Ordering::Less
        );
        // Numbers compare numerically across storage classes.
        assert_eq!(
            key.compare_values(&[Value::Integer(1)], &[Value::Real(1.0)]),
            Ordering::Equal
        );
        assert_eq!(
            key.compare_values(&[Value::Integer(1)], &[Value::Real(1.5)]),
            Ordering::Less
        );
        assert_eq!(
            key.compare_values(&[Value::Integer(i64::MAX)], &[Value::Real(9.3e18)]),
            Ordering::Less
        );
        assert_eq!(
            key.compare_values(&[Value::Integer(i64::MIN)], &[Value::Real(-9.3e18)]),
            Ordering::Greater
        );
    }

    #[test]
    fn fields_past_the_key_default_to_ascending_binary() {
        let key = KeyInfo::new(vec![KeyField::new(Collation::NoCase, false)]);
        // The first field uses NOCASE; a field the key does not describe is
        // still compared, with the default ascending BINARY rule.
        assert_eq!(
            key.compare_values(
                &[text("A"), Value::Integer(1)],
                &[text("a"), Value::Integer(1)]
            ),
            Ordering::Equal
        );
        assert_eq!(
            key.compare_values(
                &[text("A"), Value::Integer(1)],
                &[text("a"), Value::Integer(2)]
            ),
            Ordering::Less
        );
        assert_eq!(
            key.compare_values(&[text("A"), text("b")], &[text("a"), text("a")]),
            Ordering::Greater
        );
        // A DESC key field does not make undescribed fields descending.
        let key = KeyInfo::new(vec![KeyField::new(Collation::Binary, true)]);
        assert_eq!(
            key.compare_values(
                &[Value::Integer(5), Value::Integer(1)],
                &[Value::Integer(5), Value::Integer(2)]
            ),
            Ordering::Less
        );
    }

    #[test]
    fn rowid_suffix_stays_ascending_after_a_descending_column() {
        let key = KeyInfo::new(vec![
            KeyField::new(Collation::Binary, true),
            KeyField::ASC_BINARY,
        ]);
        assert_eq!(
            key.compare_values(
                &[Value::Integer(5), Value::Integer(1)],
                &[Value::Integer(5), Value::Integer(2)]
            ),
            Ordering::Less
        );
    }

    #[test]
    fn compare_prefix_agrees_with_full_comparison_until_the_length_break() {
        let key = KeyInfo::new(vec![
            KeyField::new(Collation::NoCase, true),
            KeyField::new(Collation::RTrim, false),
        ]);
        let cell = [text("A "), text("x"), Value::Integer(7)];
        for len in 0..=cell.len() {
            let prefix = cell[..len].to_vec();
            let prefix_order = key.compare_prefix(&prefix, &cell);
            let full_order = key.compare_values(&prefix, &cell);
            if prefix_order == Ordering::Equal {
                // All prefix fields matched; only the length tie-break may
                // differ, and it never reports the prefix as greater.
                assert_ne!(full_order, Ordering::Greater, "len {len}");
            } else {
                assert_eq!(prefix_order, full_order, "len {len}");
            }
        }
        // A prefix that differs sorts exactly like the full comparison.
        assert_eq!(
            key.compare_prefix(&[text("b")], &cell),
            key.compare_values(&[text("b")], &cell)
        );
    }

    /// Deterministic xorshift64 PRNG: the cases reproduce exactly on every run.
    fn xorshift(state: &mut u64) -> u64 {
        let mut value = *state;
        value ^= value << 13;
        value ^= value >> 7;
        value ^= value << 17;
        *state = value;
        value
    }

    fn random_value(state: &mut u64) -> Value {
        const TEXTS: &[&str] = &[
            "", "a", "A", "a ", "a  ", "B", "b", "\0", "a\0b", "é", "漢", "z",
        ];
        match xorshift(state) % 5 {
            0 => Value::Null,
            1 => Value::Integer(xorshift(state) as i64),
            2 => Value::Real((xorshift(state) as i64) as f64 / 16.0),
            3 => Value::Text(TEXTS[(xorshift(state) as usize) % TEXTS.len()].to_owned()),
            _ => Value::Blob(
                (0..(xorshift(state) % 5))
                    .map(|_| xorshift(state) as u8)
                    .collect(),
            ),
        }
    }

    #[test]
    fn comparison_is_a_consistent_total_order() {
        let keys = [
            KeyInfo::empty(),
            KeyInfo::new(vec![
                KeyField::new(Collation::NoCase, true),
                KeyField::new(Collation::RTrim, true),
            ]),
            KeyInfo::new(vec![
                KeyField::new(Collation::RTrim, false),
                KeyField::new(Collation::Binary, true),
                KeyField::ASC_BINARY,
            ]),
        ];
        let mut state = 0x0bad_c0de_dead_beef;
        let items: Vec<Vec<Value>> = (0..30)
            .map(|_| (0..3).map(|_| random_value(&mut state)).collect())
            .collect();
        for key in &keys {
            for left in &items {
                for right in &items {
                    assert_eq!(
                        key.compare_values(left, right),
                        key.compare_values(right, left).reverse()
                    );
                }
            }
            let mut sorted = items.clone();
            sorted.sort_by(|left, right| key.compare_values(left, right));
            for pair in sorted.windows(2) {
                assert_ne!(key.compare_values(&pair[0], &pair[1]), Ordering::Greater);
            }
        }
    }

    #[test]
    fn compare_records_matches_compare_values() {
        let keys = [
            KeyInfo::empty(),
            KeyInfo::new(vec![
                KeyField::new(Collation::NoCase, true),
                KeyField::new(Collation::RTrim, false),
            ]),
            KeyInfo::new(vec![
                KeyField::new(Collation::Binary, true),
                KeyField::new(Collation::NoCase, true),
                KeyField::ASC_BINARY,
            ]),
        ];
        let mut state = 0x5eed_1234_5678_9abc;
        for _ in 0..300 {
            let left: Vec<Value> = (0..(xorshift(&mut state) % 4))
                .map(|_| random_value(&mut state))
                .collect();
            let right: Vec<Value> = (0..(xorshift(&mut state) % 4))
                .map(|_| random_value(&mut state))
                .collect();
            let encoded_left = record::encode(&left);
            let encoded_right = record::encode(&right);
            for key in &keys {
                assert_eq!(
                    key.compare_records(&encoded_left, &encoded_right),
                    key.compare_values(&left, &right),
                    "{left:?} vs {right:?}"
                );
            }
        }
    }

    #[test]
    fn empty_key_matches_the_record_module_order() {
        let mut state = 0xfeed_face_cafe_0001;
        for _ in 0..300 {
            let left: Vec<Value> = (0..(xorshift(&mut state) % 4))
                .map(|_| random_value(&mut state))
                .collect();
            let right: Vec<Value> = (0..(xorshift(&mut state) % 4))
                .map(|_| random_value(&mut state))
                .collect();
            assert_eq!(
                KeyInfo::empty().compare_values(&left, &right),
                record::compare_records(&record::encode(&left), &record::encode(&right)),
                "{left:?} vs {right:?}"
            );
        }
    }
}
