//! Hash aggregation over batches.

use std::{
    cmp::Ordering,
    collections::HashMap,
    hash::{BuildHasherDefault, Hasher},
};

use crate::{
    error::{Error, Result},
    exec::{
        accumulator::{Accumulator, SumState},
        batch::Batch,
        eval::{self, RowContext},
        executor::{compare_values_with, hash_group_value_with, GroupHashSink},
        values::eval_mod,
        vector::{ColumnLayout, batch_row_values_into},
    },
    sql::ast::{BinaryOp, Expr, Literal},
    storage::{
        pager::TextEncoding,
        record::{Collation, RawField, Value},
    },
};

/// Plan for folding keyless aggregates directly from raw record fields.
#[derive(Debug, Clone, Copy)]
pub(crate) struct KeylessRawPlan {
    /// The single direct column read by the aggregates, if any.
    column: Option<usize>,
    /// Whether any aggregate needs the decoded value rather than only NULL-ness.
    needs_value: bool,
}

impl KeylessRawPlan {
    /// The direct column index read by the aggregates, if any.
    #[must_use]
    pub(crate) fn column(self) -> Option<usize> {
        self.column
    }
}

/// One aggregate call to compute.
#[derive(Debug, Clone, PartialEq)]
pub struct AggregateSpec {
    /// Function name as written.
    pub name: String,
    /// Argument expression (`*` for `count(*)`).
    pub arg: Expr,
    /// Separator expression for `group_concat(value, separator)`.
    pub separator: Option<Expr>,
}

impl AggregateSpec {
    /// Whether another call computes the same aggregate.
    #[must_use]
    pub fn same_as(&self, other: &Self) -> bool {
        self.name.eq_ignore_ascii_case(&other.name)
            && self.arg == other.arg
            && self.separator == other.separator
    }
}

/// Whether an aggregate argument is the `*` of `count(*)`.
#[must_use]
pub fn is_star_argument(expr: &Expr) -> bool {
    matches!(expr, Expr::Column { table: None, name } if name == "*")
}

/// The synthetic output column of GROUP BY expression `index`.
#[must_use]
pub fn group_column_name(index: usize) -> String {
    format!("__group{index}")
}

/// The synthetic output column of aggregate `index`.
#[must_use]
pub fn aggregate_column_name(index: usize) -> String {
    format!("__agg{index}")
}

/// How one GROUP BY key or aggregate argument is evaluated against a batch.
#[derive(Debug, Clone)]
enum ValueExpr {
    /// The `*` of `count(*)`: every row contributes a non-NULL value.
    Star,
    /// A direct column read, by position in the scan layout.
    Column(usize),
    /// `column % constant`, the common bucket expression.
    ModConst(usize, i64),
    /// Any other expression, evaluated through the general evaluator.
    General(Expr),
}

/// Resolves a plain column reference against the (single) scan layout.
fn column_index(table: Option<&str>, name: &str, layout: &ColumnLayout) -> Option<usize> {
    if let Some(qualifier) = table
        && !qualifier.eq_ignore_ascii_case(&layout.table)
    {
        return None;
    }
    layout
        .columns
        .iter()
        .position(|column| column.eq_ignore_ascii_case(name))
}

/// Compiles an argument expression into its fastest exact evaluator.
fn compile_expr(expr: &Expr, layout: &ColumnLayout) -> ValueExpr {
    match expr {
        Expr::Column { table, name } => match column_index(table.as_deref(), name, layout) {
            Some(index) if name != "*" => ValueExpr::Column(index),
            _ => ValueExpr::General(expr.clone()),
        },
        Expr::Binary {
            left,
            op: BinaryOp::Rem,
            right,
        } => {
            if let Expr::Column { table, name } = left.as_ref()
                && let Some(index) = column_index(table.as_deref(), name, layout)
                && name != "*"
                && let Expr::Literal(Literal::Integer(divisor)) = right.as_ref()
            {
                ValueExpr::ModConst(index, *divisor)
            } else {
                ValueExpr::General(expr.clone())
            }
        }
        _ => ValueExpr::General(expr.clone()),
    }
}

/// The fixed hash seed used for grouping keys.
const HASH_SEED: u64 = 0xcbf2_9ce4_8422_2325;
/// FNV-1a prime used for key hashing.
const HASH_PRIME: u64 = 0x0000_0100_0000_01b3;

#[inline]
fn hash_mix(hash: u64, word: u64) -> u64 {
    (hash ^ word).wrapping_mul(HASH_PRIME)
}

#[inline]
fn hash_bytes(mut hash: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        hash = (hash ^ u64::from(byte)).wrapping_mul(HASH_PRIME);
    }
    hash
}

/// Mixes the canonical grouping hash tokens into an FNV-1a state.
struct FnvGroupHash(u64);

impl GroupHashSink for FnvGroupHash {
    #[inline]
    fn tag(&mut self, tag: u8) {
        self.0 = hash_mix(self.0, u64::from(tag));
    }

    #[inline]
    fn word(&mut self, word: u64) {
        self.0 = hash_mix(self.0, word);
    }

    #[inline]
    fn text(&mut self, text: &str) {
        self.0 = hash_bytes(self.0, text.as_bytes());
    }

    #[inline]
    fn blob(&mut self, blob: &[u8]) {
        self.0 = hash_bytes(self.0, blob);
    }
}

/// Hashes one value so that values equal under `collation` share a hash.
///
/// This mirrors the equality rules of SQLite's value comparison: NULL and NaN
/// compare equal, integers and reals hash through the same double, and text
/// under a non-BINARY collation shares one bucket because the exact collation
/// decides equality.
#[inline]
fn hash_value(hash: u64, value: &Value, collation: Collation) -> u64 {
    let mut sink = FnvGroupHash(hash);
    hash_group_value_with(value, collation, &mut sink);
    sink.0
}

/// A hasher for group hashes that have already been mixed.
#[derive(Default)]
struct KeyHasher(u64);

impl Hasher for KeyHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        self.0 = hash_bytes(self.0, bytes);
    }

    #[inline]
    fn write_u64(&mut self, value: u64) {
        self.0 = value;
    }
}

type Buckets = HashMap<u64, usize, BuildHasherDefault<KeyHasher>>;

/// Whether two key parts compare equal under `collation`.
///
/// Integers and BINARY UTF-8 text are by far the common group keys, so they
/// skip the generic storage-class comparison.
#[inline]
fn key_part_equal(
    left: &Value,
    right: &Value,
    collation: Collation,
    encoding: TextEncoding,
) -> bool {
    match (left, right) {
        (Value::Integer(left), Value::Integer(right)) => left == right,
        (Value::Text(left), Value::Text(right))
            if collation == Collation::Binary && encoding == TextEncoding::Utf8 =>
        {
            left == right
        }
        _ => left.sort_cmp_with_encoding(right, collation, encoding) == Ordering::Equal,
    }
}

/// Whether two multi-column group keys compare equal.
#[inline]
fn keys_equal(
    left: &[Value],
    right: &[Value],
    collations: &[Collation],
    encoding: TextEncoding,
) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .enumerate()
        .all(|(index, (left, right))| {
            let collation = collations.get(index).copied().unwrap_or_default();
            key_part_equal(left, right, collation, encoding)
        })
}

/// Borrowed view of one physical batch column.
///
/// Hoists column and selection lookup out of the per-row loop; identity
/// selections read the column directly.
struct ColumnReader<'a> {
    column: &'a [Value],
    selection: &'a [u32],
    identity: bool,
}

impl<'a> ColumnReader<'a> {
    fn new(batch: &'a Batch, column: usize, selection: &'a [u32], identity: bool) -> Self {
        Self {
            column: batch.physical_column(column).unwrap_or(&[]),
            selection,
            identity,
        }
    }

    #[inline]
    fn get(&self, logical: usize) -> &Value {
        if self.identity {
            self.column.get(logical).unwrap_or(&NULL_VALUE)
        } else {
            let Some(&physical) = self.selection.get(logical) else {
                return &NULL_VALUE;
            };
            self.column.get(physical as usize).unwrap_or(&NULL_VALUE)
        }
    }
}

/// Orders two non-NULL values for min/max, special-casing the common types.
#[inline]
fn compare_extreme(
    left: &Value,
    right: &Value,
    collation: Collation,
    encoding: TextEncoding,
) -> Ordering {
    match (left, right) {
        (Value::Integer(left), Value::Integer(right)) => left.cmp(right),
        (Value::Text(left), Value::Text(right))
            if collation == Collation::Binary && encoding == TextEncoding::Utf8 =>
        {
            left.as_bytes().cmp(right.as_bytes())
        }
        _ => left.sort_cmp_with_encoding(right, collation, encoding),
    }
}

/// Folds one min/max accumulator over a batch, cloning the winning value once.
fn fold_extreme(
    best: &mut Option<Value>,
    collation: Collation,
    direction: Ordering,
    reader: &ColumnReader<'_>,
    rows: usize,
    encoding: TextEncoding,
) {
    let mut pending: Option<&Value> = None;
    for logical in 0..rows {
        let value = reader.get(logical);
        if value.is_null() {
            continue;
        }
        let better = match pending {
            Some(current) => compare_extreme(value, current, collation, encoding) == direction,
            None => best.as_ref().is_none_or(|current| {
                compare_extreme(value, current, collation, encoding) == direction
            }),
        };
        if better {
            pending = Some(value);
        }
    }
    if let Some(value) = pending {
        *best = Some(value.clone());
    }
}

/// Folds one `sum`-like state over a batch column.
#[inline]
fn fold_sum_rows(state: &mut SumState, reader: &ColumnReader<'_>, rows: usize) {
    if reader.identity {
        state.fold_values(&reader.column[..rows.min(reader.column.len())]);
    } else {
        for &physical in reader.selection.iter().take(rows) {
            let value = reader
                .column
                .get(physical as usize)
                .unwrap_or(&NULL_VALUE);
            state.step_fast(value);
        }
    }
}

