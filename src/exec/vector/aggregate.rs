//! Hash aggregation over batches.

use std::{
    cmp::Ordering,
    collections::HashMap,
    hash::{BuildHasherDefault, Hasher},
};

use crate::{
    error::{Error, Result},
    exec::{
        accumulator::Accumulator,
        batch::Batch,
        eval::{self, RowContext},
        executor::compare_values_with,
        vector::{ColumnLayout, batch_row_values_into},
    },
    sql::ast::{BinaryOp, Expr, Literal},
    storage::{
        pager::TextEncoding,
        record::{Collation, Value},
    },
};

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

/// Hashes one value so that values equal under `collation` share a hash.
///
/// This mirrors the equality rules of SQLite's value comparison: NULL and NaN
/// compare equal, integers and reals hash through the same double, and text
/// under a non-BINARY collation shares one bucket because the exact collation
/// decides equality.
#[inline]
fn hash_value(hash: u64, value: &Value, collation: Collation) -> u64 {
    match value {
        Value::Null => hash_mix(hash, 0),
        Value::Integer(integer) => hash_mix(hash_mix(hash, 1), (*integer as f64).to_bits()),
        Value::Real(real) if real.is_nan() => hash_mix(hash, 0),
        Value::Real(real) => {
            let real = if *real == 0.0 { 0.0 } else { *real };
            hash_mix(hash_mix(hash, 1), real.to_bits())
        }
        Value::Text(text) => {
            let hash = hash_mix(hash, 3);
            if collation == Collation::Binary {
                hash_bytes(hash, text.as_bytes())
            } else {
                hash
            }
        }
        Value::Blob(blob) => hash_bytes(hash_mix(hash, 4), blob),
    }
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

/// Whether `value` would replace the current best of a min/max accumulator.
///
/// Mirrors the strict comparison in [`Accumulator::step`]: equal values keep
/// the first row, which is also the row SQLite uses as the bare-column
/// representative.
#[inline]
fn extremum_improves(accumulator: &Accumulator, value: &Value, encoding: TextEncoding) -> bool {
    match accumulator {
        Accumulator::Min { best, collation } => {
            !value.is_null()
                && best.as_ref().is_none_or(|current| {
                    compare_extreme(value, current, *collation, encoding) == Ordering::Less
                })
        }
        Accumulator::Max { best, collation } => {
            !value.is_null()
                && best.as_ref().is_none_or(|current| {
                    compare_extreme(value, current, *collation, encoding) == Ordering::Greater
                })
        }
        _ => false,
    }
}

/// Steps one accumulator and reports whether a min/max extremum was replaced.
#[inline]
fn step_extremum(accumulator: &mut Accumulator, value: &Value, encoding: TextEncoding) -> bool {
    let improves = extremum_improves(accumulator, value, encoding);
    accumulator.step(value);
    improves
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

/// Folds one direct-column aggregate over an ungrouped batch.
fn fold_column_rows(
    accumulator: &mut Accumulator,
    reader: &ColumnReader<'_>,
    rows: usize,
    encoding: TextEncoding,
) {
    match accumulator {
        Accumulator::Count(count) => {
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
        Accumulator::Min { best, collation } => {
            fold_extreme(best, *collation, Ordering::Less, reader, rows, encoding);
        }
        Accumulator::Max { best, collation } => {
            fold_extreme(best, *collation, Ordering::Greater, reader, rows, encoding);
        }
        accumulator => {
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

/// Null value borrowed when a batch cell is missing.
static NULL_VALUE: Value = Value::Null;

/// Reads one logical cell without cloning it.
#[inline]
fn cell(batch: &Batch, column: usize, logical: usize) -> &Value {
    batch.value(column, logical).unwrap_or(&NULL_VALUE)
}

/// Evaluates `value % divisor` with SQLite's exact arithmetic semantics.
#[inline]
fn eval_mod(value: &Value, divisor: i64) -> Value {
    match value {
        Value::Null => Value::Null,
        Value::Integer(integer) => {
            if divisor == 0 {
                Value::Null
            } else {
                Value::Integer(integer.wrapping_rem(divisor))
            }
        }
        _ => {
            let Some(left) = eval::numeric(value) else {
                return Value::Null;
            };
            if divisor == 0 {
                return Value::Null;
            }
            let result = left.to_i64().wrapping_rem(divisor);
            match left {
                eval::Num::Real(_) => Value::Real(result as f64),
                eval::Num::Int(_) => Value::Integer(result),
            }
        }
    }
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

fn new_accumulators(
    aggregates: &[AggregateSpec],
    collations: &[Collation],
    context: Option<&RowContext<'_>>,
) -> Result<Vec<Accumulator>> {
    aggregates
        .iter()
        .enumerate()
        .map(|(index, spec)| {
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
            let accumulator = Accumulator::new(&spec.name, separator)?;
            if spec.name.eq_ignore_ascii_case("min") || spec.name.eq_ignore_ascii_case("max") {
                Ok(accumulator.with_collation(collations.get(index).copied().unwrap_or_default()))
            } else {
                Ok(accumulator)
            }
        })
        .collect()
}

/// Appends a group and its per-aggregate accumulator state.
fn push_group(
    groups: &mut Vec<Group>,
    accumulator_columns: &mut [Vec<Accumulator>],
    key: Vec<Value>,
    accumulators: Vec<Accumulator>,
) -> usize {
    let group = groups.len();
    groups.push(Group {
        key,
        next_same_hash: None,
    });
    for (column, accumulator) in accumulator_columns.iter_mut().zip(accumulators) {
        column.push(accumulator);
    }
    group
}

struct Group {
    key: Vec<Value>,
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
    /// Argument collations for min/max, resolved once from the layout.
    agg_collations: Vec<Collation>,
    /// Index of the query's last min/max aggregate. SQLite takes bare columns
    /// (and thus each group's key representative) from the row that supplied
    /// this extremum.
    extremum_aggregate: Option<usize>,
    layout: ColumnLayout,
    /// Whether any expression needs a materialized row and evaluation context.
    needs_row_values: bool,
    groups: Vec<Group>,
    /// Accumulator columns indexed by aggregate, then by group.
    accumulators: Vec<Vec<Accumulator>>,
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
            .iter()
            .map(|expr| compile_expr(expr, &layout))
            .collect();
        let key_collations: Vec<Collation> = (0..key_ops.len())
            .map(|index| collations.get(index).copied().unwrap_or_default())
            .collect();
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
        let accumulator_columns = vec![Vec::new(); aggregates.len()];
        Self {
            key_ops,
            key_collations,
            encoding,
            aggregates,
            agg_ops,
            agg_collations,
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
            self.groups[group].key[0] = value;
            return;
        }
        let key = &mut self.groups[group].key;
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
            if key_part_equal(&self.groups[group].key[0], key, collation, encoding) {
                existing = Some(group);
                break;
            }
            candidate = self.groups[group].next_same_hash;
        }
        let index = if let Some(group) = existing {
            group
        } else {
            let accumulators = new_accumulators(&self.aggregates, &self.agg_collations, None)?;
            let group = push_group(
                &mut self.groups,
                &mut self.accumulators,
                vec![key.clone()],
                accumulators,
            );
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
        let identity = selection
            .iter()
            .enumerate()
            .all(|(index, &physical)| physical as usize == index);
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

        if key_width == 0 {
            if self.groups.is_empty() {
                let accumulators = new_accumulators(&self.aggregates, &self.agg_collations, None)?;
                push_group(
                    &mut self.groups,
                    &mut self.accumulators,
                    Vec::new(),
                    accumulators,
                );
            }
            let agg_ops = &self.agg_ops;
            let accumulators = &mut self.accumulators;
            for (agg_index, (op, column)) in agg_ops.iter().zip(accumulators.iter_mut()).enumerate()
            {
                let accumulator = &mut column[0];
                let reader = agg_readers[agg_index].as_ref();
                match op {
                    ValueExpr::Star => match accumulator {
                        Accumulator::Count(count) => *count += rows as i64,
                        accumulator => {
                            for _ in 0..rows {
                                accumulator.step(&Value::Integer(1));
                            }
                        }
                    },
                    ValueExpr::Column(_) => {
                        if let Some(reader) = reader {
                            fold_column_rows(accumulator, reader, rows, encoding);
                        }
                    }
                    ValueExpr::ModConst(_, divisor) => {
                        if let Some(reader) = reader {
                            if reader.identity {
                                for raw in reader.column.iter().take(rows) {
                                    let value = eval_mod(raw, *divisor);
                                    accumulator.step(&value);
                                }
                            } else {
                                for &physical in reader.selection.iter().take(rows) {
                                    let raw = reader
                                        .column
                                        .get(physical as usize)
                                        .unwrap_or(&NULL_VALUE);
                                    let value = eval_mod(raw, *divisor);
                                    accumulator.step(&value);
                                }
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
            match mod_divisor {
                None => {
                    for logical in 0..rows {
                        let value = key_reader.get(logical);
                        let index = match value {
                            Value::Integer(integer) => match self.cached_int_group(*integer) {
                                Some(group) => group,
                                None => self.intern_single_key(value)?,
                            },
                            _ => self.intern_single_key(value)?,
                        };
                        group_indices.push(index);
                    }
                }
                Some(divisor) => {
                    for logical in 0..rows {
                        let raw = key_reader.get(logical);
                        let index = match raw {
                            Value::Integer(integer) if divisor != 0 => {
                                let remainder = integer.wrapping_rem(divisor);
                                match self.cached_int_group(remainder) {
                                    Some(group) => group,
                                    None => {
                                        let key = Value::Integer(remainder);
                                        self.intern_single_key(&key)?
                                    }
                                }
                            }
                            _ => {
                                let key = eval_mod(raw, divisor);
                                self.intern_single_key(&key)?
                            }
                        };
                        group_indices.push(index);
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
                        &self.groups[group].key,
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
                    let accumulators =
                        new_accumulators(&self.aggregates, &self.agg_collations, None)?;
                    let group = push_group(
                        &mut self.groups,
                        &mut self.accumulators,
                        key_scratch.clone(),
                        accumulators,
                    );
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

    /// Folds one batch's rows into the grouped accumulator columns.
    fn fold_groups(&mut self, agg_readers: &[Option<ColumnReader<'_>>], group_indices: &[usize]) {
        let encoding = self.encoding;
        let extremum_aggregate = self.extremum_aggregate;
        let agg_ops = &self.agg_ops;
        let accumulators = &mut self.accumulators;
        let mut pending_best = std::mem::take(&mut self.pending_best);
        let mut touched_groups = std::mem::take(&mut self.touched_groups);
        let mut representative_updates = std::mem::take(&mut self.representative_updates);
        representative_updates.clear();
        for (agg_index, (op, column)) in agg_ops.iter().zip(accumulators.iter_mut()).enumerate() {
            let reader = agg_readers[agg_index].as_ref();
            let is_extremum = Some(agg_index) == extremum_aggregate;
            match op {
                ValueExpr::Star => {
                    for &group in group_indices {
                        match &mut column[group] {
                            Accumulator::Count(count) => *count += 1,
                            accumulator => accumulator.step(&Value::Integer(1)),
                        }
                    }
                }
                ValueExpr::Column(_) => {
                    let Some(reader) = reader else {
                        continue;
                    };
                    let direction = match column.first() {
                        Some(Accumulator::Min { collation, .. }) => {
                            Some((Ordering::Less, *collation))
                        }
                        Some(Accumulator::Max { collation, .. }) => {
                            Some((Ordering::Greater, *collation))
                        }
                        _ => None,
                    };
                    if let Some((direction, collation)) = direction
                        && column.len() <= group_indices.len().saturating_mul(4)
                    {
                        pending_best.resize(column.len(), None);
                        touched_groups.clear();
                        for (logical, &group) in group_indices.iter().enumerate() {
                            let value = reader.get(logical);
                            if value.is_null() {
                                continue;
                            }
                            let better = match pending_best[group] {
                                Some(index) => {
                                    compare_extreme(
                                        value,
                                        reader.get(index),
                                        collation,
                                        encoding,
                                    ) == direction
                                }
                                None => match &column[group] {
                                    Accumulator::Min { best, .. }
                                    | Accumulator::Max { best, .. } => {
                                        best.as_ref().is_none_or(|current| {
                                            compare_extreme(value, current, collation, encoding)
                                                == direction
                                        })
                                    }
                                    _ => continue,
                                },
                            };
                            if better {
                                if pending_best[group].is_none() {
                                    touched_groups.push(group);
                                }
                                pending_best[group] = Some(logical);
                            }
                        }
                        for &group in &touched_groups {
                            let Some(logical) = pending_best[group].take() else {
                                continue;
                            };
                            let value = reader.get(logical);
                            match &mut column[group] {
                                Accumulator::Min { best, .. } | Accumulator::Max { best, .. } => {
                                    *best = Some(value.clone());
                                }
                                _ => {}
                            }
                            if is_extremum {
                                representative_updates.push((group, logical));
                            }
                        }
                    } else if reader.identity {
                        for (logical, &group) in group_indices.iter().enumerate() {
                            let value = reader.column.get(logical).unwrap_or(&NULL_VALUE);
                            let improved = if is_extremum {
                                step_extremum(&mut column[group], value, encoding)
                            } else {
                                column[group].step(value);
                                false
                            };
                            if improved {
                                representative_updates.push((group, logical));
                            }
                        }
                    } else {
                        for (logical, (&group, &physical)) in group_indices
                            .iter()
                            .zip(reader.selection.iter())
                            .enumerate()
                        {
                            let value = reader
                                .column
                                .get(physical as usize)
                                .unwrap_or(&NULL_VALUE);
                            let improved = if is_extremum {
                                step_extremum(&mut column[group], value, encoding)
                            } else {
                                column[group].step(value);
                                false
                            };
                            if improved {
                                representative_updates.push((group, logical));
                            }
                        }
                    }
                }
                ValueExpr::ModConst(_, divisor) => {
                    let Some(reader) = reader else {
                        continue;
                    };
                    if reader.identity {
                        for (logical, &group) in group_indices.iter().enumerate() {
                            let raw = reader.column.get(logical).unwrap_or(&NULL_VALUE);
                            let value = eval_mod(raw, *divisor);
                            let improved = if is_extremum {
                                step_extremum(&mut column[group], &value, encoding)
                            } else {
                                column[group].step(&value);
                                false
                            };
                            if improved {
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
                            let value = eval_mod(raw, *divisor);
                            let improved = if is_extremum {
                                step_extremum(&mut column[group], &value, encoding)
                            } else {
                                column[group].step(&value);
                                false
                            };
                            if improved {
                                representative_updates.push((group, logical));
                            }
                        }
                    }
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
                    let accumulators =
                        new_accumulators(&self.aggregates, &self.agg_collations, Some(&context))?;
                    push_group(
                        &mut self.groups,
                        &mut self.accumulators,
                        Vec::new(),
                        accumulators,
                    );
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
                        &self.groups[group].key,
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
                    let accumulators =
                        new_accumulators(&self.aggregates, &self.agg_collations, Some(&context))?;
                    let group = push_group(
                        &mut self.groups,
                        &mut self.accumulators,
                        key_scratch.clone(),
                        accumulators,
                    );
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
                let accumulator = &mut column[index];
                if let Some(separator) = &spec.separator {
                    let separator = eval::eval(separator, &context)?;
                    accumulator.step_concat(&value, Some(&separator));
                } else if Some(agg_index) == extremum_aggregate {
                    if step_extremum(accumulator, &value, encoding) {
                        extremum_row = true;
                    }
                } else {
                    accumulator.step(&value);
                }
            }
            if extremum_row && key_width > 0 {
                self.groups[index].key = key_scratch.clone();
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
            let accumulators =
                new_accumulators(&self.aggregates, &self.agg_collations, Some(&context))?;
            push_group(
                &mut self.groups,
                &mut self.accumulators,
                Vec::new(),
                accumulators,
            );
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
                &self.groups[left].key,
                &self.groups[right].key,
                collations,
                self.encoding,
            )
        });
        let mut columns: Vec<Vec<Value>> = vec![Vec::with_capacity(group_count); width];
        let mut accumulators = self.accumulators;
        for group_index in order {
            let key = std::mem::take(&mut self.groups[group_index].key);
            for (slot, value) in columns.iter_mut().take(group_width).zip(key) {
                slot.push(value);
            }
            for (agg_index, accumulator_column) in accumulators.iter_mut().enumerate() {
                let accumulator =
                    std::mem::replace(&mut accumulator_column[group_index], Accumulator::Count(0));
                columns[group_width + agg_index].push(accumulator.finish()?);
            }
        }
        Ok(Batch::from_columns(columns))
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
        let mut aggregate = HashAggregate::new(
            group_by,
            aggregates,
            layout,
            collations,
            TextEncoding::Utf8,
        );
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
}
