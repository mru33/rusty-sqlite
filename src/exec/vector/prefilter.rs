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
        varint,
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

/// A specialized exact-prefilter shape that can be evaluated directly on a
/// record payload without closure or target-list dispatch.
#[derive(Debug, Clone)]
pub(crate) enum SimpleExactPrefilter {
    /// One column with an integer comparison.
    IntCompare {
        /// Physical field index.
        column: usize,
        /// Comparison operator.
        op: BinaryOp,
        /// Whether the constant originally appeared on the left.
        reversed: bool,
        /// Integer literal.
        constant: i64,
    },
    /// One column with an integer `BETWEEN`/`NOT BETWEEN`.
    IntBetween {
        /// Physical field index.
        column: usize,
        /// Inclusive lower bound.
        low: i64,
        /// Inclusive upper bound.
        high: i64,
        /// Whether this is `NOT BETWEEN`.
        not: bool,
    },
    /// One column with an ASCII `LIKE 'prefix%'`.
    LikePrefix {
        /// Physical field index.
        column: usize,
        /// ASCII literal prefix.
        prefix: Vec<u8>,
    },
    /// One column with an ASCII `LIKE 'literal'`.
    LikeExact {
        /// Physical field index.
        column: usize,
        /// ASCII literal.
        literal: Vec<u8>,
    },
    /// An ASCII `LIKE 'prefix%'` column combined with an integer comparison
    /// on another column.
    LikePrefixIntCompare {
        /// Physical field index of the `LIKE` column.
        prefix_column: usize,
        /// ASCII literal prefix.
        prefix: Vec<u8>,
        /// Physical field index of the integer comparison column.
        int_column: usize,
        /// Comparison operator.
        op: BinaryOp,
        /// Whether the constant originally appeared on the left.
        reversed: bool,
        /// Integer literal.
        constant: i64,
    },
    /// Two columns, each with one arbitrary term, sorted by physical field
    /// index.
    Pair {
        /// First (lower-index) physical field.
        first_column: usize,
        /// First term.
        first_term: RawTerm,
        /// Second (higher-index) physical field.
        second_column: usize,
        /// Second term.
        second_term: RawTerm,
    },
}

/// Reads and validates a record header size exactly like the record decoder.
#[inline]
fn read_header_size_fast(payload: &[u8]) -> Result<(usize, usize)> {
    if let Some(&first) = payload.first()
        && first < 0x80
    {
        let header_size = usize::from(first);
        if header_size == 0 || header_size > payload.len() {
            return Err(Error::InvalidDatabase("record header size out of range"));
        }
        return Ok((header_size, 1));
    }
    let (header_size, varint_len) = varint::read(payload)?;
    let header_size = usize::try_from(header_size)
        .map_err(|_| Error::InvalidDatabase("record header too large"))?;
    if header_size < varint_len || header_size > payload.len() {
        return Err(Error::InvalidDatabase("record header size out of range"));
    }
    Ok((header_size, varint_len))
}

/// Reads one serial type from a record header exactly like the record decoder.
#[inline]
fn read_serial_type_fast(payload: &[u8], header: usize, header_size: usize) -> Result<(u64, usize)> {
    let first = payload[header];
    if first < 0x80 {
        Ok((u64::from(first), 1))
    } else {
        varint::read(&payload[header..header_size])
    }
}

/// Body length of a serial type, matching the record decoder.
#[inline]
fn serial_size_fast(serial_type: u64) -> usize {
    match serial_type {
        0 | 8 | 9 | 10 | 11 => 0,
        1 => 1,
        2 => 2,
        3 => 3,
        4 => 4,
        5 => 6,
        6 | 7 => 8,
        n => usize::try_from((n - 12) / 2).unwrap_or(usize::MAX),
    }
}

/// Evaluates one prefilter term on a field without re-validating text.
///
/// Text in prefilter columns is validated by the record walk before this is
/// called, preserving the decoder's record-order UTF-8 error behavior.
#[inline]
fn eval_term_exact_raw(
    term: &RawTerm,
    field: usize,
    serial_type: u64,
    bytes: &[u8],
    encoding: TextEncoding,
) -> Result<bool> {
    match term {
        RawTerm::CompareInt {
            op,
            reversed,
            constant,
        } => {
            if let Some(value) = raw_integer_parts(serial_type, bytes) {
                let ordering = if *reversed {
                    constant.cmp(&value)
                } else {
                    value.cmp(constant)
                };
                Ok(compare_op(*op, ordering))
            } else {
                let raw = RawField {
                    field,
                    serial_type,
                    bytes,
                };
                eval_term_exact(term, &raw, encoding)
            }
        }
        RawTerm::BetweenInt { low, high, not } => {
            if let Some(value) = raw_integer_parts(serial_type, bytes) {
                let inside = value >= *low && value <= *high;
                Ok(if *not { !inside } else { inside })
            } else {
                let raw = RawField {
                    field,
                    serial_type,
                    bytes,
                };
                eval_term_exact(term, &raw, encoding)
            }
        }
        RawTerm::LikePrefix(literal) => {
            let raw = RawField {
                field,
                serial_type,
                bytes,
            };
            eval_like_exact(&raw, encoding, literal, true)
        }
        RawTerm::LikeExact(literal) => {
            let raw = RawField {
                field,
                serial_type,
                bytes,
            };
            eval_like_exact(&raw, encoding, literal, false)
        }
    }
}

/// Evaluates an integer comparison exactly on borrowed field parts.
#[allow(clippy::too_many_arguments)]
#[inline]
fn eval_int_compare_exact(
    field: usize,
    serial_type: u64,
    bytes: &[u8],
    op: BinaryOp,
    reversed: bool,
    constant: i64,
    encoding: TextEncoding,
) -> Result<bool> {
    if let Some(value) = raw_integer_parts(serial_type, bytes) {
        let ordering = if reversed {
            constant.cmp(&value)
        } else {
            value.cmp(&constant)
        };
        Ok(compare_op(op, ordering))
    } else {
        let term = RawTerm::CompareInt {
            op,
            reversed,
            constant,
        };
        let raw = RawField {
            field,
            serial_type,
            bytes,
        };
        eval_term_exact(&term, &raw, encoding)
    }
}

/// Evaluates an integer `BETWEEN`/`NOT BETWEEN` exactly on borrowed field
/// parts.
#[allow(clippy::too_many_arguments)]
#[inline]
fn eval_int_between_exact(
    field: usize,
    serial_type: u64,
    bytes: &[u8],
    low: i64,
    high: i64,
    not: bool,
    encoding: TextEncoding,
) -> Result<bool> {
    if let Some(value) = raw_integer_parts(serial_type, bytes) {
        let inside = value >= low && value <= high;
        Ok(if not { !inside } else { inside })
    } else {
        let term = RawTerm::BetweenInt { low, high, not };
        let raw = RawField {
            field,
            serial_type,
            bytes,
        };
        eval_term_exact(&term, &raw, encoding)
    }
}

