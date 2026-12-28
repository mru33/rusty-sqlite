//! Conservative prefiltering of record payloads before they are decoded.
//!
//! A [`RecordPrefilter`] is a conjunction of simple predicates over direct
//! stored columns. It can reject a row without allocating any [`Value`], but
//! it only rejects a row when the row is definitely not `TRUE`; anything it
//! does not understand (NULLs, non-text values in `LIKE`, non-integer values
//! in integer comparisons, UTF-16 text) is passed through to the full
//! [`Filter`](crate::exec::vector::filter::Filter), which remains the sole
//! authority for SQL three-valued logic, affinity, collation and errors.
//!
//! Callers must only add a term when the full filter would evaluate it
//! identically on the decoded value:
//!
//! - the physical field is a direct stored column (not a rowid alias, a
//!   default-filled column, or a computed/expression column),
//! - for integer comparisons and `BETWEEN`, the constant is an exact
//!   [`Value::Integer`], and the column's affinity is one for which an integer
//!   stays an integer (none/`Blob`, `Numeric`, `Integer`; not `Text` or
//!   `Real`),
//! - for `LIKE`, the matcher is one of the filter's ASCII literal/prefix
//!   matchers (no active `ESCAPE`, no NUL, no `%`/`_` wildcards, ASCII only),
//! - every conjunct of a top-level `AND` is safe: do not derive a prefilter
//!   from only part of an `AND` whose skipped conjunct could run first and
//!   error or produce a different result.

use std::cmp::Ordering;

use crate::{
    error::{Error, Result},
    exec::vector::ColumnLayout,
    sql::ast::{BinaryOp, Expr, Literal, UnaryOp},
    storage::{
        pager::TextEncoding,
        record::{visit_fields, Affinity, FieldTarget, RawField},
    },
};

/// One compiled raw-record predicate term.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RawTerm {
    /// ASCII `LIKE 'prefix%'` (case-insensitive ASCII prefix match).
    LikePrefix(Vec<u8>),
    /// ASCII `LIKE 'literal'` (exact literal match, including the trailing
    /// NUL rule of SQLite's `LIKE`).
    LikeExact(Vec<u8>),
    /// Integer comparison. When `reversed` is true the predicate was written
    /// with the constant on the left (`constant op column`).
    CompareInt {
        /// Comparison operator (`=`, `!=`, `<`, `<=`, `>`, `>=`).
        op: BinaryOp,
        /// Whether the constant originally appeared on the left.
        reversed: bool,
        /// Integer literal.
        constant: i64,
    },
    /// Integer `BETWEEN low AND high`, or `NOT BETWEEN` when `not` is true.
    BetweenInt {
        /// Inclusive lower bound.
        low: i64,
        /// Inclusive upper bound.
        high: i64,
        /// Whether this is `NOT BETWEEN`.
        not: bool,
    },
}

/// A predicate that can be offered to [`RecordPrefilter::compile`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RawPredicate {
    /// A constant `TRUE` conjunct, which contributes no term.
    ConstantTrue,
    /// ASCII `LIKE 'prefix%'` on `column`.
    LikePrefix {
        /// Physical field index.
        column: usize,
        /// Literal prefix bytes (ASCII, no NUL or wildcards).
        prefix: Vec<u8>,
    },
    /// ASCII `LIKE 'literal'` on `column`.
    LikeExact {
        /// Physical field index.
        column: usize,
        /// Literal bytes (ASCII, no NUL or wildcards).
        literal: Vec<u8>,
    },
    /// Integer comparison on `column`.
    CompareInt {
        /// Physical field index.
        column: usize,
        /// Comparison operator.
        op: BinaryOp,
        /// Integer literal.
        constant: i64,
        /// Whether the literal was on the left of the operator.
        reversed: bool,
    },
    /// Integer `BETWEEN`/`NOT BETWEEN` on `column`.
    BetweenInt {
        /// Physical field index.
        column: usize,
        /// Inclusive lower bound.
        low: i64,
        /// Inclusive upper bound.
        high: i64,
        /// Whether this is `NOT BETWEEN`.
        not: bool,
    },
}

/// The ASCII `LIKE` pattern shapes the raw-record prefilter can evaluate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PrefilterLikePattern {
    /// ASCII `LIKE 'prefix%'` (one or more trailing `%`, empty prefix allowed).
    Prefix(Vec<u8>),
    /// ASCII `LIKE 'literal'` with no wildcards.
    Exact(Vec<u8>),
}

/// Classifies a constant `LIKE` pattern for the raw-record prefilter.
///
/// Returns `None` when the pattern is non-ASCII, contains a NUL, exceeds the
/// LIKE pattern limit, or is not an exact literal or a literal prefix followed
/// only by `%` wildcards. This is the single owner of the prefilter's LIKE
/// eligibility rules, shared by the scalar and vector compiler frontends.
pub(crate) fn classify_like_pattern(pattern: &str) -> Option<PrefilterLikePattern> {
    if !pattern.is_ascii()
        || pattern.contains('\0')
        || crate::exec::executor::check_like_pattern(pattern).is_err()
    {
        return None;
    }
    let bytes = pattern.as_bytes();
    let Some(first_wildcard) = bytes
        .iter()
        .position(|&byte| byte == b'%' || byte == b'_')
    else {
        return valid_like_literal(bytes).then(|| PrefilterLikePattern::Exact(bytes.to_vec()));
    };
    if bytes[first_wildcard] != b'%'
        || !bytes[first_wildcard..].iter().all(|&byte| byte == b'%')
    {
        return None;
    }
    let prefix = &bytes[..first_wildcard];
    valid_like_literal(prefix).then(|| PrefilterLikePattern::Prefix(prefix.to_vec()))
}

impl RawPredicate {
    /// Builds an ASCII `LIKE` predicate for a constant pattern when it is one
    /// of the prefilter's supported exact/prefix shapes.
    pub(crate) fn like(column: usize, pattern: &str) -> Option<Self> {
        match classify_like_pattern(pattern)? {
            PrefilterLikePattern::Prefix(prefix) => Some(Self::LikePrefix { column, prefix }),
            PrefilterLikePattern::Exact(literal) => Some(Self::LikeExact { column, literal }),
        }
    }

    /// Builds an integer comparison predicate when `op` is one of the six
    /// comparison operators.
    pub(crate) fn compare_int(
        column: usize,
        op: BinaryOp,
        constant: i64,
        reversed: bool,
    ) -> Option<Self> {
        is_comparison_op(op).then_some(Self::CompareInt {
            column,
            op,
            constant,
            reversed,
        })
    }

    /// Builds an integer `BETWEEN`/`NOT BETWEEN` predicate.
    pub(crate) fn between_int(column: usize, low: i64, high: i64, not: bool) -> Self {
        Self::BetweenInt {
            column,
            low,
            high,
            not,
        }
    }
}

