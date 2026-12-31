//! Predicate compilation and three-valued filtering.
//!
//! A WHERE clause is compiled once into a [`Filter`]: simple comparisons,
//! `BETWEEN`, `IN`, `IS NULL` and `LIKE` become tight kernels with the same
//! affinity and collation rules as [`eval`](crate::exec::eval), while anything
//! else stays a [`Predicate::General`] expression evaluated per row.
//! `AND`/`OR` evaluate their operands left to right and only on rows whose
//! result is still undecided.

use std::{cell::RefCell, cmp::Ordering};

use crate::{
    error::Result,
    exec::{
        batch::Batch,
        eval::{self, RowContext},
        vector::{
            ColumnLayout, batch_row_values_into,
            prefilter::{
                RawPredicate, RecordPrefilter, integer_prefilter_affinity, is_comparison_op,
                is_integer_literal, layout_affinity, like_prefilter_affinity,
            },
        },
    },
    sql::ast::{BinaryOp, Expr, UnaryOp},
    storage::{
        pager::TextEncoding,
        record::{Affinity, Collation, Value, current_text_encoding},
    },
};

/// Borrowed placeholder for a missing batch cell.
static NULL_VALUE: Value = Value::Null;

/// The precompiled shape of a constant `LIKE` pattern.
#[derive(Debug, Clone)]
enum LikeMatcher {
    /// The `ESCAPE` operand is NULL, so every row is NULL.
    NullEscape,
    /// The pattern is NULL, so every row is NULL.
    NullPattern,
    /// A literal ASCII pattern with no wildcards or active escapes.
    Exact(String),
    /// A literal ASCII prefix followed by one or more `%`.
    Prefix(String),
    /// Any other pattern, evaluated through [`eval::like`] per row.
    General(Value, Option<Value>),
}

/// A SQL three-valued truth value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Truth {
    /// FALSE.
    False,
    /// TRUE.
    True,
    /// NULL / UNKNOWN.
    Null,
}

impl Truth {
    fn from_bool(value: bool) -> Self {
        if value { Self::True } else { Self::False }
    }

    fn from_value(value: &Value) -> Self {
        if value.is_null() {
            Self::Null
        } else {
            Self::from_bool(eval::is_truthy(value))
        }
    }

    fn not(self) -> Self {
        match self {
            Self::False => Self::True,
            Self::True => Self::False,
            Self::Null => Self::Null,
        }
    }
}

/// A compiled predicate.
#[derive(Debug, Clone)]
enum Predicate {
    Constant(Truth),
    Compare {
        column: usize,
        constant: Value,
        op: BinaryOp,
        reversed: bool,
        collation: Collation,
        column_affinity: Option<crate::storage::record::Affinity>,
        /// Whether the source constant expression was an integer literal.
        integer_literal: bool,
    },
    Is {
        column: usize,
        constant: Value,
        not: bool,
        collation: Collation,
    },
    IsNull {
        column: usize,
        not: bool,
    },
    Between {
        column: usize,
        low: Value,
        high: Value,
        low_collation: Collation,
        high_collation: Collation,
        not: bool,
        /// Whether both source bounds were integer literals.
        integer_bounds: bool,
    },
    InList {
        column: usize,
        values: Vec<Value>,
        not: bool,
        collation: Collation,
    },
    Like {
        column: usize,
        pattern: Value,
        escape: Option<Value>,
        matcher: LikeMatcher,
    },
    And(Vec<Self>),
    Or(Vec<Self>),
    Not(Box<Self>),
    General(Expr),
}

/// A compiled WHERE clause.
#[derive(Debug, Clone)]
pub struct Filter {
    predicate: Predicate,
}

/// The logical rows an evaluation step still has to visit.
///
/// Top-level evaluation covers `0..len` without materializing an index
/// vector; short-circuiting `AND`/`OR` passes the remaining row indexes.
#[derive(Clone, Copy)]
enum Rows<'a> {
    All(usize),
    Some(&'a [usize]),
}

macro_rules! for_rows {
    ($rows:expr, |$row:ident| $body:block) => {
        match $rows {
            Rows::All(len) => {
                for $row in 0..len $body
            }
            Rows::Some(rows) => {
                for &$row in rows $body
            }
        }
    };
}

/// Sets `out` at every row in `rows` to `value`.
fn fill_rows(rows: Rows<'_>, out: &mut [Truth], value: Truth) {
    match rows {
        Rows::All(len) => out[..len].fill(value),
        Rows::Some(indices) => {
            for &row in indices {
                out[row] = value;
            }
        }
    }
}

/// Appends every row in `rows` whose current truth value is not `decided`.
fn collect_undecided(rows: Rows<'_>, out: &[Truth], decided: Truth, pending: &mut Vec<usize>) {
    match rows {
        Rows::All(len) => pending.extend(
            out[..len]
                .iter()
                .enumerate()
                .filter_map(|(row, value)| (*value != decided).then_some(row)),
        ),
        Rows::Some(indices) => {
            pending.extend(indices.iter().copied().filter(|&row| out[row] != decided));
        }
    }
}

/// Reusable per-thread buffers for filter evaluation.
#[derive(Default)]
struct FilterScratch {
    truth: Vec<Truth>,
    kept: Vec<u32>,
    pending: Vec<Vec<usize>>,
    partial: Vec<Vec<Truth>>,
}

/// Reusable buffer pools and recursion depth shared by the AND/OR rest loops.
struct RestScratch<'a> {
    pending_buffers: &'a mut Vec<Vec<usize>>,
    partial_buffers: &'a mut Vec<Vec<Truth>>,
    depth: usize,
}

impl<'a> RestScratch<'a> {
    fn reborrow(
        pending_buffers: &'a mut Vec<Vec<usize>>,
        partial_buffers: &'a mut Vec<Vec<Truth>>,
        depth: usize,
    ) -> Self {
        Self { pending_buffers, partial_buffers, depth }
    }
}

fn take_buffer<T>(pool: &mut Vec<Vec<T>>, depth: usize) -> Vec<T> {
    while pool.len() <= depth {
        pool.push(Vec::new());
    }
    std::mem::take(&mut pool[depth])
}

fn put_buffer<T>(pool: &mut [Vec<T>], depth: usize, mut buffer: Vec<T>) {
    buffer.clear();
    pool[depth] = buffer;
}

thread_local! {
    static FILTER_SCRATCH: RefCell<FilterScratch> = RefCell::new(FilterScratch::default());
}

impl Filter {
    /// Compiles an expression against a table layout.
    #[must_use]
    pub fn compile(expr: &Expr, layout: &ColumnLayout) -> Self {
        let table = layout.table_row(&[]);
        let context = RowContext::new(std::slice::from_ref(&table));
        Self {
            predicate: compile(expr, &context),
        }
    }

    /// Wraps an arbitrary expression, evaluated row by row.
    #[must_use]
    pub fn general(expr: &Expr) -> Self {
        Self {
            predicate: Predicate::General(expr.clone()),
        }
    }