/// Evaluates an ASCII `LIKE` prefix/exact term on borrowed field parts.
#[inline]
fn eval_like_exact_parts(
    field: usize,
    serial_type: u64,
    bytes: &[u8],
    literal: &[u8],
    prefix: bool,
    encoding: TextEncoding,
) -> Result<bool> {
    if is_text_serial_type(serial_type) {
        if encoding != TextEncoding::Utf8 {
            return Ok(true);
        }
        return Ok(like_bytes_match(bytes, literal, prefix));
    }
    let raw = RawField {
        field,
        serial_type,
        bytes,
    };
    eval_like_exact(&raw, encoding, literal, prefix)
}

/// Whether a serial type is TEXT, matching [`RawField::is_text`].
#[inline]
fn is_text_serial_type(serial_type: u64) -> bool {
    serial_type >= 13 && serial_type % 2 == 1
}

/// Serial type and body range of each of the three fields of a dense record.
type DenseThreeFields<'a> = [(u64, &'a [u8]); 3];

/// Parses the three one-byte serial types and body ranges of a compact
/// three-field record, or returns `None` when the record has another shape.
#[inline]
fn dense_three_fields(payload: &[u8]) -> Result<Option<DenseThreeFields<'_>>> {
    if payload.len() < 4
        || payload[0] != 4
        || payload[1] >= 0x80
        || payload[2] >= 0x80
        || payload[3] >= 0x80
    {
        return Ok(None);
    }
    let payload_len = payload.len();
    let serial0 = u64::from(payload[1]);
    let serial1 = u64::from(payload[2]);
    let serial2 = u64::from(payload[3]);
    let Some(end0) = 4usize.checked_add(serial_size_fast(serial0)) else {
        return Err(Error::InvalidDatabase("record body size overflow"));
    };
    if end0 > payload_len {
        return Err(Error::InvalidDatabase("record body truncated"));
    }
    let Some(end1) = end0.checked_add(serial_size_fast(serial1)) else {
        return Err(Error::InvalidDatabase("record body size overflow"));
    };
    if end1 > payload_len {
        return Err(Error::InvalidDatabase("record body truncated"));
    }
    let Some(end2) = end1.checked_add(serial_size_fast(serial2)) else {
        return Err(Error::InvalidDatabase("record body size overflow"));
    };
    if end2 > payload_len {
        return Err(Error::InvalidDatabase("record body truncated"));
    }
    Ok(Some([
        (serial0, &payload[4..end0]),
        (serial1, &payload[end0..end1]),
        (serial2, &payload[end1..end2]),
    ]))
}

impl SimpleExactPrefilter {
    /// Evaluates this prefilter on a complete record payload, validating text
    /// in the inspected columns in record order.
    #[inline]
    pub(crate) fn matches_record(
        &self,
        payload: &[u8],
        encoding: TextEncoding,
    ) -> Result<bool> {
        Ok(self.match_record_inner::<false>(payload, 0, encoding)?.0)
    }