/// All terms for one physical column.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PrefilterColumn {
    column: usize,
    terms: Vec<RawTerm>,
}

/// A compiled conjunction of terms that can reject a raw record early.
///
/// The columns are kept sorted by physical field index, so
/// [`RecordPrefilter::matches`] can pass sorted [`FieldTarget`]s to
/// [`visit_fields`] and use its cursor fast path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecordPrefilter {
    columns: Vec<PrefilterColumn>,
    /// Cached [`FieldTarget`]s matching `columns` one-to-one, kept sorted by
    /// physical field index so [`RecordPrefilter::matches`] can pass this
    /// slice directly to `visit_fields` without allocating.
    targets: Vec<FieldTarget>,
}

impl RecordPrefilter {
    /// Creates an empty prefilter, which keeps every valid record.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Compiles a conjunction from predicate descriptors.
    ///
    /// Returns `None` when any predicate has an unsupported operator or
    /// literal (for example a non-ASCII, NUL or wildcard `LIKE` literal, or
    /// a non-comparison operator for an integer comparison).
    #[must_use]
    pub fn compile(predicates: &[RawPredicate]) -> Option<Self> {
        let mut prefilter = Self::new();
        for predicate in predicates {
            match predicate {
                RawPredicate::ConstantTrue => {}
                RawPredicate::LikePrefix { column, prefix } => {
                    if !prefilter.add_like_prefix(*column, prefix) {
                        return None;
                    }
                }
                RawPredicate::LikeExact { column, literal } => {
                    if !prefilter.add_like_exact(*column, literal) {
                        return None;
                    }
                }
                RawPredicate::CompareInt {
                    column,
                    op,
                    constant,
                    reversed,
                } => {
                    if !prefilter.add_compare_int(*column, *op, *constant, *reversed) {
                        return None;
                    }
                }
                RawPredicate::BetweenInt {
                    column,
                    low,
                    high,
                    not,
                } => {
                    if !prefilter.add_between_int(*column, *low, *high, *not) {
                        return None;
                    }
                }
            }
        }
        Some(prefilter)
    }

    /// Whether no terms have been added.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.columns.is_empty()
    }

    /// Total number of compiled terms.
    #[must_use]
    pub fn term_count(&self) -> usize {
        self.columns.iter().map(|column| column.terms.len()).sum()
    }

    /// Whether any term references `column`.
    #[must_use]
    pub fn has_column(&self, column: usize) -> bool {
        self.columns
            .binary_search_by_key(&column, |entry| entry.column)
            .is_ok()
    }

    /// Physical column indexes referenced by this prefilter, in ascending
    /// order.
    pub fn columns(&self) -> impl Iterator<Item = usize> + '_ {
        self.columns.iter().map(|entry| entry.column)
    }

    /// Adds a precompiled term for `column`.
    ///
    /// Returns `false` (and changes nothing) if the term is not one of the
    /// conservative, supported terms. The builder validates literals so a
    /// misclassified term can never make the prefilter reject a matching row.
    pub fn add_term(&mut self, column: usize, term: RawTerm) -> bool {
        let valid = match &term {
            RawTerm::LikePrefix(literal) => valid_like_literal(literal),
            RawTerm::LikeExact(literal) => valid_like_literal(literal),
            RawTerm::CompareInt { op, .. } => is_comparison_op(*op),
            RawTerm::BetweenInt { .. } => true,
        };
        if !valid {
            return false;
        }
        match self
            .columns
            .binary_search_by_key(&column, |entry| entry.column)
        {
            Ok(index) => self.columns[index].terms.push(term),
            Err(index) => {
                self.columns.insert(
                    index,
                    PrefilterColumn {
                        column,
                        terms: vec![term],
                    },
                );
                self.rebuild_targets();
            }
        }
        true
    }

    /// Rebuilds the cached [`FieldTarget`]s from `columns` after the set of
    /// referenced columns changes.
    fn rebuild_targets(&mut self) {
        self.targets.clear();
        for (out, entry) in self.columns.iter().enumerate() {
            self.targets.push(FieldTarget {
                field: entry.column,
                out,
            });
        }
    }

    /// Adds an ASCII `LIKE 'prefix%'` term.
    ///
    /// Returns `false` when `prefix` is not a valid literal prefix (non-ASCII,
    /// NUL, or a `%`/`_` wildcard byte).
    pub fn add_like_prefix(&mut self, column: usize, prefix: impl AsRef<[u8]>) -> bool {
        self.add_term(column, RawTerm::LikePrefix(prefix.as_ref().to_vec()))
    }

    /// Adds an ASCII `LIKE 'literal'` term.
    ///
    /// Returns `false` when `literal` is not a valid literal pattern
    /// (non-ASCII, NUL, or a `%`/`_` wildcard byte).
    pub fn add_like_exact(&mut self, column: usize, literal: impl AsRef<[u8]>) -> bool {
        self.add_term(column, RawTerm::LikeExact(literal.as_ref().to_vec()))
    }

    /// Adds an integer comparison term.
    ///
    /// Returns `false` unless `op` is `=`, `!=`, `<`, `<=`, `>` or `>=`.
    pub fn add_compare_int(
        &mut self,
        column: usize,
        op: BinaryOp,
        constant: i64,
        reversed: bool,
    ) -> bool {
        self.add_term(
            column,
            RawTerm::CompareInt {
                op,
                reversed,
                constant,
            },
        )
    }

    /// Adds an integer `BETWEEN`/`NOT BETWEEN` term.
    pub fn add_between_int(&mut self, column: usize, low: i64, high: i64, not: bool) -> bool {
        self.add_term(column, RawTerm::BetweenInt { low, high, not })
    }

    /// Evaluates one borrowed field against every term compiled for `column`.
    ///
    /// Returns `true` when the row may match (including when the field is
    /// missing, NULL, of an unsupported type, or the encoding is not UTF-8),
    /// and `false` only when a term definitively rejects the row. Structural
    /// record errors and invalid UTF-8 in an inspected text field are
    /// returned as `Err`, exactly like the record decode APIs.
    pub fn may_match(
        &self,
        column: usize,
        raw: &RawField<'_>,
        encoding: TextEncoding,
    ) -> Result<bool> {
        let Ok(index) = self
            .columns
            .binary_search_by_key(&column, |entry| entry.column)
        else {
            return Ok(true);
        };
        eval_terms::<true>(&self.columns[index].terms, raw, encoding)
    }

    /// Evaluates the terms for prefilter column `index` without re-validating
    /// text bytes.
    ///
    /// The caller must validate any decoded UTF-8 text in the same record
    /// position before reporting a successful result (or before moving on to a
    /// later field), so invalid UTF-8 still reports the eager-decode error.
    #[inline]
    pub(crate) fn may_match_validated_at(
        &self,
        index: usize,
        raw: &RawField<'_>,
        encoding: TextEncoding,
    ) -> Result<bool> {
        let Some(entry) = self.columns.get(index) else {
            return Ok(true);
        };
        eval_terms::<false>(&entry.terms, raw, encoding)
    }

    /// Evaluates the prefilter against a complete record payload.
    ///
    /// `true` means "may be TRUE, keep the row"; `false` means "definitely
    /// not TRUE". The whole record is validated by
    /// [`visit_fields`](crate::storage::record::visit_fields), even when a
    /// term rejects an earlier field, so structural errors are never hidden.
    pub fn matches(&self, payload: &[u8], encoding: TextEncoding) -> Result<bool> {
        let mut kept = true;
        visit_fields(payload, &self.targets, |target, raw| {
            // Evaluate every matching field, even after a rejection, so an
            // invalid UTF-8 error in a later inspected LIKE field is still
            // reported like eager decode would.
            if !eval_terms::<true>(&self.columns[target.out].terms, &raw, encoding)? {
                kept = false;
            }
            Ok(())
        })?;
        Ok(kept)
    }
}