    /// Compiles this filter into a conservative raw-record prefilter.
    ///
    /// Returns `Some` only when the entire top-level `AND` conjunction is
    /// provably safe to prefilter. Every conjunct, recursively flattening
    /// nested `AND`s, must be one of:
    ///
    /// - a constant `TRUE` (contributes no term);
    /// - an integer comparison on a direct column with a `Blob`, `Numeric` or
    ///   `Integer` declared affinity (never `Text` or `Real`);
    /// - an integer `BETWEEN` / `NOT BETWEEN` under the same affinity rule;
    /// - an ASCII `LIKE` exact or prefix matcher with no `ESCAPE` clause, no
    ///   NUL and no wildcard in the literal, on a column whose declared
    ///   affinity is not `Real`.
    ///
    /// Any unsupported conjunct (`OR`, `NOT`, `IN`, `IS`, `IS NULL`, a
    /// general expression, a non-integer comparison/bound, a `LIKE` general or
    /// NULL matcher, etc.) makes the whole method return `None`; it never
    /// derives a prefilter from only a subset of the conjunction.
    ///
    /// # Caller preconditions
    ///
    /// [`RecordPrefilter`] does not know how columns are materialized, and
    /// this method only sees `layout`. Before using a returned prefilter to
    /// skip record decoding, the caller must ensure that:
    ///
    /// - every column in [`RecordPrefilter::columns`] is a direct stored
    ///   column of the scanned table, is included in the decoded columns, and
    ///   is not a rowid alias, a default-filled column, or a
    ///   generated/computed/merged/expression column;
    /// - for a UTF-8 database, the text of **every** decoded column target
    ///   (not just the columns in [`RecordPrefilter::columns`]) is validated in
    ///   record order before skipping decode, so invalid UTF-8 still reports
    ///   the same error it would during eager decode. On UTF-16 databases this
    ///   validation must not run (the prefilter itself only inspects UTF-8
    ///   `LIKE` fields and keeps UTF-16 fields);
    /// - the full [`Filter::apply`] (or [`Filter::evaluate`]) still runs on
    ///   every row that the prefilter keeps; the prefilter is never the
    ///   authority for three-valued logic, affinity, collation or errors.
    ///
    /// The prefilter only rejects a row when the filter is definitely not
    /// `TRUE`, so it has no false negatives for those safe terms; non-integer
    /// values in integer terms, non-text values in `LIKE`, NULLs and missing
    /// fields are always kept.
    #[must_use]
    pub fn prefilter(&self, layout: &ColumnLayout) -> Option<RecordPrefilter> {
        let mut predicates = Vec::new();
        if !collect_prefilter(&self.predicate, layout, &mut predicates) {
            return None;
        }
        RecordPrefilter::compile(&predicates)
    }

    /// Compiles this filter into an exact raw-record prefilter.
    ///
    /// Like [`Filter::prefilter`], returns `Some` only when the entire
    /// top-level `AND` conjunction consists of simple integer comparisons,
    /// integer `BETWEEN`/`NOT BETWEEN` and ASCII `LIKE` prefix/exact matchers
    /// on direct stored columns with compatible affinities. The returned
    /// prefilter is marked exact: on the exact evaluation path it decides
    /// every stored storage class (including NULL, missing trailing fields,
    /// REAL, TEXT, BLOB and numeric-looking values) with SQLite's
    /// three-valued logic, so a row passes if and only if the compiled filter
    /// is `TRUE`.
    ///
    /// The same caller preconditions as [`Filter::prefilter`] apply, except
    /// that an exact prefilter's columns do not need to be decoded into the
    /// batch: the scan inspects them from the raw record payload. They still
    /// must be direct stored columns (not rowid aliases, default-filled or
    /// generated/computed columns), and the database text encoding must be
    /// UTF-8 for `LIKE` exactness.
    #[must_use]
    pub fn exact_prefilter(&self, layout: &ColumnLayout) -> Option<RecordPrefilter> {
        let mut predicates = Vec::new();
        if !collect_prefilter(&self.predicate, layout, &mut predicates) {
            return None;
        }
        RecordPrefilter::compile(&predicates).map(RecordPrefilter::into_exact)
    }

    /// Evaluates the predicate for every row, keeping only TRUE.
    pub fn apply(&self, batch: &Batch, layout: &ColumnLayout) -> Result<Batch> {
        FILTER_SCRATCH.with(|cell| match cell.try_borrow_mut() {
            Ok(mut scratch) => self.apply_with(&mut scratch, batch, layout),
            Err(_) => self.apply_with(&mut FilterScratch::default(), batch, layout),
        })
    }

    fn apply_with(
        &self,
        scratch: &mut FilterScratch,
        batch: &Batch,
        layout: &ColumnLayout,
    ) -> Result<Batch> {
        let FilterScratch {
            truth,
            kept,
            pending,
            partial,
        } = scratch;
        let identity = is_identity(batch);
        let len = batch.len();
        kept.clear();
        kept.reserve(len);
        if self.predicate.is_leaf() {
            self.predicate
                .eval_leaf(batch, layout, identity, Rows::All(len), |row, value| {
                    if value == Truth::True {
                        kept.push(row as u32);
                    }
                })?;
            return Ok(batch.take(kept.as_slice()));
        }
        if let Predicate::And(parts) = &self.predicate
            && let Some((first, rest)) = parts.split_first()
            && first.is_leaf()
        {
            if truth.len() < len {
                truth.resize(len, Truth::Null);
            }
            let mut active = take_buffer(pending, 0);
            active.clear();
            first.eval_leaf(batch, layout, identity, Rows::All(len), |row, value| {
                if value != Truth::False {
                    truth[row] = value;
                    active.push(row);
                }
            })?;
            if !rest.is_empty() && !active.is_empty() {
                let mut rest_scratch = RestScratch::reborrow(pending, partial, 0);
                eval_and_rest(
                    rest,
                    batch,
                    layout,
                    identity,
                    &mut active,
                    truth,
                    &mut rest_scratch,
                )?;
            }
            for &row in &active {
                if truth[row] == Truth::True {
                    kept.push(row as u32);
                }
            }
            put_buffer(pending, 0, active);
            return Ok(batch.take(kept.as_slice()));
        }
        truth.clear();
        truth.resize(len, Truth::Null);
        self.predicate.eval_rows(
            batch,
            layout,
            identity,
            Rows::All(len),
            truth,
            pending,
            partial,
            0,
        )?;
        for (logical, value) in truth.iter().enumerate() {
            if *value == Truth::True {
                kept.push(logical as u32);
            }
        }
        Ok(batch.take(kept.as_slice()))
    }

    /// Evaluates the predicate for every row of a batch.
    pub fn evaluate(&self, batch: &Batch, layout: &ColumnLayout) -> Result<Vec<Truth>> {
        let mut out = vec![Truth::Null; batch.len()];
        let mut pending_buffers = Vec::new();
        let mut partial_buffers = Vec::new();
        let identity = is_identity(batch);
        self.predicate.eval_rows(
            batch,
            layout,
            identity,
            Rows::All(batch.len()),
            &mut out,
            &mut pending_buffers,
            &mut partial_buffers,
            0,
        )?;
        Ok(out)
    }
}