    /// Like [`Self::matches_record`], also returning the raw field of
    /// `aggregate_column` when present. Text in both the prefilter columns and
    /// the aggregate column is validated in record order, even after an earlier
    /// term rejected the row.
    #[inline]
    pub(crate) fn match_record_with_column<'a>(
        &self,
        payload: &'a [u8],
        aggregate_column: usize,
        encoding: TextEncoding,
    ) -> Result<(bool, Option<RawField<'a>>)> {
        self.match_record_inner::<true>(payload, aggregate_column, encoding)
    }

    #[allow(clippy::too_many_lines)]
    #[inline]
    fn match_record_inner<'a, const COLLECT: bool>(
        &self,
        payload: &'a [u8],
        aggregate_column: usize,
        encoding: TextEncoding,
    ) -> Result<(bool, Option<RawField<'a>>)> {
        let validate_text = encoding == TextEncoding::Utf8;
        let (header_size, varint_len) = read_header_size_fast(payload)?;
        let payload_len = payload.len();
        let mut header = varint_len;
        let mut body = header_size;
        let mut field = 0usize;
        let mut kept = true;
        let mut aggregate = None;
        match self {
            Self::IntCompare {
                column,
                op,
                reversed,
                constant,
            } => {
                let mut seen = false;
                while header < header_size {
                    let (serial_type, len) =
                        read_serial_type_fast(payload, header, header_size)?;
                    header += len;
                    let Some(end) = body.checked_add(serial_size_fast(serial_type)) else {
                        return Err(Error::InvalidDatabase("record body size overflow"));
                    };
                    if end > payload_len {
                        return Err(Error::InvalidDatabase("record body truncated"));
                    }
                    let is_target = field == *column;
                    let is_aggregate = COLLECT && field == aggregate_column;
                    if is_target || is_aggregate {
                        let bytes = &payload[body..end];
                        if is_aggregate {
                            aggregate = Some(RawField {
                                field,
                                serial_type,
                                bytes,
                            });
                        }
                        if validate_text && is_text_serial_type(serial_type) {
                            validate_utf8_text(bytes)?;
                        }
                        if is_target {
                            seen = true;
                            if kept
                                && !eval_int_compare_exact(
                                    field,
                                    serial_type,
                                    bytes,
                                    *op,
                                    *reversed,
                                    *constant,
                                    encoding,
                                )?
                            {
                                kept = false;
                            }
                        }
                    }
                    body = end;
                    field += 1;
                }
                Ok((kept && seen, aggregate))
            }
            Self::IntBetween {
                column,
                low,
                high,
                not,
            } => {
                if let Some(fields) = dense_three_fields(payload)? {
                    if !COLLECT {
                        if *column >= fields.len() {
                            return Ok((false, None));
                        }
                        let (serial_type, bytes) = fields[*column];
                        if validate_text && is_text_serial_type(serial_type) {
                            validate_utf8_text(bytes)?;
                        }
                        return Ok((
                            eval_int_between_exact(
                                *column,
                                serial_type,
                                bytes,
                                *low,
                                *high,
                                *not,
                                encoding,
                            )?,
                            None,
                        ));
                    }
                    let mut kept = true;
                    let mut seen = false;
                    let mut aggregate = None;
                    for (field, &(serial_type, bytes)) in fields.iter().enumerate() {
                        let is_target = field == *column;
                        let is_aggregate = field == aggregate_column;
                        if is_target || is_aggregate {
                            if is_aggregate {
                                aggregate = Some(RawField {
                                    field,
                                    serial_type,
                                    bytes,
                                });
                            }
                            if validate_text && is_text_serial_type(serial_type) {
                                validate_utf8_text(bytes)?;
                            }
                            if is_target {
                                seen = true;
                                if kept
                                    && !eval_int_between_exact(
                                        field,
                                        serial_type,
                                        bytes,
                                        *low,
                                        *high,
                                        *not,
                                        encoding,
                                    )?
                                {
                                    kept = false;
                                }
                            }
                        }
                    }
                    return Ok((kept && seen, aggregate));
                }
                let mut seen = false;
                while header < header_size {
                    let (serial_type, len) =
                        read_serial_type_fast(payload, header, header_size)?;
                    header += len;
                    let Some(end) = body.checked_add(serial_size_fast(serial_type)) else {
                        return Err(Error::InvalidDatabase("record body size overflow"));
                    };
                    if end > payload_len {
                        return Err(Error::InvalidDatabase("record body truncated"));
                    }
                    let is_target = field == *column;
                    let is_aggregate = COLLECT && field == aggregate_column;
                    if is_target || is_aggregate {
                        let bytes = &payload[body..end];
                        if is_aggregate {
                            aggregate = Some(RawField {
                                field,
                                serial_type,
                                bytes,
                            });
                        }
                        if validate_text && is_text_serial_type(serial_type) {
                            validate_utf8_text(bytes)?;
                        }
                        if is_target {
                            seen = true;
                            if kept
                                && !eval_int_between_exact(
                                    field,
                                    serial_type,
                                    bytes,
                                    *low,
                                    *high,
                                    *not,
                                    encoding,
                                )?
                            {
                                kept = false;
                            }
                        }
                    }
                    body = end;
                    field += 1;
                }
                Ok((kept && seen, aggregate))
            }
            Self::LikePrefix { column, prefix } => {
                let mut seen = false;
                while header < header_size {
                    let (serial_type, len) =
                        read_serial_type_fast(payload, header, header_size)?;
                    header += len;
                    let Some(end) = body.checked_add(serial_size_fast(serial_type)) else {
                        return Err(Error::InvalidDatabase("record body size overflow"));
                    };
                    if end > payload_len {
                        return Err(Error::InvalidDatabase("record body truncated"));
                    }
                    let is_target = field == *column;
                    let is_aggregate = COLLECT && field == aggregate_column;
                    if is_target || is_aggregate {
                        let bytes = &payload[body..end];
                        if is_aggregate {
                            aggregate = Some(RawField {
                                field,
                                serial_type,
                                bytes,
                            });
                        }
                        if validate_text && is_text_serial_type(serial_type) {
                            validate_utf8_text(bytes)?;
                        }
                        if is_target {
                            seen = true;
                            if kept
                                && !eval_like_exact_parts(
                                    field,
                                    serial_type,
                                    bytes,
                                    prefix,
                                    true,
                                    encoding,
                                )?
                            {
                                kept = false;
                            }
                        }
                    }
                    body = end;
                    field += 1;
                }
                Ok((kept && seen, aggregate))
            }
            Self::LikeExact { column, literal } => {
                let mut seen = false;
                while header < header_size {
                    let (serial_type, len) =
                        read_serial_type_fast(payload, header, header_size)?;
                    header += len;
                    let Some(end) = body.checked_add(serial_size_fast(serial_type)) else {
                        return Err(Error::InvalidDatabase("record body size overflow"));
                    };
                    if end > payload_len {
                        return Err(Error::InvalidDatabase("record body truncated"));
                    }
                    let is_target = field == *column;
                    let is_aggregate = COLLECT && field == aggregate_column;
                    if is_target || is_aggregate {
                        let bytes = &payload[body..end];
                        if is_aggregate {
                            aggregate = Some(RawField {
                                field,
                                serial_type,
                                bytes,
                            });
                        }
                        if validate_text && is_text_serial_type(serial_type) {
                            validate_utf8_text(bytes)?;
                        }
                        if is_target {
                            seen = true;
                            if kept
                                && !eval_like_exact_parts(
                                    field,
                                    serial_type,
                                    bytes,
                                    literal,
                                    false,
                                    encoding,
                                )?
                            {
                                kept = false;
                            }
                        }
                    }
                    body = end;
                    field += 1;
                }
                Ok((kept && seen, aggregate))
            }
            Self::LikePrefixIntCompare {
                prefix_column,
                prefix,
                int_column,
                op,
                reversed,
                constant,
            } => {
                if let Some(fields) = dense_three_fields(payload)? {
                    let mut kept = true;
                    let mut seen = 0u8;
                    let mut aggregate = None;
                    for (field, &(serial_type, bytes)) in fields.iter().enumerate() {
                        let is_prefix = field == *prefix_column;
                        let is_int = field == *int_column;
                        let is_aggregate = COLLECT && field == aggregate_column;
                        if is_prefix || is_int || is_aggregate {
                            if is_aggregate {
                                aggregate = Some(RawField {
                                    field,
                                    serial_type,
                                    bytes,
                                });
                            }
                            if validate_text && is_text_serial_type(serial_type) {
                                validate_utf8_text(bytes)?;
                            }
                            if is_prefix {
                                seen |= 1;
                                if kept
                                    && !eval_like_exact_parts(
                                        field,
                                        serial_type,
                                        bytes,
                                        prefix,
                                        true,
                                        encoding,
                                    )?
                                {
                                    kept = false;
                                }
                            } else if is_int {
                                seen |= 2;
                                if kept
                                    && !eval_int_compare_exact(
                                        field,
                                        serial_type,
                                        bytes,
                                        *op,
                                        *reversed,
                                        *constant,
                                        encoding,
                                    )?
                                {
                                    kept = false;
                                }
                            }
                        }
                    }
                    return Ok((kept && seen == 3, aggregate));
                }
                let mut seen = 0u8;
                while header < header_size {
                    let (serial_type, len) =
                        read_serial_type_fast(payload, header, header_size)?;
                    header += len;
                    let Some(end) = body.checked_add(serial_size_fast(serial_type)) else {
                        return Err(Error::InvalidDatabase("record body size overflow"));
                    };
                    if end > payload_len {
                        return Err(Error::InvalidDatabase("record body truncated"));
                    }
                    let is_prefix = field == *prefix_column;
                    let is_int = field == *int_column;
                    let is_aggregate = COLLECT && field == aggregate_column;
                    if is_prefix || is_int || is_aggregate {
                        let bytes = &payload[body..end];
                        if is_aggregate {
                            aggregate = Some(RawField {
                                field,
                                serial_type,
                                bytes,
                            });
                        }
                        if validate_text && is_text_serial_type(serial_type) {
                            validate_utf8_text(bytes)?;
                        }
                        if is_prefix {
                            seen |= 1;
                            if kept
                                && !eval_like_exact_parts(
                                    field,
                                    serial_type,
                                    bytes,
                                    prefix,
                                    true,
                                    encoding,
                                )?
                            {
                                kept = false;
                            }
                        } else if is_int {
                            seen |= 2;
                            if kept
                                && !eval_int_compare_exact(
                                    field,
                                    serial_type,
                                    bytes,
                                    *op,
                                    *reversed,
                                    *constant,
                                    encoding,
                                )?
                            {
                                kept = false;
                            }
                        }
                    }
                    body = end;
                    field += 1;
                }
                Ok((kept && seen == 3, aggregate))
            }
            Self::Pair {
                first_column,
                first_term,
                second_column,
                second_term,
            } => {
                let mut seen = 0u8;
                while header < header_size {
                    let (serial_type, len) =
                        read_serial_type_fast(payload, header, header_size)?;
                    header += len;
                    let Some(end) = body.checked_add(serial_size_fast(serial_type)) else {
                        return Err(Error::InvalidDatabase("record body size overflow"));
                    };
                    if end > payload_len {
                        return Err(Error::InvalidDatabase("record body truncated"));
                    }
                    let first = field == *first_column;
                    let second = field == *second_column;
                    let is_aggregate = COLLECT && field == aggregate_column;
                    if first || second || is_aggregate {
                        let bytes = &payload[body..end];
                        if is_aggregate {
                            aggregate = Some(RawField {
                                field,
                                serial_type,
                                bytes,
                            });
                        }
                        if validate_text && is_text_serial_type(serial_type) {
                            validate_utf8_text(bytes)?;
                        }
                        if first {
                            seen |= 1;
                            if kept
                                && !eval_term_exact_raw(
                                    first_term,
                                    field,
                                    serial_type,
                                    bytes,
                                    encoding,
                                )?
                            {
                                kept = false;
                            }
                        } else if second {
                            seen |= 2;
                            if kept
                                && !eval_term_exact_raw(
                                    second_term,
                                    field,
                                    serial_type,
                                    bytes,
                                    encoding,
                                )?
                            {
                                kept = false;
                            }
                        }
                    }
                    body = end;
                    field += 1;
                }
                Ok((kept && seen == 3, aggregate))
            }
        }
    }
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
    /// Whether this prefilter decides every conjunct for every stored storage
    /// class (when evaluated on the exact path), rather than only rejecting
    /// rows that are definitely not `TRUE`.
    exact: bool,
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

    /// Whether this prefilter is authoritative for the whole predicate: a
    /// row passes if and only if the compiled filter is `TRUE`.
    ///
    /// A conservative prefilter (the default) only rejects rows that are
    /// definitely not `TRUE` and must still be followed by the full
    /// [`Filter`](crate::exec::vector::filter::Filter).
    #[must_use]
    pub fn is_exact(&self) -> bool {
        self.exact
    }

    /// Extracts a specialized single- or two-column exact prefilter shape.
    #[must_use]
    pub(crate) fn simple_exact(&self) -> Option<SimpleExactPrefilter> {
        if !self.exact {
            return None;
        }
        match self.columns.as_slice() {
            [entry] if entry.terms.len() == 1 => match &entry.terms[0] {
                RawTerm::CompareInt {
                    op,
                    reversed,
                    constant,
                } => Some(SimpleExactPrefilter::IntCompare {
                    column: entry.column,
                    op: *op,
                    reversed: *reversed,
                    constant: *constant,
                }),
                RawTerm::BetweenInt { low, high, not } => {
                    Some(SimpleExactPrefilter::IntBetween {
                        column: entry.column,
                        low: *low,
                        high: *high,
                        not: *not,
                    })
                }
                RawTerm::LikePrefix(prefix) => Some(SimpleExactPrefilter::LikePrefix {
                    column: entry.column,
                    prefix: prefix.clone(),
                }),
                RawTerm::LikeExact(literal) => Some(SimpleExactPrefilter::LikeExact {
                    column: entry.column,
                    literal: literal.clone(),
                }),
            },
            [first, second] if first.terms.len() == 1 && second.terms.len() == 1 => {
                let first_column = first.column;
                let second_column = second.column;
                let first_term = &first.terms[0];
                let second_term = &second.terms[0];
                match (first_term, second_term) {
                    (
                        RawTerm::LikePrefix(prefix),
                        RawTerm::CompareInt {
                            op,
                            reversed,
                            constant,
                        },
                    ) => Some(SimpleExactPrefilter::LikePrefixIntCompare {
                        prefix_column: first_column,
                        prefix: prefix.clone(),
                        int_column: second_column,
                        op: *op,
                        reversed: *reversed,
                        constant: *constant,
                    }),
                    (
                        RawTerm::CompareInt {
                            op,
                            reversed,
                            constant,
                        },
                        RawTerm::LikePrefix(prefix),
                    ) => Some(SimpleExactPrefilter::LikePrefixIntCompare {
                        prefix_column: second_column,
                        prefix: prefix.clone(),
                        int_column: first_column,
                        op: *op,
                        reversed: *reversed,
                        constant: *constant,
                    }),
                    _ => Some(SimpleExactPrefilter::Pair {
                        first_column,
                        first_term: first_term.clone(),
                        second_column,
                        second_term: second_term.clone(),
                    }),
                }
            }
            _ => None,
        }
    }

    /// Marks this prefilter as exact.
    ///
    /// Only valid when every term is evaluated exactly for all stored storage
    /// classes on the exact evaluation path.
    #[must_use]
    pub(crate) fn into_exact(mut self) -> Self {
        self.exact = true;
        self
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
            RawTerm::LikePrefix(literal) | RawTerm::LikeExact(literal) => {
                valid_like_literal(literal)
            }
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

    /// Evaluates the exact prefilter against a complete record payload.
    ///
    /// `true` means the compiled filter would produce `TRUE` for this row,
    /// and `false` means it would not (including SQL `NULL` / UNKNOWN). The
    /// whole record is validated and text in every inspected column is
    /// validated in record order. Missing trailing columns are treated as
    /// NULL.
    pub fn matches_exact(&self, payload: &[u8], encoding: TextEncoding) -> Result<bool> {
        let mut kept = true;
        let mut seen_columns = 0usize;
        visit_fields(payload, &self.targets, |target, raw| {
            if encoding == TextEncoding::Utf8 && raw.is_text() {
                validate_utf8_text(raw.bytes)?;
            }
            seen_columns += 1;
            if kept && !eval_terms_exact(&self.columns[target.out].terms, &raw, encoding)? {
                kept = false;
            }
            Ok(())
        })?;
        Ok(kept && seen_columns == self.columns.len())
    }

    /// Evaluates the exact terms for prefilter column `index` on an already
    /// validated field.
    #[inline]
    pub(crate) fn exact_match_validated_at(
        &self,
        index: usize,
        raw: &RawField<'_>,
        encoding: TextEncoding,
    ) -> Result<bool> {
        let Some(entry) = self.columns.get(index) else {
            return Ok(true);
        };
        eval_terms_exact(&entry.terms, raw, encoding)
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

/// Evaluates every term for one column against one raw field using exact SQL
/// three-valued logic (WHERE keeps only `TRUE`).
#[inline]
fn eval_terms_exact(
    terms: &[RawTerm],
    raw: &RawField<'_>,
    encoding: TextEncoding,
) -> Result<bool> {
    // Fast path for the common stored-INTEGER case: every supported term can
    // be decided directly from the integer without touching the general
    // storage-class comparison helpers.
    if let Some(value) = raw_integer(raw) {
        for term in terms {
            let matches = match term {
                RawTerm::CompareInt {
                    op,
                    reversed,
                    constant,
                } => {
                    let ordering = if *reversed {
                        constant.cmp(&value)
                    } else {
                        value.cmp(constant)
                    };
                    compare_op(*op, ordering)
                }
                RawTerm::BetweenInt { low, high, not } => {
                    let inside = value >= *low && value <= *high;
                    if *not { !inside } else { inside }
                }
                RawTerm::LikePrefix(literal) => {
                    let mut buffer = [0u8; 20];
                    let text = format_integer(value, &mut buffer);
                    like_bytes_match(text, literal, true)
                }
                RawTerm::LikeExact(literal) => {
                    let mut buffer = [0u8; 20];
                    let text = format_integer(value, &mut buffer);
                    like_bytes_match(text, literal, false)
                }
            };
            if !matches {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    for term in terms {
        if !eval_term_exact(term, raw, encoding)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Evaluates one term exactly for every stored storage class.
#[inline]
fn eval_term_exact(
    term: &RawTerm,
    raw: &RawField<'_>,
    encoding: TextEncoding,
) -> Result<bool> {
    match term {
        RawTerm::LikePrefix(literal) => eval_like_exact(raw, encoding, literal, true),
        RawTerm::LikeExact(literal) => eval_like_exact(raw, encoding, literal, false),
        RawTerm::CompareInt {
            op,
            reversed,
            constant,
        } => {
            let Some(ordering) = compare_raw_int(raw, *constant)? else {
                return Ok(false);
            };
            let ordering = if *reversed {
                ordering.reverse()
            } else {
                ordering
            };
            Ok(compare_op(*op, ordering))
        }
        RawTerm::BetweenInt { low, high, not } => {
            // Fast path for the common all-integer case.
            if let Some(value) = raw_integer(raw) {
                let inside = value >= *low && value <= *high;
                return Ok(if *not { !inside } else { inside });
            }
            let low_ordering = compare_raw_int(raw, *low)?;
            let high_ordering = compare_raw_int(raw, *high)?;
            let result = match (low_ordering, high_ordering) {
                (Some(low_ordering), Some(high_ordering)) => Some(
                    low_ordering != Ordering::Less && high_ordering != Ordering::Greater,
                ),
                _ => None,
            };
            let result = if *not { result.map(|value| !value) } else { result };
            Ok(result == Some(true))
        }
    }
}

/// Compares a raw field's decoded storage class against an integer constant,
/// returning `None` for SQL NULL (including stored NaN, which decodes to NULL).
///
/// This mirrors what `Filter` sees after decode: NULL < numbers < TEXT < BLOB.
/// Numeric columns compare integers and reals numerically; any TEXT or BLOB
/// storage class is greater than every integer regardless of column affinity
/// (SQLite applies numeric affinity to the other operand, not to stored data).
#[inline]
fn compare_raw_int(raw: &RawField<'_>, constant: i64) -> Result<Option<Ordering>> {
    if let Some(value) = raw_integer(raw) {
        return Ok(Some(value.cmp(&constant)));
    }
    match raw.serial_type {
        0 | 10 | 11 => Ok(None),
        7 => {
            let bytes: [u8; 8] = raw
                .bytes
                .try_into()
                .map_err(|_| Error::InvalidDatabase("bad real value"))?;
            let real = f64::from_be_bytes(bytes);
            if real.is_nan() {
                Ok(None)
            } else {
                Ok(Some(compare_int_real(constant, real).reverse()))
            }
        }
        _ => Ok(Some(Ordering::Greater)),
    }
}

/// Exact integer/real comparison, like SQLite's `sqlite3IntFloatCompare`.
#[inline]
fn compare_int_real(integer: i64, real: f64) -> Ordering {
    const TWO_TO_63: f64 = 9_223_372_036_854_775_808.0;
    if real >= TWO_TO_63 {
        return Ordering::Less;
    }
    if real < -TWO_TO_63 {
        return Ordering::Greater;
    }
    let truncated = real as i64;
    match integer.cmp(&truncated) {
        Ordering::Equal => (integer as f64).partial_cmp(&real).unwrap_or(Ordering::Equal),
        other => other,
    }
}

/// Evaluates a `LIKE` prefix/exact term exactly for every stored storage
/// class.
///
/// TEXT uses borrowed bytes directly, BLOB bytes match the lossy UTF-8
/// conversion for an ASCII pattern, and INTEGER uses a stack-formatted
/// decimal string. Real values use the same stack formatter as SQLite's
/// `%!0.17g` output. Non-UTF-8 TEXT is kept conservatively; the exact scan
/// path is gated to UTF-8 databases.
#[inline]
fn eval_like_exact(
    raw: &RawField<'_>,
    encoding: TextEncoding,
    literal: &[u8],
    prefix: bool,
) -> Result<bool> {
    if raw.is_text() {
        if encoding != TextEncoding::Utf8 {
            return Ok(true);
        }
        return Ok(like_bytes_match(raw.bytes, literal, prefix));
    }
    match raw.serial_type {
        0 | 10 | 11 => Ok(false),
        1..=6 | 8 | 9 => {
            let value = raw_integer(raw).unwrap_or(0);
            let mut buffer = [0u8; 20];
            let text = format_integer(value, &mut buffer);
            Ok(like_bytes_match(text, literal, prefix))
        }
        7 => {
            let bytes: [u8; 8] = raw
                .bytes
                .try_into()
                .map_err(|_| Error::InvalidDatabase("bad real value"))?;
            let real = f64::from_be_bytes(bytes);
            if real.is_nan() {
                return Ok(false);
            }
            let text = format_real_bytes(real);
            Ok(like_bytes_match(text.as_bytes(), literal, prefix))
        }
        _ => Ok(like_bytes_match(raw.bytes, literal, prefix)),
    }
}

/// ASCII case-insensitive prefix/exact match with SQLite's trailing NUL rule,
/// matching `Filter`'s `like_match_fast` for TEXT values.
#[inline]
fn like_bytes_match(bytes: &[u8], literal: &[u8], prefix: bool) -> bool {
    if prefix {
        bytes.len() >= literal.len() && ascii_eq_ignore_case(&bytes[..literal.len()], literal)
    } else if bytes.len() < literal.len() || !ascii_eq_ignore_case(&bytes[..literal.len()], literal)
    {
        false
    } else {
        bytes.len() == literal.len() || bytes[literal.len()] == 0
    }
}

/// Formats an integer as decimal text into `buffer`, returning the used slice.
#[inline]
fn format_integer(value: i64, buffer: &mut [u8; 20]) -> &[u8] {
    let mut index = buffer.len();
    let negative = value < 0;
    let mut magnitude = value.unsigned_abs();
    loop {
        index -= 1;
        buffer[index] = b'0' + (magnitude % 10) as u8;
        magnitude /= 10;
        if magnitude == 0 {
            break;
        }
    }
    if negative {
        index -= 1;
        buffer[index] = b'-';
    }
    &buffer[index..]
}

/// Small stack buffer used by the exact raw `LIKE` evaluator.
struct StackText {
    bytes: [u8; 64],
    len: usize,
}

impl StackText {
    fn new() -> Self {
        Self {
            bytes: [0; 64],
            len: 0,
        }
    }

    #[inline]
    fn push(&mut self, byte: u8) {
        self.bytes[self.len] = byte;
        self.len += 1;
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.push(byte);
        }
    }

    fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

impl std::fmt::Write for StackText {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.push_bytes(s.as_bytes());
        Ok(())
    }
}

/// `pow2to10(y)` from SQLite's `sqlite3FpDecode`: `floor(log10(2^y))`.
#[inline]
fn fp_pow2_to_10(y: i32) -> i32 {
    (y * 78913) >> 18
}

/// `pow10to2(p)` from SQLite's `sqlite3FpDecode`: `floor(log2(10^p))`.
#[inline]
fn fp_pow10_to_2(p: i32) -> i32 {
    (p * 108_853) >> 15
}

/// Upper 96 bits of the 160-bit product `((a << 32) + a_lo) * b`,
/// returning `(upper 64 bits, middle 32 bits)`.
#[inline]
fn fp_multiply160(a: u64, a_lo: u32, b: u64) -> (u64, u32) {
    let mut r = u128::from(a) * u128::from(b);
    r = r.wrapping_add((u128::from(a_lo) * u128::from(b)) >> 32);
    ((r >> 64) as u64, ((r >> 32) & 0xffff_ffff) as u32)
}

/// Most significant 64 bits of `10^p`, matching SQLite's `powerOfTen()`.
fn fp_power_of_ten(power: i32) -> u64 {
    const A_BASE: [u64; 27] = [
        0x8000_0000_0000_0000,
        0xa000_0000_0000_0000,
        0xc800_0000_0000_0000,
        0xfa00_0000_0000_0000,
        0x9c40_0000_0000_0000,
        0xc350_0000_0000_0000,
        0xf424_0000_0000_0000,
        0x9896_8000_0000_0000,
        0xbebc_2000_0000_0000,
        0xee6b_2800_0000_0000,
        0x9502_f900_0000_0000,
        0xba43_b740_0000_0000,
        0xe8d4_a510_0000_0000,
        0x9184_e72a_0000_0000,
        0xb5e6_20f4_8000_0000,
        0xe35f_a931_a000_0000,
        0x8e1b_c9bf_0400_0000,
        0xb1a2_bc2e_c500_0000,
        0xde0b_6b3a_7640_0000,
        0x8ac7_2304_89e8_0000,
        0xad78_ebc5_ac62_0000,
        0xd8d7_26b7_177a_8000,
        0x8786_7832_6eac_9000,
        0xa968_163f_0a57_b400,
        0xd3c2_1bce_cced_a100,
        0x8459_5161_4014_84a0,
        0xa56f_a5b9_9019_a5c8,
    ];
    const A_SCALE: [u64; 26] = [
        0x8049_a4ac_0c58_11ae,
        0xcf42_894a_5dce_35ea,
        0xa76c_5823_38ed_2621,
        0x873e_4f75_e222_4e68,
        0xda7f_5bf5_9096_6848,
        0xb080_392c_c434_9dec,
        0x8e93_8662_882a_f53e,
        0xe658_29b3_046b_0afa,
        0xba12_1a46_50e4_ddeb,
        0x964e_858c_91ba_2655,
        0xf2d5_6790_ab41_c2a2,
        0xc428_d05a_a475_1e4c,
        0x9e74_d1b7_91e0_7e48,
        0xcccc_cccc_cccc_cccc,
        0xcecb_8f27_f420_0f3a,
        0xa70c_3c40_a64e_6c51,
        0x86f0_ac99_b4e8_dafd,
        0xda01_ee64_1a70_8de9,
        0xb01a_e745_b101_e9e4,
        0x8e41_ade9_fbeb_c27d,
        0xe5d3_ef28_2a24_2e81,
        0xb9a7_4a06_37ce_2ee1,
        0x95f8_3d0a_1fb6_9cd9,
        0xf24a_01a7_3cf2_dccf,
        0xc3b8_3581_09e8_4f07,
        0x9e19_db92_b4e3_1ba9,
    ];
    const A_SCALE_LO: [u32; 26] = [
        0x205b_896d,
        0x5206_4cad,
        0xaf2a_f2b8,
        0x5a77_44a7,
        0xaf39_a475,
        0xbd8d_794e,
        0x547e_b47b,
        0x0cb4_a5a3,
        0x92f3_4d62,
        0x3a6a_07f9,
        0xfae2_7299,
        0xaa97_e14c,
        0x775e_a265,
        0xcccc_cccc,
        0x0000_0000,
        0x9990_90b6,
        0x69a0_28bb,
        0xe80e_6f48,
        0x5ec0_5dd0,
        0x1458_8f14,
        0x8f16_68c9,
        0x6d95_3e2c,
        0x4abd_af10,
        0xbc63_3b39,
        0x0a86_2f81,
        0x6c07_a2c2,
    ];

    let (group, remainder) = if power < 0 {
        if power == -1 {
            return A_SCALE[13];
        }
        let mut group = power / 27;
        let mut remainder = power % 27;
        if remainder != 0 {
            group -= 1;
            remainder += 27;
        }
        (group, remainder)
    } else if power < 27 {
        return A_BASE[power as usize];
    } else {
        (power / 27, power % 27)
    };
    let scale = A_SCALE[(group + 13) as usize];
    if remainder == 0 {
        return scale;
    }
    let (mut result, low) =
        fp_multiply160(scale, A_SCALE_LO[(group + 13) as usize], A_BASE[remainder as usize]);
    if (result & (1 << 63)) == 0 {
        result = (result << 1) | u64::from((low >> 31) & 1);
    }
    result
}

/// Stack form of `fp_decode_digits`: significant digits, digit count and
/// decimal point position for SQLite's `%!0.17g` formatting.
fn fp_decode_digits_stack(magnitude: f64) -> ([u8; 32], usize, i32) {
    let bits = magnitude.to_bits();
    let mut e = ((bits >> 52) & 0x7ff) as i32;
    let mut v = bits & 0x000f_ffff_ffff_ffff;
    if e == 0 {
        let shift = v.leading_zeros() as i32;
        v <<= shift;
        e = -1074 - shift;
    } else {
        v = (v << 11) | (1 << 63);
        e -= 1086;
    }

    let p = 17 - fp_pow2_to_10(e + 63);
    let product = u128::from(v) * u128::from(fp_power_of_ten(p));
    let mut h = (product >> 64) as u64;
    let shift = -(e + fp_pow10_to_2(p) + 2);
    h >>= shift as u32;
    let rounded = h.wrapping_add((h << 1) & 2) >> 1;

    let mut digits = [0u8; 32];
    let mut len = 0usize;
    let mut rest = rounded;
    while rest >= 10 {
        digits[len] = (rest % 10) as u8;
        len += 1;
        rest /= 10;
    }
    digits[len] = rest as u8;
    len += 1;
    digits[..len].reverse();
    let i_dp = len as i32 - p;
    (digits, len, i_dp)
}

/// Formats a float into a stack buffer exactly like SQLite 3.55
/// (`%!0.17g` with round-trip reduction), avoiding a heap allocation while
/// evaluating `LIKE` on a stored REAL.
#[allow(clippy::too_many_lines, clippy::float_cmp)]
fn format_real_bytes(value: f64) -> StackText {
    use std::fmt::Write as _;

    let mut out = StackText::new();
    if value.is_nan() {
        out.push_bytes(b"NaN");
        return out;
    }
    if value.is_infinite() {
        out.push_bytes(if value > 0.0 { b"Inf" } else { b"-Inf" });
        return out;
    }
    if value == 0.0 {
        out.push_bytes(b"0.0");
        return out;
    }

    let negative = value < 0.0;
    let magnitude = value.abs();
    let (mut digits, digits_len, mut i_dp) = fp_decode_digits_stack(magnitude);
    let mut n = digits_len;

    let round_trips = |prefix: u128, exponent: i32| -> bool {
        let mut buffer = StackText::new();
        write!(&mut buffer, "{prefix}e{exponent}")
            .ok()
            .and_then(|()| std::str::from_utf8(buffer.as_bytes()).ok())
            .and_then(|text| text.parse::<f64>().ok())
            .is_some_and(|parsed| parsed == magnitude)
    };
    let mut round = 17;
    if digits[15] == 9 && digits[14] == 9 {
        let mut jj = 14;
        while jj > 0 && digits[jj - 1] == 9 {
            jj -= 1;
        }
        let mut prefix: u128 = 0;
        for &digit in &digits[..jj] {
            prefix = prefix * 10 + u128::from(digit);
        }
        prefix += 1;
        if round_trips(prefix, i_dp - jj as i32) {
            round = jj + 1;
        }
    } else if i_dp >= n as i32 || (digits[15] == 0 && digits[14] == 0 && digits[13] == 0) {
        let mut jj = 13;
        while jj > 0 && digits[jj - 1] == 0 {
            jj -= 1;
        }
        let mut prefix: u128 = 0;
        for &digit in &digits[..jj] {
            prefix = prefix * 10 + u128::from(digit);
        }
        if round_trips(prefix, i_dp - jj as i32) {
            round = jj + 1;
        }
    }

    n = round;
    if n < digits_len && digits[n] >= 5 {
        let mut j = n - 1;
        loop {
            digits[j] += 1;
            if digits[j] <= 9 {
                break;
            }
            digits[j] = 0;
            if j == 0 {
                for index in (0..digits_len).rev() {
                    digits[index + 1] = digits[index];
                }
                digits[0] = 1;
                n += 1;
                i_dp += 1;
                break;
            }
            j -= 1;
        }
    }
    while n > 1 && digits[n - 1] == 0 {
        n -= 1;
    }

    let digits = &digits[..n];
    if negative {
        out.push(b'-');
    }

    let exponent = i_dp - 1;
    if !(-4..17).contains(&exponent) {
        out.push(b'0' + digits[0]);
        out.push(b'.');
        if n > 1 {
            for &digit in &digits[1..] {
                out.push(b'0' + digit);
            }
        } else {
            out.push(b'0');
        }
        out.push(b'e');
        let _ = write!(
            &mut out,
            "{}{:02}",
            if exponent < 0 { '-' } else { '+' },
            exponent.abs()
        );
        return out;
    }

    if i_dp <= 0 {
        out.push_bytes(b"0.");
        for _ in 0..(-i_dp) {
            out.push(b'0');
        }
        for &digit in digits {
            out.push(b'0' + digit);
        }
    } else if i_dp as usize >= n {
        for &digit in digits {
            out.push(b'0' + digit);
        }
        for _ in 0..(i_dp as usize - n) {
            out.push(b'0');
        }
        out.push_bytes(b".0");
    } else {
        for (index, &digit) in digits.iter().enumerate() {
            if index == i_dp as usize {
                out.push(b'.');
            }
            out.push(b'0' + digit);
        }
    }
    out
}

/// Extracts an integer from raw serial types 1..=6, 8 and 9.
///
/// This mirrors what `record::decode` would produce for those serial types.
/// REAL, TEXT, BLOB, NULL and reserved serial types return `None`.
#[inline]
fn raw_integer(raw: &RawField<'_>) -> Option<i64> {
    raw_integer_parts(raw.serial_type, raw.bytes)
}

/// Extracts an integer from a serial type and borrowed body bytes, matching
/// [`raw_integer`] without constructing a [`RawField`].
#[inline]
fn raw_integer_parts(serial_type: u64, bytes: &[u8]) -> Option<i64> {
    match serial_type {
        1..=6 => Some(read_signed_be(bytes)),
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
        Expr::Parenthesized(inner)
        | Expr::Unary {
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
        let payload = manual_record(&[15, 6], b"a");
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
        assert_eq!(prefilter.targets, Vec::<FieldTarget>::new());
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
        assert_eq!(prefilter.targets, Vec::<FieldTarget>::new());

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
    fn exact_prefilter_for(sql: &str, layout: &ColumnLayout) -> RecordPrefilter {
        let statement =
            crate::sql::parser::parse_statement(&format!("SELECT * FROM t WHERE {sql}"))
                .unwrap();
        let crate::sql::ast::Statement::Select(select) = statement else {
            panic!("expected a select");
        };
        let filter = crate::exec::vector::filter::Filter::compile(
            select.filter.as_ref().unwrap(),
            layout,
        );
        let prefilter = filter
            .exact_prefilter(layout)
            .unwrap_or_else(|| panic!("expected exact prefilter for `{sql}`"));
        assert!(prefilter.is_exact());
        prefilter
    }

    fn full_filter_keeps(sql: &str, layout: &ColumnLayout, row: &[Value]) -> bool {
        let statement =
            crate::sql::parser::parse_statement(&format!("SELECT * FROM t WHERE {sql}"))
                .unwrap();
        let crate::sql::ast::Statement::Select(select) = statement else {
            panic!("expected a select");
        };
        let filter = crate::exec::vector::filter::Filter::compile(
            select.filter.as_ref().unwrap(),
            layout,
        );
        let batch = crate::exec::batch::Batch::from_rows(&[row.to_vec()]);
        !filter.apply(&batch, layout).unwrap().is_empty()
    }

    #[test]
    fn exact_like_real_formatting_matches_cli_text() {
        for value in [
            -5.0 / 15.0,
            1.0 / 3.0,
            2.0 / 3.0,
            1.0 / 9.0,
            1.0 / 7.0,
            1.025_641_025_641_025_6,
            49.47,
            0.1,
            0.0,
            -0.0,
            1.5,
            2.0,
            -2.25,
            1e16,
            1e17,
            1e20,
            1e-4,
            1e-5,
            5e-324,
            f64::MAX,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            let expected = Value::Real(value).to_cli_string();
            let rendered = format_real_bytes(value);
            assert_eq!(
                std::str::from_utf8(rendered.as_bytes()).unwrap(),
                expected,
                "real={value:?}"
            );
        }
    }

    #[test]
    fn exact_prefilter_matches_full_filter_for_every_storage_class() {
        let layout = ColumnLayout {
            table: "t".to_owned(),
            columns: vec!["a".to_owned(), "s".to_owned(), "b".to_owned()],
            collations: vec![
                crate::storage::record::Collation::Binary;
                3
            ],
            affinities: vec![Affinity::Integer, Affinity::Text, Affinity::Numeric],
            has_rowid: true,
        };
        let a_values = [
            Value::Null,
            Value::Integer(7),
            Value::Integer(5),
            Value::Integer(10),
            Value::Integer(i64::MIN),
            Value::Real(7.0),
            Value::Real(10.5),
            Value::Text("7".to_owned()),
            Value::Text("abc".to_owned()),
            Value::Blob(vec![7]),
        ];
        let s_values = [
            Value::Null,
            Value::Text("abc".to_owned()),
            Value::Text("ABCtail".to_owned()),
            Value::Text("ab\0tail".to_owned()),
            Value::Text("é".to_owned()),
            Value::Text(String::new()),
            Value::Integer(123),
            Value::Integer(-7),
            Value::Real(1.5),
            Value::Real(123.0),
            Value::Real(1.0 / 9.0),
            Value::Blob(b"abc".to_vec()),
            Value::Blob(b"abc\0tail".to_vec()),
            Value::Blob(vec![0xff]),
        ];
        let predicates = [
            "a = 7",
            "a != 7",
            "a < 7",
            "a <= 7",
            "a > 7",
            "a >= 7",
            "7 < a",
            "a = -9223372036854775808",
            "a BETWEEN 3 AND 10",
            "a NOT BETWEEN 3 AND 10",
            "a BETWEEN 10 AND 3",
            "a NOT BETWEEN 10 AND 3",
            "b BETWEEN 3 AND 10",
            "b NOT BETWEEN 3 AND 10",
            "s LIKE 'ab%'",
            "s LIKE 'abc'",
            "s LIKE ''",
            "s LIKE '123%'",
            "a BETWEEN 3 AND 10 AND s LIKE 'ab%'",
        ];
        for sql in predicates {
            let prefilter = exact_prefilter_for(sql, &layout);
            for a in &a_values {
                for s in &s_values {
                    let row = vec![a.clone(), s.clone(), a.clone()];
                    let payload = encode(&row);
                    let expected = full_filter_keeps(sql, &layout, &row);
                    let actual = prefilter.matches_exact(&payload, TextEncoding::Utf8).unwrap();
                    assert_eq!(
                        actual, expected,
                        "sql=`{sql}` a={a:?} s={s:?}"
                    );
                }
            }
            // Missing trailing columns decode as NULL.
            for row in [
                vec![],
                vec![Value::Integer(7)],
                vec![Value::Integer(7), Value::Text("abc".to_owned())],
            ] {
                let payload = encode(&row);
                let expected = full_filter_keeps(sql, &layout, &row);
                let actual = prefilter.matches_exact(&payload, TextEncoding::Utf8).unwrap();
                assert_eq!(actual, expected, "sql=`{sql}` missing row={row:?}");
            }
        }
    }

    #[test]
    fn exact_prefilter_validates_inspected_text() {
        let layout = ColumnLayout {
            table: "t".to_owned(),
            columns: vec!["a".to_owned(), "s".to_owned()],
            collations: vec![crate::storage::record::Collation::Binary; 2],
            affinities: vec![Affinity::Integer, Affinity::Text],
            has_rowid: true,
        };
        let payload = manual_record(&[1, 15], &[7, 0x80]);
        for sql in ["s LIKE 'a%'", "a = 7 AND s LIKE 'a%'"] {
            let prefilter = exact_prefilter_for(sql, &layout);
            let error = prefilter
                .matches_exact(&payload, TextEncoding::Utf8)
                .unwrap_err();
            assert!(
                matches!(error, Error::Unsupported("non-UTF-8 text")),
                "sql=`{sql}` error={error:?}"
            );
        }
    }

    #[test]
    fn simple_exact_matches_record_paths_agree_with_exact_prefilter() {
        let layout = ColumnLayout {
            table: "t".to_owned(),
            columns: vec!["a".to_owned(), "s".to_owned()],
            collations: vec![crate::storage::record::Collation::Binary; 2],
            affinities: vec![Affinity::Integer, Affinity::Text],
            has_rowid: true,
        };
        let payloads = [
            encode(&[Value::Integer(15), Value::Text("row 10".to_owned())]),
            encode(&[Value::Integer(15), Value::Text("row 2".to_owned())]),
            encode(&[Value::Integer(9), Value::Text("row 10".to_owned())]),
            encode(&[Value::Null, Value::Real(15.0)]),
            encode(&[
                Value::Text("15".to_owned()),
                Value::Blob(b"row 10".to_vec()),
            ]),
            encode(&[Value::Integer(15)]),
            encode(&[]),
            manual_record(&[3, 15], &[0, 0, 15, b'r']),
        ];
        for sql in [
            "a BETWEEN 10 AND 20",
            "a > 10",
            "s LIKE 'row 1%'",
            "s LIKE 'row 10'",
            "a BETWEEN 10 AND 20 AND s LIKE 'row 1%'",
        ] {
            let prefilter = exact_prefilter_for(sql, &layout);
            let simple = prefilter.simple_exact().expect("simple shape");
            for payload in &payloads {
                let expected =
                    format!("{:?}", prefilter.matches_exact(payload, TextEncoding::Utf8));
                let actual =
                    format!("{:?}", simple.matches_record(payload, TextEncoding::Utf8));
                assert_eq!(actual, expected, "sql=`{sql}` payload={payload:?}");
                let expected_kept = prefilter
                    .matches_exact(payload, TextEncoding::Utf8)
                    .unwrap();
                for column in [0usize, 1, 2, 5] {
                    let (kept, raw) = simple
                        .match_record_with_column(payload, column, TextEncoding::Utf8)
                        .unwrap();
                    assert_eq!(kept, expected_kept, "sql=`{sql}` column={column}");
                    let expected_raw = crate::storage::record::raw_field(payload, column)
                        .unwrap()
                        .map(|raw| (raw.field, raw.serial_type, raw.bytes.to_vec()));
                    let actual_raw = raw.map(|raw| {
                        (raw.field, raw.serial_type, raw.bytes.to_vec())
                    });
                    assert_eq!(
                        actual_raw, expected_raw,
                        "sql=`{sql}` column={column} payload={payload:?}"
                    );
                }
            }
            // Non-UTF-8 text bytes are kept without error under UTF-16.
            let invalid = manual_record(&[1, 15], &[7, 0x80]);
            let expected = format!(
                "{:?}",
                prefilter.matches_exact(&invalid, TextEncoding::Utf16Le)
            );
            let actual = format!(
                "{:?}",
                simple.matches_record(&invalid, TextEncoding::Utf16Le)
            );
            assert_eq!(actual, expected, "utf16 sql=`{sql}`");
        }
    }
}