/// Evaluates every term for one column against one raw field, stopping at the
/// first definitive rejection.
///
/// Returns `Ok(true)` when all terms are inconclusive or match, and `Ok(false)`
/// only when one term definitively rejects the row. When `VALIDATE` is false,
/// callers must validate inspected UTF-8 text themselves.
#[inline]
fn eval_terms<const VALIDATE: bool>(
    terms: &[RawTerm],
    raw: &RawField<'_>,
    encoding: TextEncoding,
) -> Result<bool> {
    for term in terms {
        if !eval_term::<VALIDATE>(term, raw, encoding)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Evaluates one term against one raw field.
///
/// Returns `Ok(true)` for every case the term does not understand, so the
/// prefilter stays conservative.
#[inline]
fn eval_term<const VALIDATE: bool>(
    term: &RawTerm,
    raw: &RawField<'_>,
    encoding: TextEncoding,
) -> Result<bool> {
    match term {
        RawTerm::LikePrefix(literal) => eval_like::<VALIDATE>(raw, encoding, literal, true),
        RawTerm::LikeExact(literal) => eval_like::<VALIDATE>(raw, encoding, literal, false),
        RawTerm::CompareInt {
            op,
            reversed,
            constant,
        } => {
            let Some(value) = raw_integer(raw) else {
                return Ok(true);
            };
            let ordering = if *reversed {
                constant.cmp(&value)
            } else {
                value.cmp(constant)
            };
            Ok(compare_op(*op, ordering))
        }
        RawTerm::BetweenInt { low, high, not } => {
            let Some(value) = raw_integer(raw) else {
                return Ok(true);
            };
            let inside = value >= *low && value <= *high;
            Ok(if *not { !inside } else { inside })
        }
    }
}

/// Extracts an integer from raw serial types 1..=6, 8 and 9.
///
/// This mirrors what `record::decode` would produce for those serial types.
/// REAL, TEXT, BLOB, NULL and reserved serial types return `None`.
#[inline]
fn raw_integer(raw: &RawField<'_>) -> Option<i64> {
    match raw.serial_type {
        1..=6 => Some(read_signed_be(raw.bytes)),
        8 => Some(0),
        9 => Some(1),
        _ => None,
    }
}

/// Reads a big-endian two's-complement integer of 1 to 8 bytes.
#[inline]
fn read_signed_be(bytes: &[u8]) -> i64 {
    match bytes.len() {
        1 => i64::from(bytes[0] as i8),
        2 => i64::from(i16::from_be_bytes([bytes[0], bytes[1]])),
        3 => {
            let raw = i32::from_be_bytes([bytes[0], bytes[1], bytes[2], 0]);
            i64::from(raw >> 8)
        }
        4 => i64::from(i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])),
        6 => {
            let raw = u64::from_be_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], 0, 0,
            ]);
            (raw as i64) >> 16
        }
        8 => i64::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]),
        _ => {
            let mut value: i64 = 0;
            for &byte in bytes {
                value = (value << 8) | i64::from(byte);
            }
            let bits = bytes.len() * 8;
            if bits < 64 && bytes.first().is_some_and(|byte| byte & 0x80 != 0) {
                value -= 1 << bits;
            }
            value
        }
    }
}

/// Validates UTF-8 text bytes, fast-pathing the common all-ASCII case.
///
/// Returns the same error as `record::decode_text` for invalid UTF-8.
#[inline]
pub(crate) fn validate_utf8_text(bytes: &[u8]) -> Result<()> {
    if bytes.is_ascii() {
        return Ok(());
    }
    std::str::from_utf8(bytes)
        .map(|_| ())
        .map_err(|_| Error::Unsupported("non-UTF-8 text"))
}

/// Evaluates a `LIKE` prefix/exact term against a raw field.
///
/// Only UTF-8 TEXT fields are inspected. NULL, numeric, blob, missing and
/// UTF-16 fields are kept for the full filter. Invalid UTF-8 in an inspected
/// text field is the same error `record::decode_text` reports.
#[inline]
fn eval_like<const VALIDATE: bool>(
    raw: &RawField<'_>,
    encoding: TextEncoding,
    literal: &[u8],
    prefix: bool,
) -> Result<bool> {
    if encoding != TextEncoding::Utf8 || !raw.is_text() {
        return Ok(true);
    }
    if VALIDATE {
        validate_utf8_text(raw.bytes)?;
    }
    let bytes = raw.bytes;
    let matched = if prefix {
        // A NUL before the prefix end fails naturally because the literal has
        // no NUL.
        bytes.len() >= literal.len() && ascii_eq_ignore_case(&bytes[..literal.len()], literal)
    } else if bytes.len() < literal.len() || !ascii_eq_ignore_case(&bytes[..literal.len()], literal)
    {
        false
    } else {
        // The first NUL must land exactly after the literal.
        bytes.len() == literal.len() || bytes[literal.len()] == 0
    };
    Ok(matched)
}

/// Whether a LIKE literal can be matched with the ASCII literal fast path.
fn valid_like_literal(literal: &[u8]) -> bool {
    literal.is_ascii()
        && !literal.contains(&0)
        && !literal.contains(&b'%')
        && !literal.contains(&b'_')
}

/// Whether a column of `affinity` keeps stored integers comparable as integers
/// in the full filter (`Blob`, `Numeric` and `Integer` are safe; `Text` and
/// `Real` convert or compare differently).
pub(crate) fn integer_prefilter_affinity(affinity: Affinity) -> bool {
    matches!(
        affinity,
        Affinity::Blob | Affinity::Numeric | Affinity::Integer
    )
}