/// Collects the raw prefilter predicates for a top-level conjunction.
///
/// Returns `false` if any conjunct (including nested `AND` operands) is not
/// provably safe; the caller must then discard the whole prefilter.
fn collect_prefilter(
    predicate: &Predicate,
    layout: &ColumnLayout,
    out: &mut Vec<RawPredicate>,
) -> bool {
    match predicate {
        Predicate::And(parts) => {
            for part in parts {
                if !collect_prefilter(part, layout, out) {
                    return false;
                }
            }
            true
        }
        // A constant TRUE conjunct is trivially safe and contributes no term.
        Predicate::Constant(Truth::True) => true,
        Predicate::Compare {
            column,
            constant,
            op,
            reversed,
            integer_literal,
            ..
        } => {
            let Value::Integer(constant) = constant else {
                return false;
            };
            if !integer_literal
                || !layout_affinity(layout, *column).is_some_and(integer_prefilter_affinity)
            {
                return false;
            }
            let Some(predicate) =
                RawPredicate::compare_int(*column, *op, *constant, *reversed)
            else {
                return false;
            };
            out.push(predicate);
            true
        }
        Predicate::Between {
            column,
            low,
            high,
            not,
            integer_bounds,
            ..
        } => {
            let (Value::Integer(low), Value::Integer(high)) = (low, high) else {
                return false;
            };
            if !integer_bounds
                || !layout_affinity(layout, *column).is_some_and(integer_prefilter_affinity)
            {
                return false;
            }
            out.push(RawPredicate::between_int(*column, *low, *high, *not));
            true
        }
        Predicate::Like {
            column,
            pattern,
            escape,
            ..
        } => {
            if escape.is_some()
                || !layout_affinity(layout, *column).is_some_and(like_prefilter_affinity)
            {
                return false;
            }
            let Value::Text(pattern) = pattern else {
                return false;
            };
            let Some(predicate) = RawPredicate::like(*column, pattern) else {
                return false;
            };
            out.push(predicate);
            true
        }
        _ => false,
    }
}

/// Whether a batch's selection is the identity mapping.
///
/// A batch's selection is strictly increasing and holds valid physical row
/// indexes, so it is the identity exactly when it covers every physical row.
#[inline]
fn is_identity(batch: &Batch) -> bool {
    batch.len() == batch.physical_len()
}

/// Reads one predicate column with the selection lookup hoisted per predicate.
#[derive(Clone, Copy)]
enum ColumnView<'a> {
    Missing,
    Direct(&'a [Value]),
    Selected {
        values: &'a [Value],
        selection: &'a [u32],
    },
}

impl<'a> ColumnView<'a> {
    #[inline]
    fn new(batch: &'a Batch, column: usize, identity: bool) -> Self {
        match batch.physical_column(column) {
            None => Self::Missing,
            Some(values) if identity => Self::Direct(values),
            Some(values) => Self::Selected {
                values,
                selection: batch.selection(),
            },
        }
    }

    #[inline]
    fn get(self, logical: usize) -> &'a Value {
        match self {
            Self::Direct(values) => values.get(logical).unwrap_or(&NULL_VALUE),
            Self::Selected { values, selection } => selection
                .get(logical)
                .and_then(|&physical| values.get(physical as usize))
                .unwrap_or(&NULL_VALUE),
            Self::Missing => &NULL_VALUE,
        }
    }
}

impl Predicate {
    /// Whether the predicate is a single kernel without boolean structure.
    fn is_leaf(&self) -> bool {
        !matches!(self, Self::And(_) | Self::Or(_) | Self::Not(_))
    }

