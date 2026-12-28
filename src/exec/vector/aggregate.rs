//! Hash aggregation over batches.

use std::{cmp::Ordering, collections::HashMap};

use crate::{
    error::{Error, Result},
    exec::{
        accumulator::Accumulator,
        batch::Batch,
        eval::{self, RowContext},
        executor::{compare_values_with, values_equal_with},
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
        ValueExpr::ModConst(column, divisor) => {
            eval_mod(cell(batch, *column, logical), *divisor)
        }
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
                Ok(accumulator
                    .with_collation(collations.get(index).copied().unwrap_or_default()))
            } else {
                Ok(accumulator)
            }
        })
        .collect()
}

struct Group {
    key: Vec<Value>,
    accumulators: Vec<Accumulator>,
}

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
    layout: ColumnLayout,
    /// Whether any expression needs a materialized row and evaluation context.
    needs_row_values: bool,
    groups: Vec<Group>,
    buckets: HashMap<u64, Vec<usize>>,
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
        let needs_row_values = key_ops
            .iter()
            .chain(&agg_ops)
            .any(|op| matches!(op, ValueExpr::General(_)))
            || aggregates.iter().any(|spec| spec.separator.is_some());
        Self {
            key_ops,
            key_collations,
            encoding,
            aggregates,
            agg_ops,
            agg_collations,
            layout,
            needs_row_values,
            groups: Vec::new(),
            buckets: HashMap::new(),
        }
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
        let key_width = self.key_ops.len();
        let mut key_scratch: Vec<Value> = Vec::with_capacity(key_width);
        for logical in 0..batch.len() {
            let index = if key_width == 0 {
                if self.groups.is_empty() {
                    let accumulators =
                        new_accumulators(&self.aggregates, &self.agg_collations, None)?;
                    self.groups.push(Group {
                        key: Vec::new(),
                        accumulators,
                    });
                }
                0
            } else if key_width == 1 {
                let owned_key;
                let key_ref: &Value = match &self.key_ops[0] {
                    ValueExpr::Column(column) => cell(batch, *column, logical),
                    ValueExpr::ModConst(column, divisor) => {
                        owned_key = eval_mod(cell(batch, *column, logical), *divisor);
                        &owned_key
                    }
                    _ => unreachable!("fast path has no general key expressions"),
                };
                let collation = self.key_collations[0];
                let hash = hash_value(HASH_SEED, key_ref, collation);
                let existing = self.buckets.get(&hash).and_then(|candidates| {
                    candidates.iter().copied().find(|&group| {
                        self.groups[group].key[0].sort_cmp_with_encoding(
                            key_ref,
                            collation,
                            self.encoding,
                        ) == Ordering::Equal
                    })
                });
                if let Some(group) = existing {
                    group
                } else {
                    let accumulators =
                        new_accumulators(&self.aggregates, &self.agg_collations, None)?;
                    let group = self.groups.len();
                    self.groups.push(Group {
                        key: vec![key_ref.clone()],
                        accumulators,
                    });
                    self.buckets.entry(hash).or_default().push(group);
                    group
                }
            } else {
                key_scratch.clear();
                for op in &self.key_ops {
                    match op {
                        ValueExpr::Column(column) => {
                            key_scratch.push(cell(batch, *column, logical).clone());
                        }
                        ValueExpr::ModConst(column, divisor) => {
                            key_scratch.push(eval_mod(cell(batch, *column, logical), *divisor));
                        }
                        _ => unreachable!("fast path has no general key expressions"),
                    }
                }
                let mut hash = HASH_SEED;
                for (key_index, value) in key_scratch.iter().enumerate() {
                    hash = hash_value(hash, value, self.key_collations[key_index]);
                }
                let existing = self.buckets.get(&hash).and_then(|candidates| {
                    candidates.iter().copied().find(|&group| {
                        values_equal_with(
                            &self.groups[group].key,
                            &key_scratch,
                            &self.key_collations,
                            self.encoding,
                        )
                    })
                });
                if let Some(group) = existing {
                    group
                } else {
                    let accumulators =
                        new_accumulators(&self.aggregates, &self.agg_collations, None)?;
                    let group = self.groups.len();
                    self.groups.push(Group {
                        key: key_scratch.clone(),
                        accumulators,
                    });
                    self.buckets.entry(hash).or_default().push(group);
                    group
                }
            };
            for (agg_index, accumulator) in
                self.groups[index].accumulators.iter_mut().enumerate()
            {
                match &self.agg_ops[agg_index] {
                    ValueExpr::Star => {
                        if let Accumulator::Count(count) = accumulator {
                            *count += 1;
                        } else {
                            accumulator.step(&Value::Integer(1));
                        }
                    }
                    ValueExpr::Column(column) => {
                        accumulator.step(cell(batch, *column, logical));
                    }
                    ValueExpr::ModConst(column, divisor) => {
                        let value = eval_mod(cell(batch, *column, logical), *divisor);
                        accumulator.step(&value);
                    }
                    ValueExpr::General(_) => {
                        unreachable!("fast path has no general aggregate expressions");
                    }
                }
            }
        }
        Ok(())
    }

    /// General path: materializes each row and evaluates expressions through
    /// the expression evaluator.
    fn push_general(&mut self, batch: &Batch) -> Result<()> {
        let key_width = self.key_ops.len();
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
                    self.groups.push(Group {
                        key: Vec::new(),
                        accumulators,
                    });
                }
                0
            } else {
                let mut hash = HASH_SEED;
                for (key_index, value) in key_scratch.iter().enumerate() {
                    hash = hash_value(hash, value, self.key_collations[key_index]);
                }
                let existing = self.buckets.get(&hash).and_then(|candidates| {
                    candidates.iter().copied().find(|&group| {
                        values_equal_with(
                            &self.groups[group].key,
                            &key_scratch,
                            &self.key_collations,
                            self.encoding,
                        )
                    })
                });
                if let Some(group) = existing {
                    group
                } else {
                    let accumulators =
                        new_accumulators(&self.aggregates, &self.agg_collations, Some(&context))?;
                    let group = self.groups.len();
                    self.groups.push(Group {
                        key: key_scratch.clone(),
                        accumulators,
                    });
                    self.buckets.entry(hash).or_default().push(group);
                    group
                }
            };
            for (agg_index, accumulator) in
                self.groups[index].accumulators.iter_mut().enumerate()
            {
                let spec = &self.aggregates[agg_index];
                let op = &self.agg_ops[agg_index];
                let value = eval_op(op, batch, logical, &context)?;
                if let Some(separator) = &spec.separator {
                    let separator = eval::eval(separator, &context)?;
                    accumulator.step_concat(&value, Some(&separator));
                } else {
                    accumulator.step(&value);
                }
            }
        }
        Ok(())
    }

    /// Produces the grouped batch: group keys then aggregate results.
    ///
    /// Without GROUP BY an empty input still yields one row (the aggregates'
    /// empty results); with GROUP BY it yields none.
    pub fn finish(self) -> Result<Batch> {
        let width = self.output_width();
        let group_width = self.key_ops.len();
        let empty_accs = if group_width == 0 && self.groups.is_empty() {
            let values: Vec<Value> = Vec::new();
            let table = self.layout.table_row(&values);
            let context = RowContext::with_encoding(std::slice::from_ref(&table), self.encoding);
            Some(new_accumulators(
                &self.aggregates,
                &self.agg_collations,
                Some(&context),
            )?)
        } else {
            None
        };
        let mut groups = self.groups;
        if let Some(accumulators) = empty_accs {
            groups.push(Group {
                key: Vec::new(),
                accumulators,
            });
        }
        if groups.is_empty() {
            return Ok(Batch::from_columns(vec![Vec::new(); width]));
        }
        // The scalar path sorts groups by key; the vector path must match.
        let collations = &self.key_collations;
        groups.sort_by(|left, right| {
            compare_values_with(&left.key, &right.key, collations, self.encoding)
        });
        let mut columns: Vec<Vec<Value>> = vec![Vec::with_capacity(groups.len()); width];
        for group in groups {
            for (slot, value) in columns.iter_mut().zip(group.key) {
                slot.push(value);
            }
            for (slot, accumulator) in columns.iter_mut().skip(group_width).zip(group.accumulators)
            {
                slot.push(accumulator.finish()?);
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