/// Whether an ASCII `LIKE` prefilter is safe for a column of `affinity`.
///
/// `Real` affinity rewrites decoded integers/values after decode, so it is
/// excluded; the other affinities do not alter the text bytes `LIKE` inspects.
pub(crate) fn like_prefilter_affinity(affinity: Affinity) -> bool {
    matches!(
        affinity,
        Affinity::Blob | Affinity::Text | Affinity::Numeric | Affinity::Integer
    )
}

/// The declared affinity of a direct column in `layout`, or `None` if the
/// column index is not part of the layout. Missing entries default to `Blob`.
pub(crate) fn layout_affinity(layout: &ColumnLayout, column: usize) -> Option<Affinity> {
    (column < layout.columns.len())
        .then(|| layout.affinities.get(column).copied().unwrap_or_default())
}

/// Whether `expr` is an integer literal (allowing parentheses and unary
/// plus/minus), matching how the filter compiler marks integer constants.
pub(crate) fn is_integer_literal(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(Literal::Integer(_)) => true,
        Expr::Parenthesized(inner) => is_integer_literal(inner),
        Expr::Unary {
            op: UnaryOp::Plus | UnaryOp::Minus,
            expr: inner,
        } => is_integer_literal(inner),
        _ => false,
    }
}

/// Extracts an exact integer literal (allowing parentheses and unary plus/
/// minus around one).
pub(crate) fn integer_literal(expr: &Expr) -> Option<i64> {
    match expr {
        Expr::Parenthesized(inner) => integer_literal(inner),
        Expr::Literal(Literal::Integer(value)) => Some(*value),
        Expr::Unary {
            op: UnaryOp::Minus,
            expr,
        } => integer_literal(expr)?.checked_neg(),
        Expr::Unary {
            op: UnaryOp::Plus,
            expr,
        } => integer_literal(expr),
        _ => None,
    }
}

/// Whether `op` is one of the six comparison operators.
pub(crate) fn is_comparison_op(op: BinaryOp) -> bool {
    matches!(
        op,
        BinaryOp::Eq
            | BinaryOp::NotEq
            | BinaryOp::Lt
            | BinaryOp::LtEq
            | BinaryOp::Gt
            | BinaryOp::GtEq
    )
}

/// Applies a comparison operator to an ordering.
fn compare_op(op: BinaryOp, ordering: Ordering) -> bool {
    match op {
        BinaryOp::Eq => ordering == Ordering::Equal,
        BinaryOp::NotEq => ordering != Ordering::Equal,
        BinaryOp::Lt => ordering == Ordering::Less,
        BinaryOp::LtEq => ordering != Ordering::Greater,
        BinaryOp::Gt => ordering == Ordering::Greater,
        BinaryOp::GtEq => ordering != Ordering::Less,
        _ => false,
    }
}