    /// Evaluates a leaf predicate, emitting each row's truth value.
    #[allow(clippy::too_many_lines)]
    fn eval_leaf<F>(
        &self,
        batch: &Batch,
        layout: &ColumnLayout,
        identity: bool,
        rows: Rows<'_>,
        mut emit: F,
    ) -> Result<()>
    where
        F: FnMut(usize, Truth),
    {
        // The text encoding is fixed for the whole statement; resolve the
        // thread-local once per leaf/batch instead of on every generic
        // value comparison in the row loops below.
        let encoding = current_text_encoding();
        match self {
            Self::Constant(truth) => {
                for_rows!(rows, |row| {
                    emit(row, *truth);
                });
            }
            Self::Compare {
                column,
                constant,
                op,
                reversed,
                collation,
                column_affinity,
                integer_literal: _,
            } => {
                let view = ColumnView::new(batch, *column, identity);
                for_rows!(rows, |row| {
                    let raw = view.get(row);
                    let owned;
                    let value = match column_affinity {
                        Some(affinity) if converts_value(*affinity, raw) => {
                            owned = raw.apply_affinity(*affinity);
                            &owned
                        }
                        _ => raw,
                    };
                    let ordering = if *reversed {
                        compare_values(constant, value, *collation, encoding)
                    } else {
                        compare_values(value, constant, *collation, encoding)
                    };
                    emit(
                        row,
                        match ordering {
                            None => Truth::Null,
                            Some(ordering) => Truth::from_bool(compare_op(*op, ordering)),
                        },
                    );
                });
            }
            Self::Is {
                column,
                constant,
                not,
                collation,
            } => {
                let view = ColumnView::new(batch, *column, identity);
                for_rows!(rows, |row| {
                    let value = view.get(row);
                    let equal = match (value, constant) {
                        (Value::Null, Value::Null) => true,
                        (Value::Null, _) | (_, Value::Null) => false,
                        _ => compare_values(value, constant, *collation, encoding)
                            == Some(Ordering::Equal),
                    };
                    emit(row, Truth::from_bool(equal != *not));
                });
            }
            Self::IsNull { column, not } => {
                let view = ColumnView::new(batch, *column, identity);
                for_rows!(rows, |row| {
                    let is_null = view.get(row).is_null();
                    emit(row, Truth::from_bool(is_null != *not));
                });
            }
            Self::Between {
                column,
                low,
                high,
                low_collation,
                high_collation,
                not,
                integer_bounds: _,
            } => {
                let view = ColumnView::new(batch, *column, identity);
                match (low, high) {
                    (Value::Integer(low_bound), Value::Integer(high_bound)) => {
                        for_rows!(rows, |row| {
                            let result = match view.get(row) {
                                Value::Integer(value) => {
                                    Truth::from_bool(*value >= *low_bound && *value <= *high_bound)
                                }
                                // NULL AND NULL is NULL; skip the two generic
                                // comparisons `between_slow` would perform.
                                Value::Null => Truth::Null,
                                value => between_slow(
                                    value,
                                    low,
                                    high,
                                    *low_collation,
                                    *high_collation,
                                    encoding,
                                ),
                            };
                            emit(row, if *not { result.not() } else { result });
                        });
                    }
                    _ => {
                        for_rows!(rows, |row| {
                            let result = between_slow(
                                view.get(row),
                                low,
                                high,
                                *low_collation,
                                *high_collation,
                                encoding,
                            );
                            emit(row, if *not { result.not() } else { result });
                        });
                    }
                }
            }
            Self::InList {
                column,
                values,
                not,
                collation,
            } => {
                let view = ColumnView::new(batch, *column, identity);
                if values.is_empty() {
                    // An empty set is always false, even for a NULL operand:
                    // `x IN ()` is 0 and `x NOT IN ()` is 1.
                    let result = if *not { Truth::True } else { Truth::False };
                    for_rows!(rows, |row| {
                        emit(row, result);
                    });
                } else {
                    for_rows!(rows, |row| {
                        let value = view.get(row);
                        let is_null = value.is_null();
                        let mut saw_null = is_null;
                        let mut found = false;
                        if !is_null {
                            for item in values {
                                if item.is_null() {
                                    saw_null = true;
                                    continue;
                                }
                                if compare_values(value, item, *collation, encoding)
                                    == Some(Ordering::Equal)
                                {
                                    found = true;
                                    break;
                                }
                            }
                        }
                        let result = if found {
                            Truth::True
                        } else if saw_null {
                            Truth::Null
                        } else {
                            Truth::False
                        };
                        emit(row, if *not { result.not() } else { result });
                    });
                }
            }
            Self::Like {
                column,
                pattern,
                escape,
                matcher,
            } => {
                let view = ColumnView::new(batch, *column, identity);
                match matcher {
                    LikeMatcher::NullEscape | LikeMatcher::NullPattern => {
                        for_rows!(rows, |row| {
                            emit(row, Truth::Null);
                        });
                    }
                    LikeMatcher::Exact(literal) => {
                        for_rows!(rows, |row| {
                            let value = view.get(row);
                            emit(
                                row,
                                like_match_fast(value, literal, false, pattern, escape.as_ref())?,
                            );
                        });
                    }
                    LikeMatcher::Prefix(prefix) => {
                        for_rows!(rows, |row| {
                            let value = view.get(row);
                            emit(
                                row,
                                like_match_fast(value, prefix, true, pattern, escape.as_ref())?,
                            );
                        });
                    }
                    LikeMatcher::General(pattern, escape) => {
                        for_rows!(rows, |row| {
                            let value = view.get(row);
                            let result = eval::like(value, pattern, escape.as_ref())?;
                            emit(row, Truth::from_value(&result));
                        });
                    }
                }
            }
            Self::General(expr) => {
                let mut values = Vec::with_capacity(batch.width());
                for_rows!(rows, |row| {
                    batch_row_values_into(batch, row, &mut values);
                    let table = layout.table_row(&values);
                    let context = RowContext::with_encoding(std::slice::from_ref(&table), encoding);
                    let value = eval::eval(expr, &context)?;
                    emit(row, Truth::from_value(&value));
                });
            }
            Self::And(_) | Self::Or(_) | Self::Not(_) => {
                unreachable!("compound predicates are not leaves");
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn eval_rows(
        &self,
        batch: &Batch,
        layout: &ColumnLayout,
        identity: bool,
        rows: Rows<'_>,
        out: &mut [Truth],
        pending_buffers: &mut Vec<Vec<usize>>,
        partial_buffers: &mut Vec<Vec<Truth>>,
        depth: usize,
    ) -> Result<()> {
        match self {
            Self::And(parts) => {
                let Some((first, rest)) = parts.split_first() else {
                    fill_rows(rows, out, Truth::True);
                    return Ok(());
                };
                first.eval_rows(
                    batch,
                    layout,
                    identity,
                    rows,
                    out,
                    pending_buffers,
                    partial_buffers,
                    depth + 1,
                )?;
                if rest.is_empty() {
                    return Ok(());
                }
                let mut pending = take_buffer(pending_buffers, depth);
                pending.clear();
                collect_undecided(rows, out, Truth::False, &mut pending);
                if !pending.is_empty() {
                    let mut scratch = RestScratch::reborrow(pending_buffers, partial_buffers, depth);
                    eval_and_rest(
                        rest,
                        batch,
                        layout,
                        identity,
                        &mut pending,
                        out,
                        &mut scratch,
                    )?;
                }
                put_buffer(pending_buffers, depth, pending);
            }
            Self::Or(parts) => {
                let Some((first, rest)) = parts.split_first() else {
                    fill_rows(rows, out, Truth::False);
                    return Ok(());
                };
                first.eval_rows(
                    batch,
                    layout,
                    identity,
                    rows,
                    out,
                    pending_buffers,
                    partial_buffers,
                    depth + 1,
                )?;
                if rest.is_empty() {
                    return Ok(());
                }
                let mut pending = take_buffer(pending_buffers, depth);
                pending.clear();
                collect_undecided(rows, out, Truth::True, &mut pending);
                if pending.is_empty() {
                    put_buffer(pending_buffers, depth, pending);
                    return Ok(());
                }
                let mut scratch = RestScratch::reborrow(pending_buffers, partial_buffers, depth);
                eval_or_rest(
                    rest,
                    batch,
                    layout,
                    identity,
                    &mut pending,
                    out,
                    &mut scratch,
                )?;
                put_buffer(pending_buffers, depth, pending);
            }
            Self::Not(inner) => {
                inner.eval_rows(
                    batch,
                    layout,
                    identity,
                    rows,
                    out,
                    pending_buffers,
                    partial_buffers,
                    depth + 1,
                )?;
                negate_rows(rows, out);
            }
            _ => {
                debug_assert!(self.is_leaf());
                self.eval_leaf(batch, layout, identity, rows, |row, value| {
                    out[row] = value;
                })?;
            }
        }
        Ok(())
    }
}

fn compile(expr: &Expr, context: &RowContext<'_>) -> Predicate {
    match expr {
        Expr::Parenthesized(inner) => compile(inner, context),
        Expr::Binary {
            left,
            op: BinaryOp::And,
            right,
        } => Predicate::And(vec![compile(left, context), compile(right, context)]),
        Expr::Binary {
            left,
            op: BinaryOp::Or,
            right,
        } => Predicate::Or(vec![compile(left, context), compile(right, context)]),
        Expr::Unary {
            op: UnaryOp::Not,
            expr,
        } => Predicate::Not(Box::new(compile(expr, context))),
        Expr::Binary { left, op, right } if is_comparison_op(*op) => {
            compile_compare(left, *op, right, context)
                .unwrap_or_else(|| Predicate::General(expr.clone()))
        }
        Expr::Binary {
            left,
            op: BinaryOp::Is | BinaryOp::IsNot,
            right,
        } => {
            let not = matches!(
                expr,
                Expr::Binary {
                    op: BinaryOp::IsNot,
                    ..
                }
            );
            compile_is(left, right, not, context)
                .unwrap_or_else(|| Predicate::General(expr.clone()))
        }
        Expr::Between {
            expr: value,
            low,
            high,
            not,
        } => compile_between(value, low, high, *not, context)
            .unwrap_or_else(|| Predicate::General(expr.clone())),
        Expr::InList {
            expr: value,
            list,
            not,
        } => compile_in(value, list, *not, context)
            .unwrap_or_else(|| Predicate::General(expr.clone())),
        Expr::Like {
            expr: value,
            pattern,
            escape,
        } => compile_like(value, pattern, escape.as_deref(), context)
            .unwrap_or_else(|| Predicate::General(expr.clone())),
        Expr::Literal(_) => match eval::eval(expr, context) {
            Ok(value) => Predicate::Constant(Truth::from_value(&value)),
            Err(_) => Predicate::General(expr.clone()),
        },
        _ => Predicate::General(expr.clone()),
    }
}

fn compile_compare(
    left: &Expr,
    op: BinaryOp,
    right: &Expr,
    context: &RowContext<'_>,
) -> Option<Predicate> {
    let (column, constant_expr, reversed) = match (column_index(left, context), is_constant(right))
    {
        (Some(column), true) => (column, right, false),
        _ => match (column_index(right, context), is_constant(left)) {
            (Some(column), true) => (column, left, true),
            _ => return None,
        },
    };
    let constant = eval::eval(constant_expr, context).ok()?;
    let (left_affinity, right_affinity) = eval::comparison_affinities(left, right, context);
    let affinity = if reversed {
        left_affinity
    } else {
        right_affinity
    };
    let constant = eval::apply_optional_affinity(constant, affinity);
    let collation = eval::comparison_collation(left, right, context);
    let column_affinity = if reversed {
        right_affinity
    } else {
        left_affinity
    };
    Some(Predicate::Compare {
        column,
        constant,
        op,
        reversed,
        collation,
        column_affinity,
        integer_literal: is_integer_literal(constant_expr),
    })
}

fn compile_is(left: &Expr, right: &Expr, not: bool, context: &RowContext<'_>) -> Option<Predicate> {
    if let (Some(column), Expr::Literal(crate::sql::ast::Literal::Null)) =
        (column_index(left, context), right)
    {
        return Some(Predicate::IsNull { column, not });
    }
    if let (Expr::Literal(crate::sql::ast::Literal::Null), Some(column)) =
        (left, column_index(right, context))
    {
        return Some(Predicate::IsNull { column, not });
    }
    let (column, constant_expr, column_on_right) =
        match (column_index(left, context), is_constant(right)) {
            (Some(column), true) => (column, right, false),
            _ => match (column_index(right, context), is_constant(left)) {
                (Some(column), true) => (column, left, true),
                _ => return None,
            },
        };
    let constant = eval::eval(constant_expr, context).ok()?;
    let (left_affinity, right_affinity) = eval::comparison_affinities(left, right, context);
    let affinity = if column_on_right {
        left_affinity
    } else {
        right_affinity
    };
    Some(Predicate::Is {
        column,
        constant: eval::apply_optional_affinity(constant, affinity),
        not,
        collation: eval::comparison_collation(left, right, context),
    })
}

fn compile_between(
    value: &Expr,
    low: &Expr,
    high: &Expr,
    not: bool,
    context: &RowContext<'_>,
) -> Option<Predicate> {
    let column = column_index(value, context)?;
    if !is_constant(low) || !is_constant(high) {
        return None;
    }
    let low_value = eval::eval(low, context).ok()?;
    let high_value = eval::eval(high, context).ok()?;
    let (_, low_affinity) = eval::comparison_affinities(value, low, context);
    let (_, high_affinity) = eval::comparison_affinities(value, high, context);
    Some(Predicate::Between {
        column,
        low: eval::apply_optional_affinity(low_value, low_affinity),
        high: eval::apply_optional_affinity(high_value, high_affinity),
        low_collation: eval::comparison_collation(value, low, context),
        high_collation: eval::comparison_collation(value, high, context),
        not,
        integer_bounds: is_integer_literal(low) && is_integer_literal(high),
    })
}

fn compile_in(
    value: &Expr,
    list: &[Expr],
    not: bool,
    context: &RowContext<'_>,
) -> Option<Predicate> {
    let column = column_index(value, context)?;
    if !list.iter().all(is_constant) {
        return None;
    }
    let affinity = eval::expression_affinity(value, context);
    let values = list
        .iter()
        .map(|item| {
            let item = eval::eval(item, context).ok()?;
            Some(eval::apply_optional_affinity(item, affinity))
        })
        .collect::<Option<Vec<_>>>()?;
    Some(Predicate::InList {
        column,
        values,
        not,
        collation: eval::lhs_collation(value, context),
    })
}

fn compile_like(
    value: &Expr,
    pattern: &Expr,
    escape: Option<&Expr>,
    context: &RowContext<'_>,
) -> Option<Predicate> {
    let column = column_index(value, context)?;
    if !is_constant(pattern) || escape.is_some_and(|escape| !is_constant(escape)) {
        return None;
    }
    let pattern_value = eval::eval(pattern, context).ok()?;
    let escape_value = escape
        .map(|escape| eval::eval(escape, context))
        .transpose()
        .ok()?;
    let matcher = compile_like_matcher(&pattern_value, escape_value.as_ref());
    Some(Predicate::Like {
        column,
        pattern: pattern_value,
        escape: escape_value,
        matcher,
    })
}

/// Compiles a constant LIKE pattern into its cheapest exact matcher.
fn compile_like_matcher(pattern: &Value, escape: Option<&Value>) -> LikeMatcher {
    // Mirror `eval::like`'s escape handling: a NULL escape makes every row
    // NULL, a non-single-character escape is an error, and an ASCII pattern
    // ignores a non-ASCII escape character.
    let escape_char = match escape {
        None => None,
        Some(escape) if escape.is_null() => return LikeMatcher::NullEscape,
        Some(escape) => {
            let text = constant_cli_text(escape);
            let mut chars = text.chars();
            match (chars.next(), chars.next()) {
                (Some(character), None) => Some(character),
                _ => return LikeMatcher::General(pattern.clone(), Some(escape.clone())),
            }
        }
    };
    if pattern.is_null() {
        return LikeMatcher::NullPattern;
    }
    let pattern_text = constant_cli_text(pattern);
    if crate::exec::executor::check_like_pattern(&pattern_text).is_err() {
        return LikeMatcher::General(pattern.clone(), escape.cloned());
    }
    let effective_escape =
        escape_char.and_then(|character| character.is_ascii().then_some(character as u8));
    if !pattern_text.is_ascii() || effective_escape.is_some() {
        return LikeMatcher::General(pattern.clone(), escape.cloned());
    }
    let bytes = pattern_text.as_bytes();
    if !bytes.contains(&b'%') && !bytes.contains(&b'_') {
        return LikeMatcher::Exact(pattern_text);
    }
    if let Some(first) = bytes.iter().position(|&byte| byte == b'%' || byte == b'_')
        && bytes[first] == b'%'
        && bytes[first..].iter().all(|&byte| byte == b'%')
    {
        return LikeMatcher::Prefix(pattern_text[..first].to_owned());
    }
    LikeMatcher::General(pattern.clone(), escape.cloned())
}

/// The text a constant value contributes to a LIKE, truncated at the first
/// NUL like SQLite's C-string view.
fn constant_cli_text(value: &Value) -> String {
    if let Value::Text(text) = value { eval::c_text(text).to_owned() } else {
        let text = value.to_cli_string();
        let end = text.find('\0').unwrap_or(text.len());
        text[..end].to_owned()
    }
}

/// Evaluates the general (non-integer-shortcut) `BETWEEN` comparison.
fn between_slow(
    value: &Value,
    low: &Value,
    high: &Value,
    low_collation: Collation,
    high_collation: Collation,
    encoding: TextEncoding,
) -> Truth {
    let at_least_low = compare_truth(value, low, BinaryOp::GtEq, low_collation, encoding);
    let at_most_high = compare_truth(value, high, BinaryOp::LtEq, high_collation, encoding);
    and_truth(at_least_low, at_most_high)
}

/// Flips the truth value of every row in `rows` within `out`.
fn negate_rows(rows: Rows<'_>, out: &mut [Truth]) {
    match rows {
        Rows::All(len) => {
            for slot in &mut out[..len] {
                *slot = slot.not();
            }
        }
        Rows::Some(indices) => {
            for &row in indices {
                out[row] = out[row].not();
            }
        }
    }
}

/// Evaluates the remaining disjuncts of an OR on the still-undecided rows,
/// folding each result into `out`.
#[allow(clippy::too_many_arguments)]
fn eval_or_rest(
    parts: &[Predicate],
    batch: &Batch,
    layout: &ColumnLayout,
    identity: bool,
    pending: &mut Vec<usize>,
    out: &mut [Truth],
    scratch: &mut RestScratch<'_>,
) -> Result<()> {
    let depth = scratch.depth;
    let pending_buffers = &mut *scratch.pending_buffers;
    let partial_buffers = &mut *scratch.partial_buffers;
    let mut partial = take_buffer(partial_buffers, depth);
    if partial.len() < batch.len() {
        partial.resize(batch.len(), Truth::Null);
    }
    for part in parts {
        // Each later disjunct runs only on rows still undecided.
        part.eval_rows(
            batch,
            layout,
            identity,
            Rows::Some(pending),
            &mut partial,
            pending_buffers,
            partial_buffers,
            depth + 1,
        )?;
        pending.retain(|&row| {
            let combined = or_truth(out[row], partial[row]);
            out[row] = combined;
            combined != Truth::True
        });
        if pending.is_empty() {
            break;
        }
    }
    put_buffer(partial_buffers, depth, partial);
    Ok(())
}

/// Evaluates the remaining conjuncts of an `AND` over rows whose current
/// result is not `FALSE`, updating `out` in place and compacting `pending`.
fn eval_and_rest(
    parts: &[Predicate],
    batch: &Batch,
    layout: &ColumnLayout,
    identity: bool,
    pending: &mut Vec<usize>,
    out: &mut [Truth],
    scratch: &mut RestScratch<'_>,
) -> Result<()> {
    let depth = scratch.depth;
    let pending_buffers = &mut *scratch.pending_buffers;
    let partial_buffers = &mut *scratch.partial_buffers;
    let mut partial = take_buffer(partial_buffers, depth);
    if partial.len() < batch.len() {
        partial.resize(batch.len(), Truth::Null);
    }
    for part in parts {
        // Each later conjunct runs only on rows still undecided.
        part.eval_rows(
            batch,
            layout,
            identity,
            Rows::Some(pending),
            &mut partial,
            pending_buffers,
            partial_buffers,
            depth + 1,
        )?;
        let mut write = 0;
        for read in 0..pending.len() {
            let row = pending[read];
            let combined = and_truth(out[row], partial[row]);
            out[row] = combined;
            if combined != Truth::False {
                pending[write] = row;
                write += 1;
            }
        }
        pending.truncate(write);
        if pending.is_empty() {
            break;
        }
    }
    put_buffer(partial_buffers, depth, partial);
    Ok(())
}

/// Whether applying `affinity` changes a value instead of returning it
/// unchanged.
#[inline]
fn converts_value(affinity: Affinity, value: &Value) -> bool {
    match value {
        Value::Null | Value::Blob(_) => false,
        Value::Text(_) => matches!(
            affinity,
            Affinity::Numeric | Affinity::Integer | Affinity::Real
        ),
        Value::Integer(_) => matches!(affinity, Affinity::Text | Affinity::Real),
        Value::Real(_) => matches!(
            affinity,
            Affinity::Text | Affinity::Numeric | Affinity::Integer
        ),
    }
}

/// Compares two values with the same result as [`Value::compare_with`],
/// shortcutting the common integer case and NULL.
#[inline]
fn compare_values(
    left: &Value,
    right: &Value,
    collation: Collation,
    encoding: TextEncoding,
) -> Option<Ordering> {
    match (left, right) {
        (Value::Null, _) | (_, Value::Null) => None,
        (Value::Integer(left), Value::Integer(right)) => Some(left.cmp(right)),
        (Value::Real(left), Value::Real(right)) => {
            if left.is_nan() || right.is_nan() {
                None
            } else {
                Some(left.partial_cmp(right).unwrap_or(Ordering::Equal))
            }
        }
        _ => left.compare_with_encoding(right, collation, encoding),
    }
}

/// Matches a non-NULL TEXT value against a precompiled ASCII literal or
/// prefix, deferring non-TEXT values to the general evaluator so their
/// string conversion stays exact.
#[inline]
fn like_match_fast(
    value: &Value,
    literal: &str,
    prefix: bool,
    pattern: &Value,
    escape: Option<&Value>,
) -> Result<Truth> {
    match value {
        Value::Null => Ok(Truth::Null),
        Value::Text(text) => {
            let bytes = text.as_bytes();
            let expected = literal.as_bytes();
            let matched = if prefix {
                // A NUL before the prefix end makes the byte comparison fail
                // naturally because the literal itself has no NUL.
                bytes.len() >= expected.len()
                    && ascii_eq_ignore_case(&bytes[..expected.len()], expected)
            } else if bytes.len() < expected.len()
                || !ascii_eq_ignore_case(&bytes[..expected.len()], expected)
            {
                false
            } else {
                // The first NUL must land exactly after the literal.
                bytes.len() == expected.len() || bytes[expected.len()] == 0
            };
            Ok(Truth::from_bool(matched))
        }
        _ => {
            let result = eval::like(value, pattern, escape)?;
            Ok(Truth::from_value(&result))
        }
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

/// Whether an expression can be evaluated once, with no row values.
fn is_constant(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(_) | Expr::TriggerValue { .. } | Expr::Parameter(_) => true,
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => is_constant(expr),
        Expr::Binary { left, right, .. } => is_constant(left) && is_constant(right),
        Expr::Between {
            expr, low, high, ..
        } => is_constant(expr) && is_constant(low) && is_constant(high),
        Expr::InList { expr, list, .. } => is_constant(expr) && list.iter().all(is_constant),
        Expr::Function { args, .. } => args.iter().all(is_constant),
        Expr::Like {
            expr,
            pattern,
            escape,
        } => is_constant(expr) && is_constant(pattern) && escape.as_deref().is_none_or(is_constant),
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            base.as_deref().is_none_or(is_constant)
                && whens
                    .iter()
                    .all(|(when, then)| is_constant(when) && is_constant(then))
                && else_expr.as_deref().is_none_or(is_constant)
        }
        Expr::Filter { function, filter } => is_constant(function) && is_constant(filter),
        Expr::Column { .. }
        | Expr::InTable { .. }
        | Expr::Row(_)
        | Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::InSubquery { .. }
        | Expr::Raise { .. }
        | Expr::Window { .. } => false,
    }
}

/// The column index of a direct column reference.
fn column_index(expr: &Expr, context: &RowContext<'_>) -> Option<usize> {
    let Expr::Column { table, name } = expr else {
        return None;
    };
    let source = match table {
        Some(qualifier) => context
            .tables
            .iter()
            .find(|source| source.name.eq_ignore_ascii_case(qualifier))?,
        None => context.tables.first()?,
    };
    source
        .columns
        .iter()
        .position(|column| column.eq_ignore_ascii_case(name))
}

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

fn compare_truth(
    left: &Value,
    right: &Value,
    op: BinaryOp,
    collation: Collation,
    encoding: TextEncoding,
) -> Truth {
    match compare_values(left, right, collation, encoding) {
        None => Truth::Null,
        Some(ordering) => Truth::from_bool(compare_op(op, ordering)),
    }
}

fn and_truth(left: Truth, right: Truth) -> Truth {
    match (left, right) {
        (Truth::False, _) | (_, Truth::False) => Truth::False,
        (Truth::Null, _) | (_, Truth::Null) => Truth::Null,
        (Truth::True, Truth::True) => Truth::True,
    }
}

fn or_truth(left: Truth, right: Truth) -> Truth {
    match (left, right) {
        (Truth::True, _) | (_, Truth::True) => Truth::True,
        (Truth::Null, _) | (_, Truth::Null) => Truth::Null,
        (Truth::False, Truth::False) => Truth::False,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        exec::vector::batch_row_values,
        sql::{ast::Statement, parser},
        storage::{
            pager::TextEncoding,
            record::{Affinity, encode},
        },
    };

    fn layout() -> ColumnLayout {
        ColumnLayout {
            table: "t".to_owned(),
            columns: vec!["a".into(), "b".into(), "c".into()],
            collations: vec![Collation::Binary, Collation::NoCase, Collation::Binary],
            affinities: vec![Affinity::Integer, Affinity::Text, Affinity::Real],
            has_rowid: true,
        }
    }

    fn batch() -> Batch {
        Batch::from_rows(&[
            vec![
                Value::Integer(1),
                Value::Text("abc".into()),
                Value::Real(1.5),
            ],
            vec![
                Value::Integer(2),
                Value::Text("ABC".into()),
                Value::Real(2.0),
            ],
            vec![Value::Null, Value::Text("xyz".into()), Value::Null],
            vec![Value::Integer(10), Value::Null, Value::Integer(3)],
            vec![
                Value::Integer(3),
                Value::Text("a_c".into()),
                Value::Real(-1.0),
            ],
        ])
    }

    fn parse_filter(sql: &str) -> Expr {
        let statement = parser::parse_statement(&format!("SELECT * FROM t WHERE {sql}")).unwrap();
        let Statement::Select(select) = statement else {
            panic!("expected a select");
        };
        select.filter.unwrap()
    }

    fn eval_truth(expr: &Expr, batch: &Batch, layout: &ColumnLayout, row: usize) -> Truth {
        let values = batch_row_values(batch, row);
        let table = layout.table_row(&values);
        let context = RowContext::new(std::slice::from_ref(&table));
        Truth::from_value(&eval::eval(expr, &context).unwrap())
    }

    fn prefilter_for(sql: &str, layout: &ColumnLayout) -> Option<RecordPrefilter> {
        Filter::compile(&parse_filter(sql), layout).prefilter(layout)
    }

    #[test]
    fn safe_conjunctions_produce_prefilters() {
        let layout = layout();

        let conjunction = prefilter_for("a > 1 AND b LIKE 'a%' AND b LIKE 'ABC'", &layout).unwrap();
        assert_eq!(conjunction.term_count(), 3);
        assert_eq!(conjunction.columns().collect::<Vec<_>>(), vec![0, 1]);
        assert!(conjunction.has_column(0));
        assert!(conjunction.has_column(1));
        assert!(!conjunction.has_column(2));

        let exact = prefilter_for("b LIKE 'abc'", &layout).unwrap();
        assert_eq!(exact.term_count(), 1);
        assert!(exact.has_column(1));

        let integer_terms = prefilter_for("1 < a AND a BETWEEN 2 AND 5", &layout).unwrap();
        assert_eq!(integer_terms.term_count(), 2);
        assert!(integer_terms.has_column(0));

        let not_between = prefilter_for("a NOT BETWEEN 2 AND 5", &layout).unwrap();
        assert_eq!(not_between.term_count(), 1);

        // Signed integer literals are still integer literals.
        assert!(prefilter_for("a = -1", &layout).is_some());
        assert!(prefilter_for("a BETWEEN -2 AND 2", &layout).is_some());

        // A constant TRUE conjunct contributes no term.
        let trivial = prefilter_for("a = 2 AND TRUE", &layout).unwrap();
        assert_eq!(trivial.term_count(), 1);
        assert!(trivial.has_column(0));
        assert!(prefilter_for("TRUE", &layout).unwrap().is_empty());
    }

    #[test]
    fn unsafe_predicates_disable_prefilter() {
        let layout = layout();
        let unsupported = [
            "a = 1 OR b = 'abc'",
            "NOT (a = 1)",
            "a IN (1, 2)",
            "a IS NULL",
            "a IS 1",
            "a = 1 AND b IS NOT NULL",
            "a = 1 AND (b = 'abc' OR c > 1)",
            "a = 1 AND b LIKE 'a_c'",
            "a = 1 AND b LIKE '%a'",
            "a = 1 AND b LIKE 'a%c'",
            "a = 1 AND b LIKE 'abc' ESCAPE '!'",
            "a = 1 AND b LIKE 'é'",
            "a = NULL",
            "a = 1.5",
            "a = 2.0",
            "a BETWEEN 1.0 AND 3.0",
            "a = 1 AND a = 2.0",
            "a = '2'",
            "a = 1 AND a = '2'",
            "a + 1 > 2",
            "abs(a) > 1",
            // Unknown/merged/foreign column, and the rowid pseudo-column.
            "a = 1 AND u.a = 1",
            "rowid = 1",
            "a = 1 AND rowid = 2",
        ];
        for sql in unsupported {
            assert!(
                prefilter_for(sql, &layout).is_none(),
                "expected no prefilter for {sql}"
            );
        }

        // Embedded NUL in the pattern is rejected even when the compiled
        // matcher would truncate at it.
        assert!(prefilter_for("b LIKE 'a\0b'", &layout).is_none());
    }

    #[test]
    fn declared_affinity_guards_prefilter() {
        let layout = layout(); // a: Integer, b: Text, c: Real
        for sql in ["c = 1", "c BETWEEN 1 AND 3", "c LIKE 'a%'"] {
            assert!(
                prefilter_for(sql, &layout).is_none(),
                "REAL affinity must not be prefiltered: {sql}"
            );
        }
        assert!(prefilter_for("a = 1", &layout).is_some());
        assert!(prefilter_for("b LIKE 'a%'", &layout).is_some());
        // TEXT affinity converts the integer constant before comparison.
        assert!(prefilter_for("b = 1", &layout).is_none());
    }

    #[test]
    fn prefilter_has_no_false_negatives_and_agrees_on_safe_subset() {
        let layout = layout();
        let batch = batch();
        let queries = [
            "a > 1",
            "a < 10",
            "a BETWEEN 1 AND 3",
            "a NOT BETWEEN 2 AND 5",
            "b LIKE 'a%'",
            "b LIKE 'abc'",
            "a > 1 AND b LIKE 'a%'",
            "1 < a AND 10 > a",
            "b LIKE 'A%' AND a <= 3",
        ];
        for sql in queries {
            let compiled = Filter::compile(&parse_filter(sql), &layout);
            let prefilter = compiled.prefilter(&layout).unwrap();
            let truth = compiled.evaluate(&batch, &layout).unwrap();
            for (row, &truth_value) in truth.iter().enumerate() {
                let payload = encode(&batch_row_values(&batch, row));
                let kept = prefilter.matches(&payload, TextEncoding::Utf8).unwrap();
                assert!(
                    truth_value != Truth::True || kept,
                    "false negative for {sql} on row {row}"
                );
            }
        }

        // When stored values match the kernel storage classes (integers in
        // `a`, text in `b`), the prefilter agrees with Filter exactly.
        let exact_batch = Batch::from_rows(&[
            vec![Value::Integer(1), Value::Text("abc".into()), Value::Null],
            vec![Value::Integer(2), Value::Text("ABC".into()), Value::Null],
            vec![Value::Integer(10), Value::Text("xyz".into()), Value::Null],
            vec![Value::Integer(3), Value::Text("a_c".into()), Value::Null],
        ]);
        for sql in [
            "a > 1",
            "a BETWEEN 1 AND 3",
            "b LIKE 'a%'",
            "b LIKE 'abc'",
            "a > 1 AND b LIKE 'A%'",
        ] {
            let compiled = Filter::compile(&parse_filter(sql), &layout);
            let prefilter = compiled.prefilter(&layout).unwrap();
            let truth = compiled.evaluate(&exact_batch, &layout).unwrap();
            for (row, &truth_value) in truth.iter().enumerate() {
                let payload = encode(&batch_row_values(&exact_batch, row));
                let kept = prefilter.matches(&payload, TextEncoding::Utf8).unwrap();
                assert_eq!(kept, truth_value == Truth::True, "mismatch for {sql} on row {row}");
            }
        }
    }

    #[test]
    fn kernels_match_eval() {
        let layout = layout();
        let batch = batch();
        let corpus = [
            "a = 1",
            "a > 1",
            "1 < a",
            "a <> 2",
            "a = '2'",
            "b = 2",
            "b = 'abc'",
            "c = 1",
            "c = '1'",
            "a BETWEEN 1 AND 3",
            "a NOT BETWEEN 1 AND 3",
            "b BETWEEN 'a' AND 'b'",
            "a IN (1, 2, NULL)",
            "a NOT IN (1, 2)",
            "b IN ('abc', 'nope')",
            "a IS NULL",
            "a IS NOT NULL",
            "a IS 1",
            "a IS NOT 1",
            "a IS '1'",
            "b IS 'abc'",
            "a IS NULL AND b IS NOT NULL",
            "b LIKE 'a%'",
            "b NOT LIKE 'a%'",
            "b LIKE 'a_c'",
            "a = 1 AND b = 'abc'",
            "a = 1 OR b = 'xyz'",
            "NOT (a = 1)",
            "a = 1 AND (b = 'abc' OR c > 1)",
            "a + 1 > 2",
            "coalesce(a, 0) = 0",
            "a = 1 AND 1 = 1",
        ];
        for sql in corpus {
            let expr = parse_filter(sql);
            let compiled = Filter::compile(&expr, &layout);
            let actual = compiled.evaluate(&batch, &layout).unwrap();
            let expected: Vec<Truth> = (0..batch.len())
                .map(|row| eval_truth(&expr, &batch, &layout, row))
                .collect();
            assert_eq!(actual, expected, "mismatch for {sql}");
        }
    }

    #[test]
    fn where_keeps_only_true() {
        let layout = layout();
        let batch = batch();
        let compiled = Filter::compile(&parse_filter("a > 1"), &layout);
        let filtered = compiled.apply(&batch, &layout).unwrap();
        assert_eq!(
            filtered.rows(),
            vec![
                vec![
                    Value::Integer(2),
                    Value::Text("ABC".into()),
                    Value::Real(2.0)
                ],
                vec![Value::Integer(10), Value::Null, Value::Integer(3)],
                vec![
                    Value::Integer(3),
                    Value::Text("a_c".into()),
                    Value::Real(-1.0)
                ],
            ]
        );
    }

    #[test]
    fn null_rows_are_dropped_by_and() {
        let layout = layout();
        let batch = batch();
        // Row 2 has NULL a: `a = 1` is NULL there and AND keeps it undecided,
        // but the result is still not TRUE, so WHERE drops it.
        let compiled = Filter::compile(&parse_filter("a = 1 AND b IS NOT NULL"), &layout);
        let truth = compiled.evaluate(&batch, &layout).unwrap();
        assert_eq!(truth[0], Truth::True);
        assert_eq!(truth[2], Truth::Null);
        let filtered = compiled.apply(&batch, &layout).unwrap();
        assert_eq!(filtered.len(), 1);
    }

    #[test]
    fn and_short_circuits_decided_rows() {
        let layout = layout();
        let batch = Batch::from_rows(&[
            vec![Value::Integer(2), Value::Null, Value::Null],
            vec![Value::Integer(3), Value::Null, Value::Null],
        ]);
        // `abs(i64::MIN)` overflows and would be an error if it ran, but the
        // first conjunct is already FALSE for every row.
        let expr = parse_filter("a = 1 AND abs(-9223372036854775807 - 1) = 0");
        let compiled = Filter::compile(&expr, &layout);
        assert_eq!(
            compiled.evaluate(&batch, &layout).unwrap(),
            vec![Truth::False, Truth::False]
        );
    }

    #[test]
    fn selection_is_preserved() {
        let layout = layout();
        let batch = batch().filter(&[false, true, true, false, true]);
        let compiled = Filter::compile(&parse_filter("a IS NOT NULL"), &layout);
        let filtered = compiled.apply(&batch, &layout).unwrap();
        assert_eq!(
            filtered.rows(),
            vec![
                vec![
                    Value::Integer(2),
                    Value::Text("ABC".into()),
                    Value::Real(2.0)
                ],
                vec![
                    Value::Integer(3),
                    Value::Text("a_c".into()),
                    Value::Real(-1.0)
                ],
            ]
        );
    }
}