/// Counts non-NULL values of a batch column.
#[inline]
fn fold_count_rows(count: &mut i64, reader: &ColumnReader<'_>, rows: usize) {
    if reader.identity {
        for value in reader.column.iter().take(rows) {
            if !value.is_null() {
                *count += 1;
            }
        }
    } else {
        for &physical in reader.selection.iter().take(rows) {
            if reader
                .column
                .get(physical as usize)
                .is_some_and(|value| !value.is_null())
            {
                *count += 1;
            }
        }
    }
}

/// Folds one direct-column aggregate over an ungrouped batch.
fn fold_column_rows(
    column: &mut AccumulatorColumn,
    reader: &ColumnReader<'_>,
    rows: usize,
    encoding: TextEncoding,
) {
    match column {
        AccumulatorColumn::Count(counts) => {
            fold_count_rows(&mut counts[0], reader, rows);
        }
        AccumulatorColumn::Sum(states)
        | AccumulatorColumn::Avg(states)
        | AccumulatorColumn::Total(states) => {
            fold_sum_rows(&mut states[0], reader, rows);
        }
        AccumulatorColumn::Min { best, collation } => {
            fold_extreme(&mut best[0], *collation, Ordering::Less, reader, rows, encoding);
        }
        AccumulatorColumn::Max { best, collation } => {
            fold_extreme(
                &mut best[0],
                *collation,
                Ordering::Greater,
                reader,
                rows,
                encoding,
            );
        }
        AccumulatorColumn::General(states) => {
            let accumulator = &mut states[0];
            if reader.identity {
                for value in reader.column.iter().take(rows) {
                    accumulator.step(value);
                }
            } else {
                for &physical in reader.selection.iter().take(rows) {
                    let value = reader
                        .column
                        .get(physical as usize)
                        .unwrap_or(&NULL_VALUE);
                    accumulator.step(value);
                }
            }
        }
    }
}

/// Counts non-NULL values of a batch column per group.
#[inline]
fn fold_count_groups(counts: &mut [i64], reader: &ColumnReader<'_>, group_indices: &[usize]) {
    if reader.identity && reader.column.len() >= group_indices.len() {
        for (&group, value) in group_indices.iter().zip(reader.column.iter()) {
            if !value.is_null() {
                counts[group] += 1;
            }
        }
    } else if reader.identity {
        for (logical, &group) in group_indices.iter().enumerate() {
            if reader
                .column
                .get(logical)
                .is_some_and(|value| !value.is_null())
            {
                counts[group] += 1;
            }
        }
    } else {
        for (&group, &physical) in group_indices.iter().zip(reader.selection.iter()) {
            if reader
                .column
                .get(physical as usize)
                .is_some_and(|value| !value.is_null())
            {
                counts[group] += 1;
            }
        }
    }
}

/// Folds a `sum`-like batch column into per-group states.
#[inline]
fn fold_sum_groups(states: &mut [SumState], reader: &ColumnReader<'_>, group_indices: &[usize]) {
    if reader.identity && reader.column.len() >= group_indices.len() {
        for (&group, value) in group_indices.iter().zip(reader.column.iter()) {
            states[group].step_fast(value);
        }
    } else if reader.identity {
        for (logical, &group) in group_indices.iter().enumerate() {
            let value = reader.column.get(logical).unwrap_or(&NULL_VALUE);
            states[group].step_fast(value);
        }
    } else {
        for (&group, &physical) in group_indices.iter().zip(reader.selection.iter()) {
            let value = reader
                .column
                .get(physical as usize)
                .unwrap_or(&NULL_VALUE);
            states[group].step_fast(value);
        }
    }
}

/// Folds a `group_concat`-style batch column into per-group accumulators.
fn fold_general_groups(
    states: &mut [Accumulator],
    reader: &ColumnReader<'_>,
    group_indices: &[usize],
) {
    if reader.identity && reader.column.len() >= group_indices.len() {
        for (&group, value) in group_indices.iter().zip(reader.column.iter()) {
            states[group].step(value);
        }
    } else if reader.identity {
        for (logical, &group) in group_indices.iter().enumerate() {
            let value = reader.column.get(logical).unwrap_or(&NULL_VALUE);
            states[group].step(value);
        }
    } else {
        for (&group, &physical) in group_indices.iter().zip(reader.selection.iter()) {
            let value = reader
                .column
                .get(physical as usize)
                .unwrap_or(&NULL_VALUE);
            states[group].step(value);
        }
    }
}

/// Steps one min/max best value and reports whether the encoding-aware
/// comparison saw an improvement.
#[inline]
fn step_extreme_value(
    best: &mut Option<Value>,
    collation: Collation,
    direction: Ordering,
    value: &Value,
    encoding: TextEncoding,
) -> bool {
    let improved = !value.is_null()
        && best.as_ref().is_none_or(|current| {
            compare_extreme(value, current, collation, encoding) == direction
        });
    if improved {
        *best = Some(value.clone());
    }
    improved
}

/// Folds a min/max batch column into per-group best values.
///
/// When there are not many more rows than groups, the winning value of each
/// group is chosen first and cloned once per batch.
#[allow(clippy::too_many_arguments)]
fn fold_extreme_groups(
    best: &mut [Option<Value>],
    collation: Collation,
    direction: Ordering,
    reader: &ColumnReader<'_>,
    group_indices: &[usize],
    encoding: TextEncoding,
    is_extremum: bool,
    pending_best: &mut Vec<Option<usize>>,
    touched_groups: &mut Vec<usize>,
    representative_updates: &mut Vec<(usize, usize)>,
) {
    if best.len() <= group_indices.len().saturating_mul(4) {
        pending_best.resize(best.len(), None);
        touched_groups.clear();
        if reader.identity && reader.column.len() >= group_indices.len() {
            let column = reader.column;
            for (logical, &group) in group_indices.iter().enumerate() {
                let value = &column[logical];
                if value.is_null() {
                    continue;
                }
                let better = match pending_best[group] {
                    Some(index) => {
                        compare_extreme(value, &column[index], collation, encoding) == direction
                    }
                    None => best[group].as_ref().is_none_or(|current| {
                        compare_extreme(value, current, collation, encoding) == direction
                    }),
                };
                if better {
                    if pending_best[group].is_none() {
                        touched_groups.push(group);
                    }
                    pending_best[group] = Some(logical);
                }
            }
        } else {
            for (logical, &group) in group_indices.iter().enumerate() {
                let value = reader.get(logical);
                if value.is_null() {
                    continue;
                }
                let better = match pending_best[group] {
                    Some(index) => {
                        compare_extreme(value, reader.get(index), collation, encoding) == direction
                    }
                    None => best[group].as_ref().is_none_or(|current| {
                        compare_extreme(value, current, collation, encoding) == direction
                    }),
                };
                if better {
                    if pending_best[group].is_none() {
                        touched_groups.push(group);
                    }
                    pending_best[group] = Some(logical);
                }
            }
        }
        for &group in touched_groups.iter() {
            let Some(logical) = pending_best[group].take() else {
                continue;
            };
            best[group] = Some(reader.get(logical).clone());
            if is_extremum {
                representative_updates.push((group, logical));
            }
        }
        return;
    }
    if reader.identity && reader.column.len() >= group_indices.len() {
        let column = reader.column;
        for (logical, &group) in group_indices.iter().enumerate() {
            let improved = step_extreme_value(
                &mut best[group],
                collation,
                direction,
                &column[logical],
                encoding,
            );
            if improved && is_extremum {
                representative_updates.push((group, logical));
            }
        }
    } else {
        for (logical, &group) in group_indices.iter().enumerate() {
            let value = reader.get(logical);
            let improved = step_extreme_value(
                &mut best[group],
                collation,
                direction,
                value,
                encoding,
            );
            if improved && is_extremum {
                representative_updates.push((group, logical));
            }
        }
    }
}

/// Null value borrowed when a batch cell is missing.
static NULL_VALUE: Value = Value::Null;

/// Reads one logical cell without cloning it.
#[inline]
fn cell(batch: &Batch, column: usize, logical: usize) -> &Value {
    batch.value(column, logical).unwrap_or(&NULL_VALUE)
}

/// Evaluates one compiled expression through the general evaluator.
fn eval_op(
    op: &ValueExpr,
    batch: &Batch,
    logical: usize,
    context: &RowContext<'_>,
) -> Result<Value> {
    Ok(match op {
        ValueExpr::Star => Value::Integer(1),
        ValueExpr::Column(column) => cell(batch, *column, logical).clone(),
        ValueExpr::ModConst(column, divisor) => eval_mod(cell(batch, *column, logical), *divisor),
        ValueExpr::General(expr) => eval::eval(expr, context)?,
    })
}

/// One aggregate's accumulator state across all groups, stored column-major
/// with the aggregate's concrete state type so the hot loops avoid a
/// per-row accumulator dispatch.
#[derive(Debug, Clone)]
enum AccumulatorColumn {
    /// `count(...)`: number of non-NULL values per group.
    Count(Vec<i64>),
    /// `sum(...)` state per group.
    Sum(Vec<SumState>),
    /// `avg(...)` state per group.
    Avg(Vec<SumState>),
    /// `total(...)` state per group.
    Total(Vec<SumState>),
    /// `min(...)` best value per group.
    Min {
        best: Vec<Option<Value>>,
        collation: Collation,
    },
    /// `max(...)` best value per group.
    Max {
        best: Vec<Option<Value>>,
        collation: Collation,
    },
    /// Any other aggregate, using the shared accumulator.
    General(Vec<Accumulator>),
}

/// Builds the empty accumulator columns for the aggregate specs.
fn new_accumulator_columns(
    aggregates: &[AggregateSpec],
    collations: &[Collation],
) -> Vec<AccumulatorColumn> {
    aggregates
        .iter()
        .enumerate()
        .map(|(index, spec)| {
            let collation = collations.get(index).copied().unwrap_or_default();
            if spec.name.eq_ignore_ascii_case("count") {
                AccumulatorColumn::Count(Vec::new())
            } else if spec.name.eq_ignore_ascii_case("sum") {
                AccumulatorColumn::Sum(Vec::new())
            } else if spec.name.eq_ignore_ascii_case("avg") {
                AccumulatorColumn::Avg(Vec::new())
            } else if spec.name.eq_ignore_ascii_case("total") {
                AccumulatorColumn::Total(Vec::new())
            } else if spec.name.eq_ignore_ascii_case("min") {
                AccumulatorColumn::Min {
                    best: Vec::new(),
                    collation,
                }
            } else if spec.name.eq_ignore_ascii_case("max") {
                AccumulatorColumn::Max {
                    best: Vec::new(),
                    collation,
                }
            } else {
                AccumulatorColumn::General(Vec::new())
            }
        })
        .collect()
}