/// ASCII case-insensitive byte comparison, matching SQLite's LIKE folding.
#[inline]
fn ascii_eq_ignore_case(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left.iter().zip(right).all(|(&left, &right)| {
            left == right || ((left ^ right) == 0x20 && left.is_ascii_alphabetic())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::record::{encode, encode_with, raw_field, Value};

    /// Builds a record assuming every serial type fits in one header byte.
    fn manual_record(serial_types: &[u64], body: &[u8]) -> Vec<u8> {
        let mut out = vec![0u8; serial_types.len() + 1];
        for (index, serial_type) in serial_types.iter().enumerate() {
            assert!(*serial_type < 128);
            out[index + 1] = u8::try_from(*serial_type).unwrap();
        }
        out[0] = u8::try_from(serial_types.len() + 1).unwrap();
        out.extend_from_slice(body);
        out
    }

    fn single(value: Value) -> Vec<u8> {
        encode(&[value])
    }

    fn compare_prefilter(op: BinaryOp, constant: i64, reversed: bool) -> RecordPrefilter {
        let mut prefilter = RecordPrefilter::new();
        assert!(prefilter.add_compare_int(0, op, constant, reversed));
        prefilter
    }

    fn between_prefilter(low: i64, high: i64, not: bool) -> RecordPrefilter {
        let mut prefilter = RecordPrefilter::new();
        assert!(prefilter.add_between_int(0, low, high, not));
        prefilter
    }

    fn like_prefilter(literal: &str, prefix: bool) -> RecordPrefilter {
        let mut prefilter = RecordPrefilter::new();
        let added = if prefix {
            prefilter.add_like_prefix(0, literal)
        } else {
            prefilter.add_like_exact(0, literal)
        };
        assert!(added, "test literal must be valid: {literal:?}");
        prefilter
    }

    #[test]
    fn integer_comparisons_cover_every_operator_and_serial_width() {
        let cases: [(i64, u64); 10] = [
            (0, 8),
            (1, 9),
            (-1, 1),
            (127, 1),
            (-128, 1),
            (32_767, 2),
            (-32_768, 2),
            (8_388_607, 3),
            (-(1 << 39), 5),
            (i64::MAX, 6),
        ];
        for (value, _) in cases {
            let payload = single(Value::Integer(value));
            let expected = [
                (BinaryOp::Eq, value == 42, false),
                (BinaryOp::NotEq, value != 42, false),
                (BinaryOp::Lt, value < 42, false),
                (BinaryOp::LtEq, value <= 42, false),
                (BinaryOp::Gt, value > 42, false),
                (BinaryOp::GtEq, value >= 42, false),
                (BinaryOp::Eq, 42 == value, true),
                (BinaryOp::NotEq, 42 != value, true),
                (BinaryOp::Lt, 42 < value, true),
                (BinaryOp::LtEq, 42 <= value, true),
                (BinaryOp::Gt, 42 > value, true),
                (BinaryOp::GtEq, 42 >= value, true),
            ];
            for (op, keep, reversed) in expected {
                let prefilter = compare_prefilter(op, 42, reversed);
                assert_eq!(
                    prefilter.matches(&payload, TextEncoding::Utf8).unwrap(),
                    keep,
                    "value={value} op={op:?} reversed={reversed}"
                );
            }
        }
    }

    #[test]
    fn integer_comparisons_handle_extreme_bounds() {
        let min = single(Value::Integer(i64::MIN));
        let max = single(Value::Integer(i64::MAX));

        assert!(!compare_prefilter(BinaryOp::Lt, i64::MIN, false)
            .matches(&min, TextEncoding::Utf8)
            .unwrap());
        assert!(compare_prefilter(BinaryOp::Eq, i64::MIN, false)
            .matches(&min, TextEncoding::Utf8)
            .unwrap());
        assert!(!compare_prefilter(BinaryOp::Gt, i64::MAX, false)
            .matches(&max, TextEncoding::Utf8)
            .unwrap());
        assert!(compare_prefilter(BinaryOp::Eq, i64::MAX, false)
            .matches(&max, TextEncoding::Utf8)
            .unwrap());
        assert!(compare_prefilter(BinaryOp::Gt, i64::MIN, false)
            .matches(&max, TextEncoding::Utf8)
            .unwrap());
        assert!(compare_prefilter(BinaryOp::Lt, i64::MAX, false)
            .matches(&min, TextEncoding::Utf8)
            .unwrap());
    }

    #[test]
    fn integer_comparisons_keep_non_integer_null_and_missing_values() {
        let prefilter = compare_prefilter(BinaryOp::Eq, 10, false);
        for value in [
            Value::Null,
            Value::Real(10.0),
            Value::Text("10".into()),
            Value::Blob(vec![10]),
        ] {
            let payload = single(value.clone());
            assert!(
                prefilter.matches(&payload, TextEncoding::Utf8).unwrap(),
                "conservative pass for {value:?}"
            );
        }

        // Missing trailing field is NULL/absent and must be kept.
        let payload = single(Value::Integer(10));
        let mut missing = RecordPrefilter::new();
        assert!(missing.add_compare_int(5, BinaryOp::Eq, 10, false));
        assert!(missing.matches(&payload, TextEncoding::Utf8).unwrap());

        // Reserved NULL serial types 10 and 11 are not integers.
        let reserved = manual_record(&[10, 11], &[]);
        let mut both = RecordPrefilter::new();
        assert!(both.add_compare_int(0, BinaryOp::NotEq, 0, false));
        assert!(both.add_compare_int(1, BinaryOp::Gt, 0, false));
        assert!(both.matches(&reserved, TextEncoding::Utf8).unwrap());
    }

    #[test]
    fn between_and_not_between_on_integers() {
        let between = between_prefilter(5, 10, false);
        let not_between = between_prefilter(5, 10, true);
        for (value, inside) in [(5, true), (10, true), (7, true), (4, false), (11, false)] {
            let payload = single(Value::Integer(value));
            assert_eq!(
                between.matches(&payload, TextEncoding::Utf8).unwrap(),
                inside,
                "BETWEEN value={value}"
            );
            assert_eq!(
                not_between.matches(&payload, TextEncoding::Utf8).unwrap(),
                !inside,
                "NOT BETWEEN value={value}"
            );
        }
        for value in [
            Value::Null,
            Value::Real(7.0),
            Value::Text("7".into()),
            Value::Blob(vec![7]),
        ] {
            let payload = single(value.clone());
            assert!(between.matches(&payload, TextEncoding::Utf8).unwrap());
            assert!(not_between.matches(&payload, TextEncoding::Utf8).unwrap());
        }

        // Missing field is kept.
        let payload = single(Value::Integer(7));
        let mut missing = RecordPrefilter::new();
        assert!(missing.add_between_int(3, 2, 9, false));
        assert!(missing.matches(&payload, TextEncoding::Utf8).unwrap());

        // Reversed bounds: the positive form is false for every integer, the
        // negated form is true for every integer.
        let reversed = between_prefilter(5, 2, false);
        let reversed_not = between_prefilter(5, 2, true);
        for value in [i64::MIN, 2, 5, i64::MAX] {
            let payload = single(Value::Integer(value));
            assert!(!reversed.matches(&payload, TextEncoding::Utf8).unwrap());
            assert!(reversed_not.matches(&payload, TextEncoding::Utf8).unwrap());
        }
    }

    #[test]
    fn like_prefix_matches_ascii_case_insensitively_and_rejects_mismatches() {
        let prefilter = like_prefilter("abc", true);
        for (text, keep) in [
            ("abcdef", true),
            ("ABCdef", true),
            ("abc", true),
            ("ab", false),
            ("abX", false),
            ("abcd", true),
            ("", false),
            ("éabc", false),
            ("abcé", true),
        ] {
            let payload = single(Value::Text(text.into()));
            assert_eq!(
                prefilter.matches(&payload, TextEncoding::Utf8).unwrap(),
                keep,
                "prefix text={text:?}"
            );
        }

        // Empty prefix matches every text value.
        let empty = like_prefilter("", true);
        for text in ["", "x", "abc", "é"] {
            let payload = single(Value::Text(text.into()));
            assert!(empty.matches(&payload, TextEncoding::Utf8).unwrap());
        }
    }

    #[test]
    fn like_exact_and_embedded_nul_rules() {
        let exact = like_prefilter("abc", false);
        for (text, keep) in [
            ("abc", true),
            ("ABC", true),
            ("abc\0suffix", true),
            ("abc\0", true),
            ("abcd", false),
            ("ab", false),
            ("", false),
            ("ab\0c", false),
        ] {
            let payload = single(Value::Text(text.into()));
            assert_eq!(
                exact.matches(&payload, TextEncoding::Utf8).unwrap(),
                keep,
                "exact text={text:?}"
            );
        }

        // Exact empty literal matches empty text or text starting with NUL.
        let empty = like_prefilter("", false);
        assert!(empty
            .matches(&single(Value::Text(String::new())), TextEncoding::Utf8)
            .unwrap());
        assert!(empty
            .matches(&single(Value::Text("\0x".into())), TextEncoding::Utf8)
            .unwrap());
        assert!(!empty
            .matches(&single(Value::Text("x".into())), TextEncoding::Utf8)
            .unwrap());

        // Prefix stops at an embedded NUL because the literal has no NUL.
        let prefix = like_prefilter("abc", true);
        assert!(prefix
            .matches(&single(Value::Text("abc\0def".into())), TextEncoding::Utf8)
            .unwrap());
        assert!(!prefix
            .matches(&single(Value::Text("ab\0c".into())), TextEncoding::Utf8)
            .unwrap());
    }

    #[test]
    fn like_keeps_non_text_null_missing_and_utf16() {
        let prefix = like_prefilter("abc", true);
        let exact = like_prefilter("abc", false);
        for value in [
            Value::Null,
            Value::Integer(123),
            Value::Real(1.5),
            Value::Blob(b"abcdef".to_vec()),
        ] {
            let payload = single(value.clone());
            assert!(
                prefix.matches(&payload, TextEncoding::Utf8).unwrap(),
                "prefix keeps {value:?}"
            );
            assert!(
                exact.matches(&payload, TextEncoding::Utf8).unwrap(),
                "exact keeps {value:?}"
            );
        }

        // Missing trailing field.
        let mut missing = RecordPrefilter::new();
        assert!(missing.add_like_prefix(4, "abc"));
        assert!(missing
            .matches(&single(Value::Text("abcdef".into())), TextEncoding::Utf8)
            .unwrap());

        // UTF-16 databases are left to the full filter, even for text that
        // would not match the ASCII prefix.
        for encoding in [TextEncoding::Utf16Le, TextEncoding::Utf16Be] {
            let payload = encode_with(&[Value::Text("zzz".into())], encoding);
            assert!(prefix.matches(&payload, encoding).unwrap());
            assert!(exact.matches(&payload, encoding).unwrap());
        }
    }

    #[test]
    fn like_backslash_is_literal_and_validates_pattern_bytes() {
        let mut prefilter = RecordPrefilter::new();
        assert!(prefilter.add_like_prefix(0, "a\\"));
        assert!(prefilter
            .matches(&single(Value::Text("a\\b".into())), TextEncoding::Utf8)
            .unwrap());
        assert!(!prefilter
            .matches(&single(Value::Text("ab".into())), TextEncoding::Utf8)
            .unwrap());

        // No ESCAPE clause: a backslash does not escape a wildcard.
        let mut rejected = RecordPrefilter::new();
        assert!(!rejected.add_like_prefix(0, "a\\%"));
        assert!(!rejected.add_like_prefix(0, "a\\_"));

        let mut prefilter = RecordPrefilter::new();
        // Non-ASCII, NUL and wildcard bytes are not valid literal patterns.
        for bad in ["é", "a\0b", "a%", "a_b"] {
            assert!(!prefilter.add_like_prefix(0, bad), "prefix {bad:?}");
            assert!(!prefilter.add_like_exact(0, bad), "exact {bad:?}");
            assert!(prefilter.is_empty());
        }
        assert!(!prefilter.add_term(0, RawTerm::LikePrefix(b"a%".to_vec())));
        assert!(!prefilter.add_term(0, RawTerm::LikeExact(b"a\0".to_vec())));
        assert!(prefilter.is_empty());
    }

    #[test]
    fn builder_rejects_non_comparison_operators() {
        let mut prefilter = RecordPrefilter::new();
        for op in [
            BinaryOp::Add,
            BinaryOp::Sub,
            BinaryOp::Mul,
            BinaryOp::Div,
            BinaryOp::Rem,
            BinaryOp::Concat,
            BinaryOp::Is,
            BinaryOp::IsNot,
            BinaryOp::And,
            BinaryOp::Or,
        ] {
            assert!(!prefilter.add_compare_int(0, op, 1, false), "{op:?}");
        }
        assert!(prefilter.is_empty());
        for op in [
            BinaryOp::Eq,
            BinaryOp::NotEq,
            BinaryOp::Lt,
            BinaryOp::LtEq,
            BinaryOp::Gt,
            BinaryOp::GtEq,
        ] {
            assert!(prefilter.add_compare_int(0, op, 1, false), "{op:?}");
        }
        assert_eq!(prefilter.term_count(), 6);
        assert!(prefilter.add_between_int(0, i64::MIN, i64::MAX, false));
        assert!(prefilter.add_between_int(0, 1, 0, true));
    }

    #[test]
    fn compile_builds_conjunction_and_rejects_unsupported_terms() {
        let predicates = [
            RawPredicate::ConstantTrue,
            RawPredicate::LikePrefix {
                column: 3,
                prefix: b"row ".to_vec(),
            },
            RawPredicate::CompareInt {
                column: 1,
                op: BinaryOp::Gt,
                constant: 500,
                reversed: false,
            },
            RawPredicate::CompareInt {
                column: 2,
                op: BinaryOp::LtEq,
                constant: -5,
                reversed: true,
            },
            RawPredicate::BetweenInt {
                column: 0,
                low: 10,
                high: 20,
                not: true,
            },
        ];
        let prefilter = RecordPrefilter::compile(&predicates).unwrap();
        assert_eq!(prefilter.term_count(), 4);
        assert_eq!(prefilter.columns().collect::<Vec<_>>(), vec![0, 1, 2, 3]);
        assert!(prefilter.has_column(0));
        assert!(!prefilter.has_column(4));

        assert!(RecordPrefilter::compile(&[]).unwrap().is_empty());
        assert!(RecordPrefilter::compile(&[RawPredicate::ConstantTrue])
            .unwrap()
            .is_empty());
        assert!(RecordPrefilter::compile(&[
            RawPredicate::ConstantTrue,
            RawPredicate::LikeExact {
                column: 0,
                literal: "é".as_bytes().to_vec(),
            },
        ])
        .is_none());
        assert!(RecordPrefilter::compile(&[RawPredicate::CompareInt {
            column: 0,
            op: BinaryOp::Add,
            constant: 1,
            reversed: false,
        }])
        .is_none());
    }

    #[test]
    fn columns_are_grouped_sorted_and_evaluated_as_conjunction() {
        let mut prefilter = RecordPrefilter::new();
        assert!(prefilter.add_like_prefix(2, "abc"));
        assert!(prefilter.add_compare_int(0, BinaryOp::Gt, 5, false));
        assert!(prefilter.add_compare_int(0, BinaryOp::Lt, 10, false));

        assert_eq!(prefilter.columns().collect::<Vec<_>>(), vec![0, 2]);
        assert_eq!(prefilter.term_count(), 3);

        let matches = |values: &[Value]| {
            let payload = encode(values);
            prefilter.matches(&payload, TextEncoding::Utf8).unwrap()
        };
        assert!(matches(&[
            Value::Integer(7),
            Value::Null,
            Value::Text("abcdef".into()),
        ]));
        assert!(!matches(&[
            Value::Integer(4),
            Value::Null,
            Value::Text("abcdef".into()),
        ]));
        assert!(!matches(&[
            Value::Integer(7),
            Value::Null,
            Value::Text("xyz".into()),
        ]));
        // Non-integer column 0 is kept; column 2 still rejects.
        assert!(!matches(&[
            Value::Text("7".into()),
            Value::Null,
            Value::Text("xyz".into()),
        ]));
        assert!(matches(&[
            Value::Text("7".into()),
            Value::Null,
            Value::Text("abcdef".into()),
        ]));
    }

    #[test]
    fn may_match_works_on_borrowed_raw_fields() {
        let mut prefilter = RecordPrefilter::new();
        assert!(prefilter.add_compare_int(1, BinaryOp::Eq, -7, false));
        assert!(prefilter.add_between_int(1, -10, 0, false));

        let payload = encode(&[Value::Text("ignored".into()), Value::Integer(-7)]);
        let raw = raw_field(&payload, 1).unwrap().unwrap();
        assert!(prefilter.may_match(1, &raw, TextEncoding::Utf8).unwrap());
        assert!(prefilter.may_match(9, &raw, TextEncoding::Utf8).unwrap());

        let payload = encode(&[Value::Text("ignored".into()), Value::Integer(3)]);
        let raw = raw_field(&payload, 1).unwrap().unwrap();
        assert!(!prefilter.may_match(1, &raw, TextEncoding::Utf8).unwrap());

        // Reserved NULL serial type is kept.
        let raw = RawField {
            field: 1,
            serial_type: 10,
            bytes: &[],
        };
        assert!(prefilter.may_match(1, &raw, TextEncoding::Utf8).unwrap());
    }

    #[test]
    fn affinity_to_text_does_not_reject_text_numbers() {
        // TEXT affinity can turn a stored integer into text before comparison;
        // prefiltering a text value must keep it even when it does not equal
        // the integer literal.
        let prefilter = compare_prefilter(BinaryOp::Eq, 42, false);
        for value in [
            Value::Text("42".into()),
            Value::Text("41".into()),
            Value::Real(42.0),
            Value::Blob(vec![42]),
        ] {
            let payload = single(value.clone());
            assert!(
                prefilter.matches(&payload, TextEncoding::Utf8).unwrap(),
                "keeps {value:?}"
            );
        }
    }

    #[test]
    fn invalid_utf8_in_inspected_text_is_preserved() {
        // serial type 15 = TEXT of length 1; body 0x80 is invalid UTF-8.
        let payload = manual_record(&[15], &[0x80]);
        for prefix in [true, false] {
            let prefilter = like_prefilter("abc", prefix);
            let error = prefilter.matches(&payload, TextEncoding::Utf8).unwrap_err();
            assert!(
                matches!(error, Error::Unsupported("non-UTF-8 text")),
                "unexpected error: {error:?}"
            );
        }

        // UTF-16 does not inspect bytes as UTF-8.
        let prefilter = like_prefilter("abc", true);
        assert!(prefilter.matches(&payload, TextEncoding::Utf16Le).unwrap());

        // Non-text terms do not inspect text fields at all.
        let prefilter = compare_prefilter(BinaryOp::Eq, 1, false);
        assert!(prefilter.matches(&payload, TextEncoding::Utf8).unwrap());
        let mut prefilter = RecordPrefilter::new();
        assert!(prefilter.add_compare_int(0, BinaryOp::Eq, 1, false));
        assert!(prefilter.matches(&payload, TextEncoding::Utf8).unwrap());
    }

    #[test]
    fn structural_record_errors_are_preserved() {
        let cases: [(&[u8], &str); 5] = [
            (&[], "truncated varint"),
            (&[0x00], "record header size out of range"),
            (&[0x05, 0x00], "record header size out of range"),
            (&[0x02, 0x80, 0x01, 0x2a], "truncated varint"),
            (&[0x02, 0x04, 0x00], "record body truncated"),
        ];
        for prefix in [true, false] {
            let like = like_prefilter("abc", prefix);
            let compare = compare_prefilter(BinaryOp::Eq, 1, false);
            let empty = RecordPrefilter::new();
            for (payload, expected) in cases {
                for prefilter in [&like, &compare, &empty] {
                    let error = prefilter.matches(payload, TextEncoding::Utf8).unwrap_err();
                    assert!(
                        matches!(error, Error::InvalidDatabase(message) if message == expected),
                        "expected {expected}, got {error:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn structural_error_in_later_field_is_reported_after_early_rejection() {
        // Field 0 is integer 5; field 1 is serial type 4 (4 bytes) but the
        // body only has one byte after field 0.
        let payload = manual_record(&[1, 4], &[0x05]);
        let prefilter = compare_prefilter(BinaryOp::Eq, 5, false);
        let error = prefilter.matches(&payload, TextEncoding::Utf8).unwrap_err();
        assert!(matches!(
            error,
            Error::InvalidDatabase("record body truncated")
        ));

        let mut like = RecordPrefilter::new();
        assert!(like.add_like_prefix(0, "x"));
        // Field 0 is text "a" (serial 15), field 1 is truncated integer.
        let payload = manual_record(&[15, 6], &[b'a']);
        let error = like.matches(&payload, TextEncoding::Utf8).unwrap_err();
        assert!(matches!(
            error,
            Error::InvalidDatabase("record body truncated")
        ));
    }

    #[test]
    fn empty_prefilter_keeps_valid_records() {
        let prefilter = RecordPrefilter::new();
        assert!(prefilter.is_empty());
        assert_eq!(prefilter.term_count(), 0);
        assert_eq!(prefilter.columns().count(), 0);
        assert!(!prefilter.has_column(0));
        assert!(prefilter.targets.is_empty());
        let payload = encode(&[Value::Null, Value::Integer(1), Value::Text("x".into())]);
        assert!(prefilter.matches(&payload, TextEncoding::Utf8).unwrap());
        assert!(prefilter
            .matches(&single(Value::Blob(vec![1, 2, 3])), TextEncoding::Utf8)
            .unwrap());
    }

    fn expected_targets(entries: &[(usize, usize)]) -> Vec<FieldTarget> {
        entries
            .iter()
            .map(|&(field, out)| FieldTarget { field, out })
            .collect()
    }

    fn cmp_term(op: BinaryOp, constant: i64) -> RawTerm {
        RawTerm::CompareInt {
            op,
            reversed: false,
            constant,
        }
    }

    #[test]
    fn cached_targets_are_rebuilt_after_add_term_and_compile() {
        let mut prefilter = RecordPrefilter::new();
        assert!(prefilter.targets.is_empty());

        assert!(prefilter.add_term(3, RawTerm::LikePrefix(b"row".to_vec())));
        assert_eq!(prefilter.targets, expected_targets(&[(3, 0)]));

        assert!(prefilter.add_term(1, cmp_term(BinaryOp::Eq, 7)));
        assert_eq!(prefilter.targets, expected_targets(&[(1, 0), (3, 1)]));

        assert!(prefilter.add_term(
            2,
            RawTerm::BetweenInt {
                low: 0,
                high: 10,
                not: false,
            }
        ));
        assert_eq!(
            prefilter.targets,
            expected_targets(&[(1, 0), (2, 1), (3, 2)])
        );

        // Inserting a new lowest column shifts every later cached `out` slot.
        assert!(prefilter.add_term(0, cmp_term(BinaryOp::Gt, 5)));
        assert_eq!(
            prefilter.targets,
            expected_targets(&[(0, 0), (1, 1), (2, 2), (3, 3)])
        );
        assert_eq!(prefilter.columns().collect::<Vec<_>>(), vec![0, 1, 2, 3]);

        // Adding another term for an existing column leaves the targets alone.
        assert!(prefilter.add_term(0, cmp_term(BinaryOp::Lt, 10)));
        assert_eq!(
            prefilter.targets,
            expected_targets(&[(0, 0), (1, 1), (2, 2), (3, 3)])
        );
        assert_eq!(prefilter.term_count(), 5);

        // Rejected terms change neither the terms nor the cached targets.
        assert!(!prefilter.add_term(4, RawTerm::LikePrefix(b"bad%".to_vec())));
        assert_eq!(
            prefilter.targets,
            expected_targets(&[(0, 0), (1, 1), (2, 2), (3, 3)])
        );
        assert_eq!(prefilter.term_count(), 5);
        assert!(!prefilter.has_column(4));

        // `compile` produces the same columns, terms and cached targets as the
        // equivalent sequence of incremental adds.
        let compiled = RecordPrefilter::compile(&[
            RawPredicate::CompareInt {
                column: 0,
                op: BinaryOp::Gt,
                constant: 5,
                reversed: false,
            },
            RawPredicate::CompareInt {
                column: 0,
                op: BinaryOp::Lt,
                constant: 10,
                reversed: false,
            },
            RawPredicate::LikePrefix {
                column: 3,
                prefix: b"row".to_vec(),
            },
            RawPredicate::CompareInt {
                column: 1,
                op: BinaryOp::Eq,
                constant: 7,
                reversed: false,
            },
            RawPredicate::BetweenInt {
                column: 2,
                low: 0,
                high: 10,
                not: false,
            },
        ])
        .unwrap();
        assert_eq!(
            compiled.targets,
            expected_targets(&[(0, 0), (1, 1), (2, 2), (3, 3)])
        );
        assert_eq!(compiled, prefilter);

        // Adding columns after `compile` also rebuilds the cache.
        let mut extended = RecordPrefilter::compile(&[RawPredicate::CompareInt {
            column: 2,
            op: BinaryOp::Eq,
            constant: 7,
            reversed: false,
        }])
        .unwrap();
        assert_eq!(extended.targets, expected_targets(&[(2, 0)]));
        assert!(extended.add_like_exact(0, "abc"));
        assert_eq!(extended.targets, expected_targets(&[(0, 0), (2, 1)]));
        assert_eq!(extended.columns().collect::<Vec<_>>(), vec![0, 2]);
        assert_eq!(extended.term_count(), 2);
    }

    #[test]
    fn may_match_and_matches_stay_consistent_after_adding_terms() {
        let mut prefilter = RecordPrefilter::compile(&[RawPredicate::CompareInt {
            column: 1,
            op: BinaryOp::Eq,
            constant: 7,
            reversed: false,
        }])
        .unwrap();

        let payload = encode(&[Value::Text("ignored".into()), Value::Integer(7)]);
        let raw = raw_field(&payload, 1).unwrap().unwrap();
        assert!(prefilter.may_match(1, &raw, TextEncoding::Utf8).unwrap());
        assert!(prefilter.matches(&payload, TextEncoding::Utf8).unwrap());

        // A new term on the existing column is immediately visible to both
        // `may_match` and `matches` without rebuilding the prefilter.
        assert!(prefilter.add_term(1, cmp_term(BinaryOp::Lt, 10)));
        assert_eq!(prefilter.targets, expected_targets(&[(1, 0)]));
        assert!(prefilter.may_match(1, &raw, TextEncoding::Utf8).unwrap());
        assert!(prefilter.matches(&payload, TextEncoding::Utf8).unwrap());

        let rejected = encode(&[Value::Text("ignored".into()), Value::Integer(11)]);
        let raw_rejected = raw_field(&rejected, 1).unwrap().unwrap();
        assert!(!prefilter
            .may_match(1, &raw_rejected, TextEncoding::Utf8)
            .unwrap());
        assert!(!prefilter.matches(&rejected, TextEncoding::Utf8).unwrap());

        // A new term on a new lower column rebuilds the cached targets and is
        // evaluated by both entry points.
        assert!(prefilter.add_like_prefix(0, "abc"));
        assert_eq!(prefilter.targets, expected_targets(&[(0, 0), (1, 1)]));
        let raw0 = raw_field(&rejected, 0).unwrap().unwrap();
        assert!(!prefilter.may_match(0, &raw0, TextEncoding::Utf8).unwrap());
        assert!(!prefilter.matches(&rejected, TextEncoding::Utf8).unwrap());

        let accepted = encode(&[
            Value::Text("abcdef".into()),
            Value::Integer(7),
        ]);
        assert!(prefilter.matches(&accepted, TextEncoding::Utf8).unwrap());

        // Invalid terms remain no-ops and do not disturb the cache.
        assert!(!prefilter.add_term(0, RawTerm::LikePrefix(b"a%".to_vec())));
        assert_eq!(prefilter.targets, expected_targets(&[(0, 0), (1, 1)]));
        assert_eq!(prefilter.term_count(), 3);
    }

    #[test]
    fn matches_uses_cached_targets_and_preserves_validation_order() {
        let mut prefilter = RecordPrefilter::compile(&[RawPredicate::CompareInt {
            column: 0,
            op: BinaryOp::Eq,
            constant: 1,
            reversed: false,
        }])
        .unwrap();
        assert!(prefilter.add_like_prefix(2, "abc"));
        // Deduplicated and sorted: column 1 has no terms and is not a target.
        assert_eq!(prefilter.targets, expected_targets(&[(0, 0), (2, 1)]));

        let (target_ptr, target_cap) =
            (prefilter.targets.as_ptr(), prefilter.targets.capacity());
        for _ in 0..64 {
            assert!(prefilter
                .matches(
                    &encode(&[
                        Value::Integer(1),
                        Value::Null,
                        Value::Text("abcdef".into()),
                    ]),
                    TextEncoding::Utf8,
                )
                .unwrap());
            assert!(!prefilter
                .matches(
                    &encode(&[
                        Value::Integer(2),
                        Value::Null,
                        Value::Text("abcdef".into()),
                    ]),
                    TextEncoding::Utf8,
                )
                .unwrap());
            assert!(!prefilter
                .matches(
                    &encode(&[
                        Value::Integer(1),
                        Value::Null,
                        Value::Text("xyz".into()),
                    ]),
                    TextEncoding::Utf8,
                )
                .unwrap());
        }
        assert_eq!(prefilter.targets.as_ptr(), target_ptr);
        assert_eq!(prefilter.targets.capacity(), target_cap);

        // Early rejection by column 0 still reports a structural error in a
        // later field.
        let truncated = manual_record(&[1, 15, 6], &[0x01, b'x']);
        let error = prefilter
            .matches(&truncated, TextEncoding::Utf8)
            .unwrap_err();
        assert!(matches!(
            error,
            Error::InvalidDatabase("record body truncated")
        ));

        // Early rejection by column 0 still validates UTF-8 in the later LIKE
        // target, reporting the eager-decode error.
        let invalid_utf8 = manual_record(&[1, 0, 15], &[0x02, 0x80]);
        let error = prefilter
            .matches(&invalid_utf8, TextEncoding::Utf8)
            .unwrap_err();
        assert!(
            matches!(error, Error::Unsupported("non-UTF-8 text")),
            "unexpected error: {error:?}"
        );
    }
}