impl AccumulatorColumn {
    /// Validates and builds the initial accumulator for a general column.
    ///
    /// Returns `None` for columns with a dedicated in-place state, so simple
    /// aggregates never allocate an initial-state value per group.
    fn prepare_initial(
        &self,
        spec: &AggregateSpec,
        context: Option<&RowContext<'_>>,
    ) -> Result<Option<Accumulator>> {
        let separator = match &spec.separator {
            Some(expr) => {
                let Some(context) = context else {
                    return Err(Error::Message(
                        "aggregate separator requires a row context".to_owned(),
                    ));
                };
                Some(eval::eval(expr, context)?.to_cli_string())
            }
            None => None,
        };
        match self {
            Self::General(_) => Ok(Some(Accumulator::new(&spec.name, separator)?)),
            _ => Ok(None),
        }
    }

    /// Appends one new group's default initial state for a dedicated column.
    fn push_initial(&mut self) {
        match self {
            Self::Count(counts) => counts.push(0),
            Self::Sum(states) | Self::Avg(states) | Self::Total(states) => {
                states.push(SumState::default());
            }
            Self::Min { best, .. } | Self::Max { best, .. } => best.push(None),
            Self::General(_) => {}
        }
    }

    /// Appends one new group's initial accumulator state.
    fn push_general(&mut self, accumulator: Accumulator) {
        let Self::General(states) = self else {
            unreachable!("general accumulator column requires an accumulator");
        };
        states.push(accumulator);
    }

    /// Steps one group's state.
    #[inline]
    fn step(&mut self, group: usize, value: &Value, encoding: TextEncoding) {
        match self {
            Self::Count(counts) => {
                if !value.is_null() {
                    counts[group] += 1;
                }
            }
            Self::Sum(states) | Self::Avg(states) | Self::Total(states) => {
                states[group].step(value);
            }
            Self::Min { best, collation } => {
                if !value.is_null()
                    && best[group].as_ref().is_none_or(|current| {
                        compare_extreme(value, current, *collation, encoding) == Ordering::Less
                    })
                {
                    best[group] = Some(value.clone());
                }
            }
            Self::Max { best, collation } => {
                if !value.is_null()
                    && best[group].as_ref().is_none_or(|current| {
                        compare_extreme(value, current, *collation, encoding) == Ordering::Greater
                    })
                {
                    best[group] = Some(value.clone());
                }
            }
            Self::General(states) => states[group].step(value),
        }
    }

    /// Steps one group's `group_concat`-style state with an explicit
    /// separator. Other accumulators ignore it, matching
    /// [`Accumulator::step_concat`].
    fn step_concat(&mut self, group: usize, value: &Value, separator: &Value) {
        if let Self::General(states) = self {
            states[group].step_concat(value, Some(separator));
        }
    }

    /// Whether stepping `value` would improve a min/max state.
    #[inline]
    fn extremum_improves(&self, group: usize, value: &Value, encoding: TextEncoding) -> bool {
        match self {
            Self::Min { best, collation } => {
                !value.is_null()
                    && best[group].as_ref().is_none_or(|current| {
                        compare_extreme(value, current, *collation, encoding) == Ordering::Less
                    })
            }
            Self::Max { best, collation } => {
                !value.is_null()
                    && best[group].as_ref().is_none_or(|current| {
                        compare_extreme(value, current, *collation, encoding) == Ordering::Greater
                    })
            }
            _ => false,
        }
    }

    /// Steps one group's state and reports whether a min/max extremum was
    /// replaced.
    #[inline]
    fn step_extremum(&mut self, group: usize, value: &Value, encoding: TextEncoding) -> bool {
        let improves = self.extremum_improves(group, value, encoding);
        self.step(group, value, encoding);
        improves
    }

    /// Extracts and finishes one group's state.
    fn take_finish(&mut self, group: usize) -> Result<Value> {
        Ok(match self {
            Self::Count(counts) => Value::Integer(std::mem::replace(&mut counts[group], 0)),
            Self::Sum(states) => std::mem::take(&mut states[group]).finish_sum()?,
            Self::Avg(states) => std::mem::take(&mut states[group]).finish_avg(),
            Self::Total(states) => std::mem::take(&mut states[group]).finish_total(),
            Self::Min { best, .. } | Self::Max { best, .. } => {
                best[group].take().unwrap_or(Value::Null)
            }
            Self::General(states) => {
                std::mem::replace(&mut states[group], Accumulator::Count(0)).finish()?
            }
        })
    }
}

/// Appends a group and its per-aggregate accumulator state.
fn push_group(
    groups: &mut Vec<Group>,
    accumulator_columns: &mut [AccumulatorColumn],
    aggregates: &[AggregateSpec],
    key: GroupKey,
    context: Option<&RowContext<'_>>,
) -> Result<usize> {
    // Prepare and validate general initial states before mutating the group
    // table so an error leaves no partial group behind. Simple aggregates have
    // no initial state to allocate.
    let mut general_initials = Vec::new();
    for (column, spec) in accumulator_columns.iter().zip(aggregates) {
        if let Some(accumulator) = column.prepare_initial(spec, context)? {
            general_initials.push(accumulator);
        }
    }
    let group = groups.len();
    groups.push(Group {
        key,
        next_same_hash: None,
    });
    if general_initials.is_empty() {
        for column in accumulator_columns.iter_mut() {
            column.push_initial();
        }
    } else {
        let mut general_initials = general_initials.into_iter();
        for column in accumulator_columns.iter_mut() {
            if matches!(column, AccumulatorColumn::General(_)) {
                let accumulator = general_initials
                    .next()
                    .expect("general accumulator column requires an accumulator");
                column.push_general(accumulator);
            } else {
                column.push_initial();
            }
        }
    }
    Ok(group)
}

/// Stored group key.
///
/// Single-column groups keep their only value inline so no key vector is
/// allocated per group; multi-column and keyless groups keep a vector.
enum GroupKey {
    Single(Value),
    Multi(Vec<Value>),
}

impl GroupKey {
    /// The key values in GROUP BY order.
    #[inline]
    fn as_slice(&self) -> &[Value] {
        match self {
            Self::Single(value) => std::slice::from_ref(value),
            Self::Multi(values) => values.as_slice(),
        }
    }
}

/// Builds a stored key from evaluated key values.
fn group_key(values: &[Value]) -> GroupKey {
    match values {
        [value] => GroupKey::Single(value.clone()),
        _ => GroupKey::Multi(values.to_vec()),
    }
}

struct Group {
    key: GroupKey,
    /// Next group sharing the same hash bucket, if any.
    next_same_hash: Option<usize>,
}

/// Number of entries in the direct-mapped integer key cache.
const INT_CACHE_LEN: usize = 256;

/// Groups rows by a key and folds aggregate arguments into accumulators.
pub struct HashAggregate {
    key_ops: Vec<ValueExpr>,
    /// Collation of each GROUP BY term, parallel to `key_ops`.
    key_collations: Vec<Collation>,
    /// Text encoding used to compare group keys.
    encoding: TextEncoding,
    aggregates: Vec<AggregateSpec>,
    agg_ops: Vec<ValueExpr>,
    /// Index of the query's last min/max aggregate. SQLite takes bare columns
    /// (and thus each group's key representative) from the row that supplied
    /// this extremum.
    extremum_aggregate: Option<usize>,
    layout: ColumnLayout,
    /// Whether any expression needs a materialized row and evaluation context.
    needs_row_values: bool,
    groups: Vec<Group>,
    /// Accumulator columns indexed by aggregate, then by group.
    accumulators: Vec<AccumulatorColumn>,
    buckets: Buckets,
    /// Reused scratch buffer: group index of each row in the current batch.
    group_indices: Vec<usize>,
    /// Direct-mapped cache of single-column integer group keys.
    int_cache_keys: [i64; INT_CACHE_LEN],
    int_cache_groups: [u32; INT_CACHE_LEN],
    /// Reused scratch buffers for deferred min/max folding.
    pending_best: Vec<Option<usize>>,
    touched_groups: Vec<usize>,
    /// Reused scratch buffer of `(group, logical row)` key representative
    /// updates from the extremum aggregate.
    representative_updates: Vec<(usize, usize)>,
}

impl HashAggregate {
    /// Creates an aggregation.
    #[must_use]
    pub fn new(
        group_by: Vec<Expr>,
        aggregates: Vec<AggregateSpec>,
        layout: ColumnLayout,
        collations: Vec<Collation>,
        encoding: TextEncoding,
    ) -> Self {
        let key_ops: Vec<ValueExpr> = group_by
            .into_iter()
            .map(|expr| compile_expr(&expr, &layout))
            .collect();
        let mut key_collations: Vec<Collation> =
            collations.into_iter().take(key_ops.len()).collect();
        key_collations.resize(key_ops.len(), Collation::default());
        let agg_ops: Vec<ValueExpr> = aggregates
            .iter()
            .map(|spec| {
                if is_star_argument(&spec.arg) {
                    ValueExpr::Star
                } else {
                    compile_expr(&spec.arg, &layout)
                }
            })
            .collect();
        let empty_values = vec![Value::Null; layout.columns.len()];
        let table = layout.table_row(&empty_values);
        let context = RowContext::with_encoding(std::slice::from_ref(&table), encoding);
        let agg_collations: Vec<Collation> = aggregates
            .iter()
            .map(|spec| eval::sort_collation(&spec.arg, &context))
            .collect();
        let extremum_aggregate = aggregates.iter().rposition(|spec| {
            spec.name.eq_ignore_ascii_case("min") || spec.name.eq_ignore_ascii_case("max")
        });
        let needs_row_values = key_ops
            .iter()
            .chain(&agg_ops)
            .any(|op| matches!(op, ValueExpr::General(_)))
            || aggregates.iter().any(|spec| spec.separator.is_some());
        let accumulator_columns = new_accumulator_columns(&aggregates, &agg_collations);
        Self {
            key_ops,
            key_collations,
            encoding,
            aggregates,
            agg_ops,
            extremum_aggregate,
            layout,
            needs_row_values,
            groups: Vec::new(),
            accumulators: accumulator_columns,
            buckets: HashMap::default(),
            group_indices: Vec::new(),
            int_cache_keys: [0; INT_CACHE_LEN],
            int_cache_groups: [u32::MAX; INT_CACHE_LEN],
            pending_best: Vec::new(),
            touched_groups: Vec::new(),
            representative_updates: Vec::new(),
        }
    }

    /// Looks up an integer key in the direct-mapped cache.
    #[inline]
    fn cached_int_group(&self, key: i64) -> Option<usize> {
        let slot = (key as u64 as usize) & (INT_CACHE_LEN - 1);
        let group = self.int_cache_groups[slot];
        if group != u32::MAX && self.int_cache_keys[slot] == key {
            Some(group as usize)
        } else {
            None
        }
    }

    /// Records an integer key in the direct-mapped cache.
    #[inline]
    fn cache_int_group(&mut self, key: i64, group: usize) {
        let slot = (key as u64 as usize) & (INT_CACHE_LEN - 1);
        self.int_cache_keys[slot] = key;
        self.int_cache_groups[slot] = group as u32;
    }

    /// Replaces a group's key representative with the key evaluated on the
    /// row that supplied the extremum. The new key compares equal to the old
    /// one, so hashing and the integer cache stay valid.
    fn update_group_key(
        &mut self,
        group: usize,
        logical: usize,
        key_readers: &[Option<ColumnReader<'_>>],
    ) {
        let key_width = self.key_ops.len();
        if key_width == 1 {
            let value = match &self.key_ops[0] {
                ValueExpr::Column(_) => key_readers[0]
                    .as_ref()
                    .expect("fast path has no general key expressions")
                    .get(logical)
                    .clone(),
                ValueExpr::ModConst(_, divisor) => eval_mod(
                    key_readers[0]
                        .as_ref()
                        .expect("fast path has no general key expressions")
                        .get(logical),
                    *divisor,
                ),
                _ => unreachable!("fast path has no general key expressions"),
            };
            match &mut self.groups[group].key {
                GroupKey::Single(current) => *current = value,
                GroupKey::Multi(values) => {
                    values.clear();
                    values.push(value);
                }
            }
            return;
        }
        let key = match &mut self.groups[group].key {
            GroupKey::Multi(key) => key,
            GroupKey::Single(_) => unreachable!("multi-column key"),
        };
        key.clear();
        for (key_index, op) in self.key_ops.iter().enumerate() {
            let value = match op {
                ValueExpr::Column(_) => key_readers[key_index]
                    .as_ref()
                    .expect("fast path has no general key expressions")
                    .get(logical)
                    .clone(),
                ValueExpr::ModConst(_, divisor) => eval_mod(
                    key_readers[key_index]
                        .as_ref()
                        .expect("fast path has no general key expressions")
                        .get(logical),
                    *divisor,
                ),
                _ => unreachable!("fast path has no general key expressions"),
            };
            key.push(value);
        }
    }

    /// Finds or creates the group for one single-column key value.
    #[inline]
    fn intern_single_value(&mut self, value: &Value) -> Result<usize> {
        match value {
            Value::Integer(integer) => match self.cached_int_group(*integer) {
                Some(group) => Ok(group),
                None => self.intern_single_key(value),
            },
            _ => self.intern_single_key(value),
        }
    }

    /// Finds or creates the group for `raw % divisor`.
    #[inline]
    fn intern_mod_value(&mut self, raw: &Value, divisor: i64) -> Result<usize> {
        match raw {
            Value::Integer(integer) if divisor != 0 => {
                let remainder = integer.wrapping_rem(divisor);
                if let Some(group) = self.cached_int_group(remainder) { Ok(group) } else {
                    let key = Value::Integer(remainder);
                    self.intern_single_key(&key)
                }
            }
            _ => {
                let key = eval_mod(raw, divisor);
                self.intern_single_key(&key)
            }
        }
    }

    /// Finds or creates the group for a single-column key.
    fn intern_single_key(&mut self, key: &Value) -> Result<usize> {
        let integer = match key {
            Value::Integer(integer) => Some(*integer),
            _ => None,
        };
        if let Some(integer) = integer
            && let Some(group) = self.cached_int_group(integer)
        {
            return Ok(group);
        }
        let collation = self.key_collations[0];
        let encoding = self.encoding;
        let hash = hash_value(HASH_SEED, key, collation);
        let mut candidate = self.buckets.get(&hash).copied();
        let mut existing = None;
        while let Some(group) = candidate {
            if key_part_equal(&self.groups[group].key.as_slice()[0], key, collation, encoding) {
                existing = Some(group);
                break;
            }
            candidate = self.groups[group].next_same_hash;
        }
        let index = if let Some(group) = existing {
            group
        } else {
            let group = push_group(
                &mut self.groups,
                &mut self.accumulators,
                &self.aggregates,
                GroupKey::Single(key.clone()),
                None,
            )?;
            let previous = self.buckets.insert(hash, group);
            self.groups[group].next_same_hash = previous;
            group
        };
        if let Some(integer) = integer {
            self.cache_int_group(integer, index);
        }
        Ok(index)
    }

    /// Number of output columns: group keys followed by aggregate results.
    #[must_use]
    pub fn output_width(&self) -> usize {
        self.key_ops.len() + self.aggregates.len()
    }

    /// Builds the raw keyless fold plan when every aggregate is a simple
    /// `count(*)`, `count(col)`, `sum(col)`, `avg(col)` or `total(col)` over
    /// one direct stored column.
    pub(crate) fn keyless_raw_plan(&self) -> Option<KeylessRawPlan> {
        if !self.key_ops.is_empty() || self.aggregates.is_empty() {
            return None;
        }
        let mut column = None;
        let mut needs_value = false;
        for ((spec, op), accumulator) in self
            .aggregates
            .iter()
            .zip(&self.agg_ops)
            .zip(&self.accumulators)
        {
            if spec.separator.is_some() {
                return None;
            }
            let column_index = match op {
                ValueExpr::Star => None,
                ValueExpr::Column(index) if *index < self.layout.columns.len() => Some(*index),
                _ => return None,
            };
            let is_count = spec.name.eq_ignore_ascii_case("count");
            let supported = if is_count {
                matches!(accumulator, AccumulatorColumn::Count(_))
            } else if spec.name.eq_ignore_ascii_case("sum") {
                matches!(accumulator, AccumulatorColumn::Sum(_))
            } else if spec.name.eq_ignore_ascii_case("avg") {
                matches!(accumulator, AccumulatorColumn::Avg(_))
            } else { spec.name.eq_ignore_ascii_case("total") && matches!(accumulator, AccumulatorColumn::Total(_)) };
            if !supported {
                return None;
            }
            match column_index {
                None => {
                    if !is_count {
                        return None;
                    }
                }
                Some(index) => {
                    if let Some(existing) = column {
                        if existing != index {
                            return None;
                        }
                    } else {
                        column = Some(index);
                    }
                    if !is_count {
                        needs_value = true;
                    }
                }
            }
        }
        Some(KeylessRawPlan {
            column,
            needs_value,
        })
    }

    /// Appends the single empty group for a keyless aggregate, if absent.
    pub(crate) fn ensure_keyless_group(&mut self) -> Result<()> {
        if self.groups.is_empty() {
            push_group(
                &mut self.groups,
                &mut self.accumulators,
                &self.aggregates,
                GroupKey::Multi(Vec::new()),
                None,
            )?;
        }
        Ok(())
    }


    /// Folds one batch into the groups.
    pub fn push(&mut self, batch: &Batch) -> Result<()> {
        if self.needs_row_values {
            self.push_general(batch)
        } else {
            self.push_fast(batch)
        }
    }

    /// Fast path: every key and aggregate argument is a direct column, a
    /// `count(*)`, or `column % constant`.
    #[allow(clippy::too_many_lines)]
    fn push_fast(&mut self, batch: &Batch) -> Result<()> {
        let rows = batch.len();
        if rows == 0 {
            return Ok(());
        }
        let key_width = self.key_ops.len();
        let encoding = self.encoding;
        let selection = batch.selection();
        // The selection is strictly increasing, so it is the identity
        // exactly when it covers every physical row.
        let identity = selection.len() == batch.physical_len();

        if key_width == 0 {
            if self.groups.is_empty() {
                push_group(
                    &mut self.groups,
                    &mut self.accumulators,
                    &self.aggregates,
                    GroupKey::Multi(Vec::new()),
                    None,
                )?;
            }
            let agg_ops = &self.agg_ops;
            let accumulators = &mut self.accumulators;
            for (op, column) in agg_ops.iter().zip(accumulators.iter_mut()) {
                match op {
                    ValueExpr::Star => match column {
                        AccumulatorColumn::Count(counts) => counts[0] += rows as i64,
                        column => {
                            for _ in 0..rows {
                                column.step(0, &Value::Integer(1), encoding);
                            }
                        }
                    },
                    ValueExpr::Column(column_index) => {
                        let reader = ColumnReader::new(batch, *column_index, selection, identity);
                        fold_column_rows(column, &reader, rows, encoding);
                    }
                    ValueExpr::ModConst(column_index, divisor) => {
                        let reader = ColumnReader::new(batch, *column_index, selection, identity);
                        if reader.identity {
                            for raw in reader.column.iter().take(rows) {
                                let value = eval_mod(raw, *divisor);
                                column.step(0, &value, encoding);
                            }
                        } else {
                            for &physical in reader.selection.iter().take(rows) {
                                let raw = reader
                                    .column
                                    .get(physical as usize)
                                    .unwrap_or(&NULL_VALUE);
                                let value = eval_mod(raw, *divisor);
                                column.step(0, &value, encoding);
                            }
                        }
                    }
                    ValueExpr::General(_) => {
                        unreachable!("fast path has no general aggregate expressions");
                    }
                }
            }
            return Ok(());
        }

        let key_readers: Vec<Option<ColumnReader<'_>>> = self
            .key_ops
            .iter()
            .map(|op| match op {
                ValueExpr::Column(column) | ValueExpr::ModConst(column, _) => {
                    Some(ColumnReader::new(batch, *column, selection, identity))
                }
                _ => None,
            })
            .collect();
        let agg_readers: Vec<Option<ColumnReader<'_>>> = self
            .agg_ops
            .iter()
            .map(|op| match op {
                ValueExpr::Column(column) | ValueExpr::ModConst(column, _) => {
                    Some(ColumnReader::new(batch, *column, selection, identity))
                }
                _ => None,
            })
            .collect();

        let mut group_indices = std::mem::take(&mut self.group_indices);
        group_indices.clear();
        group_indices.reserve(rows);

        if key_width == 1 {
            let key_reader = key_readers[0]
                .as_ref()
                .expect("fast path has no general key expressions");
            let mod_divisor = match &self.key_ops[0] {
                ValueExpr::Column(_) => None,
                ValueExpr::ModConst(_, divisor) => Some(*divisor),
                _ => unreachable!("fast path has no general key expressions"),
            };
            let dense =
                key_reader.identity && key_reader.column.len() >= rows;
            match mod_divisor {
                None => {
                    if dense {
                        let column = key_reader.column;
                        for value in &column[..rows] {
                            let index = match value {
                                Value::Integer(integer) => match self.cached_int_group(*integer)
                                {
                                    Some(group) => group,
                                    None => self.intern_single_key(value)?,
                                },
                                _ => self.intern_single_key(value)?,
                            };
                            group_indices.push(index);
                        }
                    } else {
                        for logical in 0..rows {
                            let value = key_reader.get(logical);
                            let index = self.intern_single_value(value)?;
                            group_indices.push(index);
                        }
                    }
                }
                Some(divisor) => {
                    if dense && divisor != 0 {
                        let column = key_reader.column;
                        for raw in &column[..rows] {
                            let index = match raw {
                                Value::Integer(integer) => {
                                    let remainder = integer.wrapping_rem(divisor);
                                    if let Some(group) = self.cached_int_group(remainder) { group } else {
                                        let key = Value::Integer(remainder);
                                        self.intern_single_key(&key)?
                                    }
                                }
                                _ => self.intern_mod_value(raw, divisor)?,
                            };
                            group_indices.push(index);
                        }
                    } else if dense {
                        let column = key_reader.column;
                        for raw in &column[..rows] {
                            let index = self.intern_mod_value(raw, divisor)?;
                            group_indices.push(index);
                        }
                    } else {
                        for logical in 0..rows {
                            let raw = key_reader.get(logical);
                            let index = self.intern_mod_value(raw, divisor)?;
                            group_indices.push(index);
                        }
                    }
                }
            }
        } else {
            let mut key_scratch: Vec<Value> = Vec::with_capacity(key_width);
            for logical in 0..rows {
                key_scratch.clear();
                for (key_index, op) in self.key_ops.iter().enumerate() {
                    let value = match op {
                        ValueExpr::Column(_) => key_readers[key_index]
                            .as_ref()
                            .expect("fast path has no general key expressions")
                            .get(logical)
                            .clone(),
                        ValueExpr::ModConst(_, divisor) => eval_mod(
                            key_readers[key_index]
                                .as_ref()
                                .expect("fast path has no general key expressions")
                                .get(logical),
                            *divisor,
                        ),
                        _ => unreachable!("fast path has no general key expressions"),
                    };
                    key_scratch.push(value);
                }
                let mut hash = HASH_SEED;
                for (key_index, value) in key_scratch.iter().enumerate() {
                    hash = hash_value(hash, value, self.key_collations[key_index]);
                }
                let mut candidate = self.buckets.get(&hash).copied();
                let mut existing = None;
                while let Some(group) = candidate {
                    if keys_equal(
                        self.groups[group].key.as_slice(),
                        &key_scratch,
                        &self.key_collations,
                        encoding,
                    ) {
                        existing = Some(group);
                        break;
                    }
                    candidate = self.groups[group].next_same_hash;
                }
                let index = if let Some(group) = existing {
                    group
                } else {
                    let group = push_group(
                        &mut self.groups,
                        &mut self.accumulators,
                        &self.aggregates,
                        GroupKey::Multi(key_scratch.clone()),
                        None,
                    )?;
                    let previous = self.buckets.insert(hash, group);
                    self.groups[group].next_same_hash = previous;
                    group
                };
                group_indices.push(index);
            }
        }

        self.fold_groups(&agg_readers, &group_indices);
        let mut updates = std::mem::take(&mut self.representative_updates);
        for &(group, logical) in &updates {
            self.update_group_key(group, logical, &key_readers);
        }
        updates.clear();
        self.representative_updates = updates;
        self.group_indices = group_indices;
        Ok(())
    }


/// Folds `value % const` groups, recording representative rows for extrema.
#[allow(clippy::too_many_arguments)]
fn fold_mod_const_groups(
    column: &mut AccumulatorColumn,
    reader: &ColumnReader<'_>,
    group_indices: &[usize],
    divisor: i64,
    encoding: TextEncoding,
    is_extremum: bool,
    representative_updates: &mut Vec<(usize, usize)>,
) {
    if reader.identity {
        for (logical, &group) in group_indices.iter().enumerate() {
            let raw = reader.column.get(logical).unwrap_or(&NULL_VALUE);
            let value = eval_mod(raw, divisor);
            let improved = column.extremum_improves(group, &value, encoding);
            column.step(group, &value, encoding);
            if improved && is_extremum {
                representative_updates.push((group, logical));
            }
        }
    } else {
        for (logical, (&group, &physical)) in group_indices
            .iter()
            .zip(reader.selection.iter())
            .enumerate()
        {
            let raw = reader
                .column
                .get(physical as usize)
                .unwrap_or(&NULL_VALUE);
            let value = eval_mod(raw, divisor);
            let improved = column.extremum_improves(group, &value, encoding);
            column.step(group, &value, encoding);
            if improved && is_extremum {
                representative_updates.push((group, logical));
            }
        }
    }
}

    /// Folds one batch's rows into the grouped accumulator columns.
    #[allow(clippy::too_many_lines)]
    fn fold_groups(&mut self, agg_readers: &[Option<ColumnReader<'_>>], group_indices: &[usize]) {
        let encoding = self.encoding;
        let extremum_aggregate = self.extremum_aggregate;
        let agg_ops = &self.agg_ops;
        let accumulators = &mut self.accumulators;
        let mut pending_best = std::mem::take(&mut self.pending_best);
        let mut touched_groups = std::mem::take(&mut self.touched_groups);
        let mut representative_updates = std::mem::take(&mut self.representative_updates);
        representative_updates.clear();
        for (agg_index, op) in agg_ops.iter().enumerate() {
            let (previous, remaining) = accumulators.split_at_mut(agg_index);
            let column = &mut remaining[0];
            // SUM, AVG and TOTAL have identical running states for the same
            // input. Copy the completed state rather than folding it twice.
            if self.groups.len() <= group_indices.len()
                && let ValueExpr::Column(input) = op
                && let AccumulatorColumn::Sum(states)
                    | AccumulatorColumn::Avg(states)
                    | AccumulatorColumn::Total(states) = column
            {
                let source = agg_ops[..agg_index]
                    .iter()
                    .zip(previous.iter())
                    .find_map(|(earlier_op, earlier_column)| {
                        if !matches!(earlier_op, ValueExpr::Column(index) if index == input) {
                            return None;
                        }
                        match earlier_column {
                            AccumulatorColumn::Sum(states)
                            | AccumulatorColumn::Avg(states)
                            | AccumulatorColumn::Total(states) => Some(states),
                            _ => None,
                        }
                    });
                if let Some(source) = source {
                    states.clone_from_slice(source);
                    continue;
                }
            }
            let reader = agg_readers[agg_index].as_ref();
            let is_extremum = Some(agg_index) == extremum_aggregate;
            match op {
                ValueExpr::Star => match column {
                    AccumulatorColumn::Count(counts) => {
                        for &group in group_indices {
                            counts[group] += 1;
                        }
                    }
                    column => {
                        for &group in group_indices {
                            column.step(group, &Value::Integer(1), encoding);
                        }
                    }
                },
                ValueExpr::Column(_) => {
                    let Some(reader) = reader else {
                        continue;
                    };
                    match column {
                        AccumulatorColumn::Count(counts) => {
                            fold_count_groups(counts, reader, group_indices);
                        }
                        AccumulatorColumn::Sum(states)
                        | AccumulatorColumn::Avg(states)
                        | AccumulatorColumn::Total(states) => {
                            fold_sum_groups(states, reader, group_indices);
                        }
                        AccumulatorColumn::Min { best, collation } => {
                            fold_extreme_groups(
                                best,
                                *collation,
                                Ordering::Less,
                                reader,
                                group_indices,
                                encoding,
                                is_extremum,
                                &mut pending_best,
                                &mut touched_groups,
                                &mut representative_updates,
                            );
                        }
                        AccumulatorColumn::Max { best, collation } => {
                            fold_extreme_groups(
                                best,
                                *collation,
                                Ordering::Greater,
                                reader,
                                group_indices,
                                encoding,
                                is_extremum,
                                &mut pending_best,
                                &mut touched_groups,
                                &mut representative_updates,
                            );
                        }
                        AccumulatorColumn::General(states) => {
                            fold_general_groups(states, reader, group_indices);
                        }
                    }
                }
                ValueExpr::ModConst(_, divisor) => {
                    let Some(reader) = reader else {
                        continue;
                    };
                    Self::fold_mod_const_groups(
                        column,
                        reader,
                        group_indices,
                        *divisor,
                        encoding,
                        is_extremum,
                        &mut representative_updates,
                    );
                }
                ValueExpr::General(_) => {
                    unreachable!("fast path has no general aggregate expressions");
                }
            }
        }
        self.pending_best = pending_best;
        self.touched_groups = touched_groups;
        self.representative_updates = representative_updates;
    }

    /// General path: materializes each row and evaluates expressions through
    /// the expression evaluator.
    fn push_general(&mut self, batch: &Batch) -> Result<()> {
        let key_width = self.key_ops.len();
        let extremum_aggregate = self.extremum_aggregate;
        let encoding = self.encoding;
        let mut values = Vec::with_capacity(batch.width());
        let mut key_scratch: Vec<Value> = Vec::with_capacity(key_width);
        for logical in 0..batch.len() {
            batch_row_values_into(batch, logical, &mut values);
            let table = self.layout.table_row(&values);
            let context = RowContext::new(std::slice::from_ref(&table));
            key_scratch.clear();
            for op in &self.key_ops {
                key_scratch.push(eval_op(op, batch, logical, &context)?);
            }
            let index = if key_width == 0 {
                if self.groups.is_empty() {
                    push_group(
                        &mut self.groups,
                        &mut self.accumulators,
                        &self.aggregates,
                        GroupKey::Multi(Vec::new()),
                        Some(&context),
                    )?;
                }
                0
            } else {
                let mut hash = HASH_SEED;
                for (key_index, value) in key_scratch.iter().enumerate() {
                    hash = hash_value(hash, value, self.key_collations[key_index]);
                }
                let mut candidate = self.buckets.get(&hash).copied();
                let mut existing = None;
                while let Some(group) = candidate {
                    if keys_equal(
                        self.groups[group].key.as_slice(),
                        &key_scratch,
                        &self.key_collations,
                        self.encoding,
                    ) {
                        existing = Some(group);
                        break;
                    }
                    candidate = self.groups[group].next_same_hash;
                }
                if let Some(group) = existing {
                    group
                } else {
                    let group = push_group(
                        &mut self.groups,
                        &mut self.accumulators,
                        &self.aggregates,
                        group_key(&key_scratch),
                        Some(&context),
                    )?;
                    let previous = self.buckets.insert(hash, group);
                    self.groups[group].next_same_hash = previous;
                    group
                }
            };
            let aggregates = &self.aggregates;
            let agg_ops = &self.agg_ops;
            let accumulators = &mut self.accumulators;
            let mut extremum_row = false;
            for (agg_index, column) in accumulators.iter_mut().enumerate() {
                let spec = &aggregates[agg_index];
                let op = &agg_ops[agg_index];
                let value = eval_op(op, batch, logical, &context)?;
                if let Some(separator) = &spec.separator {
                    let separator = eval::eval(separator, &context)?;
                    column.step_concat(index, &value, &separator);
                } else if Some(agg_index) == extremum_aggregate {
                    if column.step_extremum(index, &value, encoding) {
                        extremum_row = true;
                    }
                } else {
                    column.step(index, &value, encoding);
                }
            }
            if extremum_row && key_width > 0 {
                self.groups[index].key = group_key(&key_scratch);
            }
        }
        Ok(())
    }

    /// Produces the grouped batch: group keys then aggregate results.
    ///
    /// Without GROUP BY an empty input still yields one row (the aggregates'
    /// empty results); with GROUP BY it yields none.
    pub fn finish(mut self) -> Result<Batch> {
        let width = self.output_width();
        let group_width = self.key_ops.len();
        if group_width == 0 && self.groups.is_empty() {
            let values: Vec<Value> = Vec::new();
            let table = self.layout.table_row(&values);
            let context = RowContext::with_encoding(std::slice::from_ref(&table), self.encoding);
            push_group(
                &mut self.groups,
                &mut self.accumulators,
                &self.aggregates,
                GroupKey::Multi(Vec::new()),
                Some(&context),
            )?;
        }
        let group_count = self.groups.len();
        if group_count == 0 {
            return Ok(Batch::from_columns(vec![Vec::new(); width]));
        }
        // The scalar path sorts groups by key; the vector path must match.
        let collations = &self.key_collations;
        let mut order: Vec<usize> = (0..group_count).collect();
        order.sort_by(|&left, &right| {
            compare_values_with(
                self.groups[left].key.as_slice(),
                self.groups[right].key.as_slice(),
                collations,
                self.encoding,
            )
        });
        let mut columns: Vec<Vec<Value>> = (0..width)
            .map(|_| Vec::with_capacity(group_count))
            .collect();
        let mut accumulators = self.accumulators;
        for group_index in order {
            let key = std::mem::replace(
                &mut self.groups[group_index].key,
                GroupKey::Multi(Vec::new()),
            );
            match key {
                GroupKey::Single(value) => {
                    if group_width > 0 {
                        columns[0].push(value);
                    }
                }
                GroupKey::Multi(values) => {
                    for (slot, value) in columns.iter_mut().take(group_width).zip(values) {
                        slot.push(value);
                    }
                }
            }
            for (agg_index, accumulator_column) in accumulators.iter_mut().enumerate() {
                columns[group_width + agg_index].push(accumulator_column.take_finish(group_index)?);
            }
        }
        Ok(Batch::from_columns(columns))
    }
}

/// Compact per-scan state for folding keyless aggregates from raw records.
///
/// Every `count(*)` receives the same row count, every `count(col)` receives
/// the same non-NULL count, and every `sum`/`avg`/`total` over the single
/// supported column receives the exact same value sequence, so one state of
/// each kind is folded per scan and copied into the aggregate's accumulators at
/// the end.
pub(crate) struct KeylessRawFold {
    plan: KeylessRawPlan,
    rows: i64,
    non_null: i64,
    sum: SumState,
}

impl KeylessRawFold {
    /// Creates the empty fold state for `plan`.
    #[must_use]
    pub(crate) fn new(plan: KeylessRawPlan) -> Self {
        Self {
            plan,
            rows: 0,
            non_null: 0,
            sum: SumState::default(),
        }
    }

    /// Folds one accepted row's raw aggregate field, if any.
    #[inline]
    pub(crate) fn fold(
        &mut self,
        raw: Option<&RawField<'_>>,
        encoding: TextEncoding,
    ) -> Result<()> {
        self.rows += 1;
        if self.plan.column.is_none() {
            return Ok(());
        }
        let Some(raw) = raw else {
            return Ok(());
        };
        if raw.is_null() {
            return Ok(());
        }
        if let Some(integer) = raw.integer() {
            self.non_null += 1;
            if self.plan.needs_value {
                self.sum.step_integer_fast(integer);
            }
            return Ok(());
        }
        let needs_decode = self.plan.needs_value || raw.serial_type == 7;
        if !needs_decode {
            self.non_null += 1;
            return Ok(());
        }
        let value = raw.decode(encoding)?;
        if value.is_null() {
            return Ok(());
        }
        self.non_null += 1;
        if self.plan.needs_value {
            self.sum.step_fast(&value);
        }
        Ok(())
    }

    /// Writes the folded state into the aggregate's single keyless group.
    pub(crate) fn apply(self, aggregate: &mut HashAggregate) -> Result<()> {
        aggregate.ensure_keyless_group()?;
        let ops = &aggregate.agg_ops;
        let accumulators = &mut aggregate.accumulators;
        for (agg_index, op) in ops.iter().enumerate() {
            let Some(column) = accumulators.get_mut(agg_index) else {
                return Err(Error::Message(
                    "keyless raw fold aggregate mismatch".to_owned(),
                ));
            };
            match op {
                ValueExpr::Star => match column {
                    AccumulatorColumn::Count(counts) => {
                        let Some(count) = counts.get_mut(0) else {
                            return Err(Error::Message(
                                "keyless raw fold missing group".to_owned(),
                            ));
                        };
                        *count = self.rows;
                    }
                    _ => {
                        return Err(Error::Message(
                            "keyless raw fold aggregate mismatch".to_owned(),
                        ));
                    }
                },
                ValueExpr::Column(_) => match column {
                    AccumulatorColumn::Count(counts) => {
                        let Some(count) = counts.get_mut(0) else {
                            return Err(Error::Message(
                                "keyless raw fold missing group".to_owned(),
                            ));
                        };
                        *count = self.non_null;
                    }
                    AccumulatorColumn::Sum(states)
                    | AccumulatorColumn::Avg(states)
                    | AccumulatorColumn::Total(states) => {
                        let Some(state) = states.get_mut(0) else {
                            return Err(Error::Message(
                                "keyless raw fold missing group".to_owned(),
                            ));
                        };
                        *state = self.sum.clone();
                    }
                    _ => {
                        return Err(Error::Message(
                            "keyless raw fold aggregate mismatch".to_owned(),
                        ));
                    }
                },
                _ => {
                    return Err(Error::Message(
                        "keyless raw fold aggregate mismatch".to_owned(),
                    ));
                }
            }
        }
        Ok(())
    }
}

impl AggregateSpec {
    /// Validates the arity of the aggregate call.
    pub fn check_arity(&self) -> Result<()> {
        if is_star_argument(&self.arg) {
            if self.name.eq_ignore_ascii_case("count") {
                return Ok(());
            }
            return Err(Error::Function(self.name.clone()));
        }
        if self.separator.is_some() && !self.name.eq_ignore_ascii_case("group_concat") {
            return Err(Error::Function(self.name.clone()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::record::Affinity;

    fn column(name: &str) -> Expr {
        Expr::Column {
            table: None,
            name: name.to_owned(),
        }
    }

    fn spec(name: &str, arg: Expr) -> AggregateSpec {
        AggregateSpec {
            name: name.to_owned(),
            arg,
            separator: None,
        }
    }

    fn layout(columns: &[&str], collations: &[Collation]) -> ColumnLayout {
        ColumnLayout {
            table: "t".to_owned(),
            columns: columns.iter().map(|name| (*name).to_owned()).collect(),
            collations: collations.to_vec(),
            affinities: vec![Affinity::Blob; columns.len()],
            has_rowid: false,
        }
    }

    fn run(
        group_by: Vec<Expr>,
        aggregates: Vec<AggregateSpec>,
        layout: ColumnLayout,
        collations: Vec<Collation>,
        batches: &[Vec<Vec<Value>>],
    ) -> Vec<Vec<Value>> {
        run_with_encoding(
            group_by,
            aggregates,
            layout,
            collations,
            TextEncoding::Utf8,
            batches,
        )
    }

    fn run_with_encoding(
        group_by: Vec<Expr>,
        aggregates: Vec<AggregateSpec>,
        layout: ColumnLayout,
        collations: Vec<Collation>,
        encoding: TextEncoding,
        batches: &[Vec<Vec<Value>>],
    ) -> Vec<Vec<Value>> {
        let mut aggregate =
            HashAggregate::new(group_by, aggregates, layout, collations, encoding);
        for rows in batches {
            aggregate
                .push(&Batch::from_rows(rows))
                .expect("aggregate push failed");
        }
        aggregate.finish().expect("aggregate finish failed").rows()
    }

    #[test]
    fn equal_integer_and_real_keys_use_last_extremum_row_as_representative() {
        let rows = vec![
            vec![Value::Integer(1), Value::Integer(10)],
            vec![Value::Real(1.0), Value::Integer(30)],
            vec![Value::Integer(1), Value::Integer(20)],
        ];
        let layout = layout(&["k", "v"], &[Collation::Binary, Collation::Binary]);

        let min_max = run(
            vec![column("k")],
            vec![spec("min", column("v")), spec("max", column("v"))],
            layout.clone(),
            vec![Collation::Binary],
            std::slice::from_ref(&rows),
        );
        assert_eq!(
            min_max,
            vec![vec![Value::Real(1.0), Value::Integer(10), Value::Integer(30)]]
        );

        let max_min = run(
            vec![column("k")],
            vec![spec("max", column("v")), spec("min", column("v"))],
            layout,
            vec![Collation::Binary],
            &[rows],
        );
        assert_eq!(
            max_min,
            vec![vec![Value::Integer(1), Value::Integer(30), Value::Integer(10)]]
        );
    }

    #[test]
    fn equal_zero_keys_and_integer_cache_keep_extremum_representative() {
        let layout = layout(&["k", "v"], &[Collation::Binary, Collation::Binary]);
        let result = run(
            vec![column("k")],
            vec![spec("min", column("v")), spec("max", column("v"))],
            layout,
            vec![Collation::Binary],
            &[
                vec![
                    vec![Value::Integer(0), Value::Integer(10)],
                    vec![Value::Real(0.0), Value::Integer(20)],
                ],
                vec![
                    vec![Value::Integer(0), Value::Integer(30)],
                    vec![Value::Real(0.0), Value::Integer(40)],
                ],
            ],
        );
        assert_eq!(
            result,
            vec![vec![Value::Real(0.0), Value::Integer(10), Value::Integer(40)]]
        );
    }

    #[test]
    fn nocase_text_group_keeps_extremum_representative() {
        let layout = layout(&["t", "v"], &[Collation::NoCase, Collation::Binary]);
        let rows = vec![
            vec![Value::Text("Alpha".into()), Value::Integer(1)],
            vec![Value::Text("alpha".into()), Value::Integer(2)],
        ];
        let result = run(
            vec![column("t")],
            vec![spec("min", column("v")), spec("max", column("v"))],
            layout,
            vec![Collation::NoCase],
            &[rows],
        );
        assert_eq!(
            result,
            vec![vec![
                Value::Text("alpha".into()),
                Value::Integer(1),
                Value::Integer(2),
            ]]
        );
    }

    #[test]
    fn general_path_keeps_extremum_representative() {
        let layout = layout(&["k", "v"], &[Collation::Binary, Collation::Binary]);
        let rows = vec![
            vec![Value::Integer(1), Value::Integer(10)],
            vec![Value::Real(1.0), Value::Integer(30)],
        ];
        let result = run(
            vec![column("k")],
            vec![spec(
                "max",
                Expr::Binary {
                    left: Box::new(column("v")),
                    op: BinaryOp::Add,
                    right: Box::new(Expr::Literal(Literal::Integer(0))),
                },
            )],
            layout,
            vec![Collation::Binary],
            &[rows],
        );
        assert_eq!(
            result,
            vec![vec![Value::Real(1.0), Value::Integer(30)]]
        );
    }

    #[test]
    fn multi_column_key_updates_only_representative_row() {
        let layout = layout(
            &["a", "b", "v"],
            &[Collation::Binary, Collation::Binary, Collation::Binary],
        );
        let rows = vec![
            vec![
                Value::Integer(1),
                Value::Text("x".into()),
                Value::Integer(5),
            ],
            vec![
                Value::Real(1.0),
                Value::Text("x".into()),
                Value::Integer(9),
            ],
        ];
        let result = run(
            vec![column("a"), column("b")],
            vec![spec("max", column("v"))],
            layout,
            vec![Collation::Binary, Collation::Binary],
            &[rows],
        );
        assert_eq!(
            result,
            vec![vec![
                Value::Real(1.0),
                Value::Text("x".into()),
                Value::Integer(9),
            ]]
        );
    }

    #[test]
    fn non_extremum_mod_const_does_not_replace_group_representative() {
        let layout = layout(&["k", "v"], &[Collation::NoCase, Collation::Binary]);
        let mod10 = Expr::Binary {
            left: Box::new(column("v")),
            op: BinaryOp::Rem,
            right: Box::new(Expr::Literal(Literal::Integer(10))),
        };
        let first: Vec<Vec<Value>> = (0..1024)
            .map(|_| vec![Value::Text("a".into()), Value::Integer(19)])
            .collect();
        let second = vec![vec![Value::Text("A".into()), Value::Integer(22)]];
        let result = run_with_encoding(
            vec![column("k")],
            vec![spec("min", mod10.clone()), spec("min", column("v"))],
            layout.clone(),
            vec![Collation::NoCase],
            TextEncoding::Utf8,
            &[first, second],
        );
        assert_eq!(
            result,
            vec![vec![
                Value::Text("a".into()),
                Value::Integer(2),
                Value::Integer(19),
            ]]
        );

        // Same scenario with a non-identity selection: keep only the rows
        // whose physical index is even from a wider first batch, so the
        // selected rows still fill one group before the second batch.
        let wide_first: Vec<Vec<Value>> = (0..2048)
            .map(|index| {
                let key = if index % 2 == 0 { "a" } else { "z" };
                vec![Value::Text(key.into()), Value::Integer(19)]
            })
            .collect();
        let keep: Vec<bool> = (0..2048).map(|index| index % 2 == 0).collect();
        let filtered_first = Batch::from_rows(&wide_first).filter(&keep);
        let wide_second = vec![
            vec![Value::Text("z".into()), Value::Integer(5)],
            vec![Value::Text("A".into()), Value::Integer(22)],
        ];
        let keep_second = [false, true];
        let filtered_second = Batch::from_rows(&wide_second).filter(&keep_second);
        let mut aggregate = HashAggregate::new(
            vec![column("k")],
            vec![spec("min", mod10), spec("min", column("v"))],
            layout,
            vec![Collation::NoCase],
            TextEncoding::Utf8,
        );
        aggregate.push(&filtered_first).expect("aggregate push failed");
        aggregate.push(&filtered_second).expect("aggregate push failed");
        let result = aggregate.finish().expect("aggregate finish failed").rows();
        assert_eq!(
            result,
            vec![vec![
                Value::Text("a".into()),
                Value::Integer(2),
                Value::Integer(19),
            ]]
        );
    }

    #[test]
    fn min_max_use_aggregate_encoding_for_non_default_text_encoding() {
        // UTF-8 byte order puts U+E000 before U+10000, while UTF-16 code
        // unit order (D800 DC00 < E000) puts the supplementary character
        // first. The aggregate's explicit encoding must decide both the
        // improvement test and the stored value.
        let high_bmp = "\u{e000}";
        let supplementary = "\u{10000}";
        let layout = layout(&["k", "v"], &[Collation::Binary, Collation::Binary]);
        for encoding in [TextEncoding::Utf16Le, TextEncoding::Utf16Be] {
            let _guard = crate::storage::record::enter_text_encoding(TextEncoding::Utf8);
            let first_batch = vec![
                vec![Value::Integer(1), Value::Text(high_bmp.into())],
                vec![Value::Integer(2), Value::Text("row 2".into())],
                vec![Value::Integer(3), Value::Text("row 3".into())],
                vec![Value::Integer(4), Value::Text("row 4".into())],
                vec![Value::Integer(5), Value::Text("row 5".into())],
            ];
            let second_batch = vec![vec![
                Value::Integer(1),
                Value::Text(supplementary.into()),
            ]];
            let result = run_with_encoding(
                vec![column("k")],
                vec![spec("min", column("v")), spec("max", column("v"))],
                layout.clone(),
                vec![Collation::Binary],
                encoding,
                &[first_batch, second_batch],
            );
            assert_eq!(
                result[0],
                vec![
                    Value::Integer(1),
                    Value::Text(supplementary.into()),
                    Value::Text(high_bmp.into()),
                ]
            );
        }
    }

    fn run_single_result(name: &str, rows: &[Vec<Value>]) -> Result<Vec<Vec<Value>>> {
        let layout = layout(&["v"], &[Collation::Binary]);
        let mut aggregate = HashAggregate::new(
            Vec::new(),
            vec![spec(name, column("v"))],
            layout,
            Vec::new(),
            TextEncoding::Utf8,
        );
        aggregate.push(&Batch::from_rows(rows))?;
        Ok(aggregate.finish()?.rows())
    }

    #[test]
    fn sum_states_pin_shared_numerical_semantics() {
        let value = |name: &str, rows: &[Vec<Value>]| {
            run_single_result(name, rows).unwrap()[0][0].clone()
        };
        let row = |value: Value| vec![value];

        // Empty input: sum/avg are NULL, total is 0.0.
        assert_eq!(value("sum", &[]), Value::Null);
        assert_eq!(value("avg", &[]), Value::Null);
        assert_eq!(value("total", &[]), Value::Real(0.0));

        // Integer input stays INTEGER for sum; avg/total are always REAL.
        let ints = [row(Value::Integer(1)), row(Value::Integer(2))];
        assert_eq!(value("sum", &ints), Value::Integer(3));
        assert_eq!(value("avg", &ints), Value::Real(1.5));
        assert_eq!(value("total", &ints), Value::Real(3.0));

        // One REAL input makes sum REAL, including integral values.
        let mixed = [row(Value::Integer(1)), row(Value::Real(2.5))];
        assert_eq!(value("sum", &mixed), Value::Real(3.5));
        assert_eq!(value("avg", &mixed), Value::Real(1.75));
        assert_eq!(value("total", &mixed), Value::Real(3.5));

        // Kahan-Babuska-Neumaier compensation keeps the small addend.
        let compensated = [
            row(Value::Real(1e16)),
            row(Value::Real(1.0)),
            row(Value::Real(-1e16)),
        ];
        assert_eq!(value("sum", &compensated), Value::Real(1.0));
        assert_eq!(value("avg", &compensated), Value::Real(1.0 / 3.0));
        assert_eq!(value("total", &compensated), Value::Real(1.0));

        // BIG_INT splitting keeps 2^63 exact when crossing from INTEGER to REAL.
        let big = [row(Value::Integer(i64::MAX)), row(Value::Real(1.0))];
        assert_eq!(value("sum", &big), Value::Real(9_223_372_036_854_775_808.0));
        assert_eq!(
            value("avg", &big),
            Value::Real(4_611_686_018_427_387_904.0)
        );
        assert_eq!(
            value("total", &big),
            Value::Real(9_223_372_036_854_775_808.0)
        );

        // Integer overflow errors until a REAL resets the overflow flag.
        let overflow = [row(Value::Integer(i64::MAX)), row(Value::Integer(1))];
        assert!(run_single_result("sum", &overflow).is_err());
        let overflow_then_real = [
            row(Value::Integer(i64::MAX)),
            row(Value::Integer(1)),
            row(Value::Real(1.0)),
        ];
        assert_eq!(
            value("sum", &overflow_then_real),
            Value::Real(9_223_372_036_854_775_808.0)
        );

        // NaN (for example +Inf + -Inf) becomes NULL.
        let nan = [
            row(Value::Real(f64::INFINITY)),
            row(Value::Real(f64::NEG_INFINITY)),
        ];
        assert_eq!(value("sum", &nan), Value::Null);
        assert_eq!(value("avg", &nan), Value::Null);
        assert_eq!(value("total", &nan), Value::Null);

        // Text follows SQLite's numeric-type rules.
        let text_ints = [
            row(Value::Text("12".into())),
            row(Value::Text("3".into())),
        ];
        assert_eq!(value("sum", &text_ints), Value::Integer(15));
        assert_eq!(value("avg", &text_ints), Value::Real(7.5));
        assert_eq!(value("total", &text_ints), Value::Real(15.0));
        let text_real = [
            row(Value::Text("1.5".into())),
            row(Value::Text("2".into())),
        ];
        assert_eq!(value("sum", &text_real), Value::Real(3.5));
        assert_eq!(value("avg", &text_real), Value::Real(1.75));
        assert_eq!(value("total", &text_real), Value::Real(3.5));
        let text_prefix = [row(Value::Text("123abc".into()))];
        assert_eq!(value("sum", &text_prefix), Value::Real(123.0));
    }

    fn star() -> Expr {
        Expr::Column {
            table: None,
            name: "*".to_owned(),
        }
    }

    fn keyless_layout() -> ColumnLayout {
        layout(&["v", "w"], &[Collation::Binary, Collation::Binary])
    }

    fn fold_raw_values(
        aggregates: Vec<AggregateSpec>,
        layout: ColumnLayout,
        rows: &[Vec<Value>],
    ) -> Result<Vec<Vec<Value>>> {
        let mut aggregate = HashAggregate::new(
            Vec::new(),
            aggregates,
            layout,
            Vec::new(),
            TextEncoding::Utf8,
        );
        let plan = aggregate.keyless_raw_plan().expect("keyless raw plan");
        let column = plan.column();
        let mut fold = KeylessRawFold::new(plan);
        for row in rows {
            let payload = crate::storage::record::encode(row);
            let mut raw = None;
            if let Some(column) = column {
                crate::storage::record::visit_fields(
                    &payload,
                    &[crate::storage::record::FieldTarget {
                        field: column,
                        out: 0,
                    }],
                    |_, field| {
                        raw = Some(field);
                        Ok(())
                    },
                )?;
            }
            fold.fold(raw.as_ref(), TextEncoding::Utf8)?;
        }
        fold.apply(&mut aggregate)?;
        Ok(aggregate.finish()?.rows())
    }

    fn raw_aggregates() -> Vec<AggregateSpec> {
        vec![
            spec("count", star()),
            spec("count", column("v")),
            spec("sum", column("v")),
            spec("avg", column("v")),
            spec("total", column("v")),
        ]
    }

    #[test]
    fn keyless_raw_plan_covers_simple_aggregates_and_rejects_other_shapes() {
        let layout = keyless_layout();
        let aggregate = HashAggregate::new(
            Vec::new(),
            raw_aggregates(),
            layout.clone(),
            Vec::new(),
            TextEncoding::Utf8,
        );
        let plan = aggregate.keyless_raw_plan().expect("supported plan");
        assert_eq!(plan.column(), Some(0));

        let count_only = HashAggregate::new(
            Vec::new(),
            vec![spec("count", star())],
            layout.clone(),
            Vec::new(),
            TextEncoding::Utf8,
        );
        let plan = count_only.keyless_raw_plan().expect("count(*) plan");
        assert_eq!(plan.column(), None);

        let grouped = HashAggregate::new(
            vec![column("w")],
            raw_aggregates(),
            layout.clone(),
            Vec::new(),
            TextEncoding::Utf8,
        );
        assert!(grouped.keyless_raw_plan().is_none());

        for unsupported in [
            vec![spec("min", column("v"))],
            vec![spec("sum", star())],
            vec![spec("sum", column("v")), spec("sum", column("w"))],
            vec![spec("count", Expr::Binary {
                left: Box::new(column("v")),
                op: BinaryOp::Add,
                right: Box::new(Expr::Literal(Literal::Integer(1))),
            })],
        ] {
            let aggregate = HashAggregate::new(
                Vec::new(),
                unsupported,
                layout.clone(),
                Vec::new(),
                TextEncoding::Utf8,
            );
            assert!(aggregate.keyless_raw_plan().is_none());
        }
    }

    #[test]
    fn keyless_raw_fold_matches_batch_aggregate_semantics() {
        let batches = [
            Vec::new(),
            vec![vec![Value::Null], vec![Value::Null]],
            vec![
                vec![Value::Integer(1)],
                vec![Value::Integer(2)],
                vec![Value::Integer(3)],
            ],
            vec![
                vec![Value::Integer(1)],
                vec![Value::Real(2.5)],
                vec![Value::Null],
                vec![Value::Text("4".into())],
                vec![Value::Text("5.5".into())],
                vec![Value::Text("6abc".into())],
                vec![Value::Blob(b"7".to_vec())],
            ],
        ];
        for rows in batches {
            let expected = run(
                Vec::new(),
                raw_aggregates(),
                keyless_layout(),
                Vec::new(),
                std::slice::from_ref(&rows),
            );
            let actual = fold_raw_values(raw_aggregates(), keyless_layout(), &rows).unwrap();
            assert_eq!(actual, expected, "rows: {rows:?}");
        }

        let overflow = [
            vec![Value::Integer(i64::MAX)],
            vec![Value::Integer(1)],
        ];
        let batch_error = run_single_result("sum", &overflow).unwrap_err();
        let raw_error = fold_raw_values(
            vec![spec("sum", column("v"))],
            keyless_layout(),
            &overflow,
        )
        .unwrap_err();
        assert_eq!(format!("{raw_error}"), format!("{batch_error}"));

        // A stored REAL NaN decodes to NULL: it is not counted and does not
        // change sum/avg/total.
        let mut aggregate = HashAggregate::new(
            Vec::new(),
            raw_aggregates(),
            keyless_layout(),
            Vec::new(),
            TextEncoding::Utf8,
        );
        let plan = aggregate.keyless_raw_plan().unwrap();
        let mut fold = KeylessRawFold::new(plan);
        let nan_bytes = f64::NAN.to_be_bytes();
        let raw = RawField {
            field: 0,
            serial_type: 7,
            bytes: &nan_bytes,
        };
        fold.fold(Some(&raw), TextEncoding::Utf8).unwrap();
        fold.apply(&mut aggregate).unwrap();
        assert_eq!(
            aggregate.finish().unwrap().rows(),
            vec![vec![
                Value::Integer(1),
                Value::Integer(0),
                Value::Null,
                Value::Null,
                Value::Real(0.0),
            ]]
        );
    }

    #[test]
    fn general_path_min_max_uses_aggregate_encoding() {
        let high_bmp = "\u{e000}";
        let supplementary = "\u{10000}";
        let layout = layout(&["k", "v"], &[Collation::Binary, Collation::Binary]);
        for encoding in [TextEncoding::Utf16Le, TextEncoding::Utf16Be] {
            let _guard = crate::storage::record::enter_text_encoding(TextEncoding::Utf8);
            let rows = vec![
                vec![Value::Integer(1), Value::Text(high_bmp.into())],
                vec![Value::Integer(1), Value::Text(supplementary.into())],
            ];
            let result = run_with_encoding(
                vec![column("k")],
                vec![
                    spec("min", Expr::Parenthesized(Box::new(column("v")))),
                    spec("max", Expr::Parenthesized(Box::new(column("v")))),
                ],
                layout.clone(),
                vec![Collation::Binary],
                encoding,
                &[rows],
            );
            assert_eq!(
                result,
                vec![vec![
                    Value::Integer(1),
                    Value::Text(supplementary.into()),
                    Value::Text(high_bmp.into()),
                ]]
            );
        }
    }
}
