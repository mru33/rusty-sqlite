//! Incremental aggregate accumulators.
//!
//! [`Accumulator`] is the single implementation of aggregate semantics: the
//! row-at-a-time path folds a slice of values through it, and the vectorized
//! hash aggregate feeds it one value at a time.

use std::cmp::Ordering;

use crate::{
    error::{Error, Result},
    exec::eval,
    exec::eval::functions::{decimal::DecimalSum, shell::Sha3Aggregate, zipfile::ZipfileAggregate},
    storage::record::{Affinity, Collation, Value},
};

/// The running state of one aggregate function.
#[derive(Debug, Clone)]
pub enum Accumulator {
    /// `count(...)`: number of non-NULL values.
    Count(i64),
    /// `sum(...)`.
    Sum(SumState),
    /// `total(...)`: like `sum`, but always REAL and never NULL.
    Total(SumState),
    /// `avg(...)`.
    Avg(SumState),
    /// `min(...)`.
    Min {
        /// Smallest value seen so far.
        best: Option<Value>,
        /// Collation used to compare text values.
        collation: Collation,
    },
    /// `max(...)`.
    Max {
        /// Largest value seen so far.
        best: Option<Value>,
        /// Collation used to compare text values.
        collation: Collation,
    },
    /// `group_concat(...)` and `string_agg(...)`.
    GroupConcat {
        /// Separator between values (`,` unless the second argument differs).
        separator: String,
        /// Rendered non-NULL values and the separators between them.
        parts: Vec<String>,
    },
    /// `median(...)` and the `percentile*()` family.
    Percentile(PercentileState),
    /// `json_group_array(...)`.
    JsonGroupArray(Vec<Value>),
    /// `json_group_object(...)`.
    JsonGroupObject(Vec<(Value, Value)>),
    /// `jsonb_group_array(...)`.
    JsonbGroupArray(Vec<Value>),
    /// `jsonb_group_object(...)`.
    JsonbGroupObject(Vec<(Value, Value)>),
    /// `geopoly_group_bbox(...)`.
    GeoGroupBbox(Option<[f32; 4]>),
    /// `decimal_sum(...)`.
    DecimalSum(DecimalSum),
    /// `sha3_agg(...)`; `None` until the first row is seen.
    Sha3Agg(Option<Sha3Aggregate>),
    /// `zipfile(...)`.
    Zipfile(ZipfileAggregate),
}

/// Which percentile-family function an accumulator implements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PercentileKind {
    /// `median(Y)`, equivalent to `percentile(Y, 50)`.
    Median,
    /// `percentile(Y, P)` with `P` from 0 to 100.
    Percent,
    /// `percentile_cont(Y, P)` with `P` from 0 to 1.
    Continuous,
    /// `percentile_disc(Y, P)` with `P` from 0 to 1.
    Discrete,
}

impl PercentileKind {
    /// The function name used in error messages.
    fn name(self) -> &'static str {
        match self {
            Self::Median => "median",
            Self::Percent => "percentile",
            Self::Continuous => "percentile_cont",
            Self::Discrete => "percentile_disc",
        }
    }

    /// The upper bound of the fraction argument.
    fn fraction_max(self) -> f64 {
        if self == Self::Percent { 100.0 } else { 1.0 }
    }
}

/// Running state for `median` and the `percentile*` family.
///
/// Mirrors SQLite's `Percentile` object: every non-NULL Y is kept as a double,
/// the fraction must be constant across rows (within 0.001) and errors are
/// reported when the aggregate finishes.
#[derive(Debug, Clone)]
pub struct PercentileState {
    kind: PercentileKind,
    /// Non-NULL Y values.
    values: Vec<f64>,
    /// The fraction from the first row that supplied one.
    fraction: Option<f64>,
    /// The first error, reported instead of a result.
    error: Option<String>,
}

impl PercentileState {
    fn new(kind: PercentileKind) -> Self {
        Self {
            kind,
            values: Vec::new(),
            fraction: if kind == PercentileKind::Median {
                Some(0.5)
            } else {
                None
            },
            error: None,
        }
    }

    fn fail(&mut self, message: String) {
        if self.error.is_none() {
            self.error = Some(message);
        }
    }

    /// Folds one Y value and (except for `median`) one P value.
    fn step(&mut self, value: &Value, fraction: Option<&Value>) {
        let kind = self.kind;
        if let Some(fraction) = fraction {
            let maximum = kind.fraction_max();
            // Like sqlite3_value_numeric_type: numeric text is accepted,
            // non-numeric text is not.
            let number = match fraction {
                Value::Integer(_) | Value::Real(_) => Some(fraction.clone()),
                Value::Text(_) => match fraction.apply_affinity(Affinity::Numeric) {
                    converted @ (Value::Integer(_) | Value::Real(_)) => Some(converted),
                    _ => None,
                },
                _ => None,
            };
            let percentage = number
                .as_ref()
                .and_then(crate::exec::eval::numeric)
                .map_or(0.0, |number| number.to_f64())
                / maximum;
            if number.is_none() || !(0.0..=1.0).contains(&percentage) {
                self.fail(format!(
                    "the fraction argument to {}() is not between 0.0 and {maximum:.1}",
                    kind.name()
                ));
                return;
            }
            match self.fraction {
                None => self.fraction = Some(percentage),
                Some(previous) => {
                    if (previous - percentage).abs() > 0.001 {
                        self.fail(format!(
                            "the fraction argument to {}() is not the same for all input rows",
                            kind.name()
                        ));
                        return;
                    }
                }
            }
        }
        match value {
            Value::Null => {}
            Value::Integer(integer) => self.push(*integer as f64),
            Value::Real(real) => self.push(*real),
            _ => self.fail(format!("input to {}() is not numeric", kind.name())),
        }
    }

    fn push(&mut self, value: f64) {
        if value.is_infinite() || value.is_nan() {
            self.fail(format!("Inf input to {}()", self.kind.name()));
        } else {
            self.values.push(value);
        }
    }

    // The exact comparison on `index` mirrors SQLite's `ix==(double)i1`.
    #[allow(clippy::float_cmp)]
    fn finish(mut self) -> Result<Value> {
        if let Some(error) = self.error {
            return Err(Error::Message(error));
        }
        if self.values.is_empty() {
            return Ok(Value::Null);
        }
        self.values.sort_by(f64::total_cmp);
        let fraction = self.fraction.unwrap_or(0.0);
        let index = fraction * (self.values.len() - 1) as f64;
        let lower = index as usize;
        let value = if self.kind == PercentileKind::Discrete
            || index == lower as f64
            || lower + 1 >= self.values.len()
        {
            self.values[lower]
        } else {
            let weight = index - lower as f64;
            (1.0 - weight) * self.values[lower] + weight * self.values[lower + 1]
        };
        Ok(Value::Real(value))
    }
}

/// Running state of `sum`, `avg` and `total`, mirroring SQLite's `SumCtx`.
///
/// The integer total stays exact until a floating point value arrives (or it
/// overflows); the real total uses Kahan-Babuska-Neumaier compensated
/// summation so it matches SQLite bit for bit.
#[derive(Debug, Clone, Default)]
pub struct SumState {
    /// Compensated floating point total.
    real_sum: f64,
    /// Error term compensating `real_sum`.
    real_err: f64,
    /// Exact integer total while no floating point value has arrived.
    integer_sum: i64,
    /// Number of non-NULL values seen.
    count: i64,
    /// Whether a floating point value has arrived.
    approx: bool,
    /// Whether the integer total overflowed and no real has arrived since.
    overflow: bool,
}

/// Integers at or beyond this magnitude lose precision as doubles, so
/// SQLite splits them before adding them to the compensated total.
const BIG_INT: i64 = 4_503_599_627_370_496; // 2^52

impl SumState {
    /// Fast step for dense aggregate loops: handles NULL, INTEGER and REAL
    /// inline and leaves TEXT/BLOB to the full conversion path.
    #[inline(always)]
    pub(crate) fn step_fast(&mut self, value: &Value) {
        match value {
            Value::Integer(integer) if !self.approx => {
                if let Some(sum) = self.integer_sum.checked_add(*integer) {
                    self.count += 1;
                    self.integer_sum = sum;
                } else {
                    self.step_integer(*integer);
                }
            }
            Value::Integer(integer) => self.step_integer(*integer),
            Value::Null => {}
            Value::Real(real) => self.step_real(*real),
            _ => self.step(value),
        }
    }

    /// Fast step for an integer read directly from a raw record field.
    ///
    /// Equivalent to `step_fast(&Value::Integer(integer))` without building
    /// the intermediate value.
    #[inline(always)]
    pub(crate) fn step_integer_fast(&mut self, integer: i64) {
        if !self.approx
            && let Some(sum) = self.integer_sum.checked_add(integer)
        {
            self.count += 1;
            self.integer_sum = sum;
            return;
        }
        self.step_integer(integer);
    }

    /// Folds a dense slice of values, keeping the integer fast path in
    /// locals while the input stays integral.
    #[inline]
    pub(crate) fn fold_values(&mut self, values: &[Value]) {
        let mut start = 0;
        if !self.approx {
            let mut integer_sum = self.integer_sum;
            let mut count = self.count;
            while let Some(Value::Integer(integer)) = values.get(start) {
                let Some(sum) = integer_sum.checked_add(*integer) else {
                    break;
                };
                integer_sum = sum;
                count += 1;
                start += 1;
            }
            self.integer_sum = integer_sum;
            self.count = count;
        }
        for value in &values[start..] {
            self.step_fast(value);
        }
    }

    #[inline]
    pub(crate) fn step(&mut self, value: &Value) {
        match value {
            Value::Null => {}
            Value::Integer(integer) => self.step_integer(*integer),
            Value::Real(real) => self.step_real(*real),
            // Like `sqlite3_value_numeric_type()`: text is converted to a
            // number only when it is fully numeric, and the literal form
            // decides the type (exponent or decimal point => REAL), unlike
            // NUMERIC column affinity which normalizes exact reals to ints.
            // Non-fully-numeric text stays TEXT-typed for the purpose of
            // sum's integer/real choice, so it follows the real path with
            // prefix numeric conversion (e.g. '123abc' -> 123.0 real).
            Value::Text(text) => match crate::storage::record::parse_full_number(text) {
                Some(Value::Integer(integer)) => self.step_integer(integer),
                Some(other) => {
                    self.step_real(eval::numeric(&other).map_or(0.0, |number| number.to_f64()));
                }
                None => {
                    self.step_real(eval::numeric(value).map_or(0.0, |number| number.to_f64()));
                }
            },
            Value::Blob(_) => {
                self.step_real(eval::numeric(value).map_or(0.0, |number| number.to_f64()));
            }
        }
    }

    #[inline]
    fn step_integer(&mut self, integer: i64) {
        self.count += 1;
        if self.approx {
            self.kahan_step_int64(integer);
            if self.overflow {
                self.integer_sum = self.integer_sum.wrapping_add(integer);
            }
        } else if let Some(sum) = self.integer_sum.checked_add(integer) {
            self.integer_sum = sum;
        } else {
            self.overflow = true;
            self.approx = true;
            self.kahan_init(self.integer_sum);
            self.kahan_step_int64(integer);
            self.integer_sum = self.integer_sum.wrapping_add(integer);
        }
    }

    #[inline]
    fn step_real(&mut self, real: f64) {
        self.count += 1;
        if self.approx {
            // A real value resets the overflow flag: the total is now a
            // double, so an earlier integer overflow is no longer fatal.
            self.overflow = false;
        } else {
            self.kahan_init(self.integer_sum);
            self.approx = true;
        }
        self.kahan_step(real);
    }

    /// One Kahan-Babuska-Neumaier step, verbatim from SQLite's `sumStep`.
    #[inline]
    fn kahan_step(&mut self, addend: f64) {
        let sum = self.real_sum;
        let total = sum + addend;
        if sum.abs() > addend.abs() {
            self.real_err += (sum - total) + addend;
        } else {
            self.real_err += (addend - total) + sum;
        }
        self.real_sum = total;
    }

    #[inline]
    fn kahan_init(&mut self, integer: i64) {
        if integer <= -BIG_INT || integer >= BIG_INT {
            let small = integer % 16384;
            self.real_sum = (integer - small) as f64;
            self.real_err = small as f64;
        } else {
            self.real_sum = integer as f64;
            self.real_err = 0.0;
        }
    }

    #[inline]
    fn kahan_step_int64(&mut self, integer: i64) {
        if integer <= -BIG_INT || integer >= BIG_INT {
            let small = integer % 16384;
            let big = integer - small;
            self.kahan_step(big as f64);
            self.kahan_step(small as f64);
        } else {
            self.kahan_step(integer as f64);
        }
    }

    /// The compensated real total, guarding a non-finite error term.
    #[inline]
    fn real_total(&self) -> f64 {
        if self.real_err.is_finite() {
            self.real_sum + self.real_err
        } else {
            self.real_sum
        }
    }

    #[inline]
    fn real_result(value: f64) -> Value {
        // SQLite's sqlite3_result_double() stores NULL for NaN (for example
        // SUM over +Inf and -Inf).
        if value.is_nan() {
            Value::Null
        } else {
            Value::Real(value)
        }
    }

    pub(crate) fn finish_sum(self) -> Result<Value> {
        if self.count == 0 {
            return Ok(Value::Null);
        }
        if self.approx {
            if self.overflow {
                return Err(Error::Message("integer overflow".to_owned()));
            }
            Ok(Self::real_result(self.real_total()))
        } else {
            Ok(Value::Integer(self.integer_sum))
        }
    }

    pub(crate) fn finish_avg(self) -> Value {
        if self.count == 0 {
            return Value::Null;
        }
        let total = if self.approx {
            self.real_total()
        } else {
            self.integer_sum as f64
        };
        Self::real_result(total / self.count as f64)
    }

    pub(crate) fn finish_total(self) -> Value {
        let total = if self.approx {
            self.real_total()
        } else {
            self.integer_sum as f64
        };
        Self::real_result(total)
    }
}

impl Accumulator {
    /// Creates the accumulator for an aggregate function.
    ///
    /// `separator` is only used by `group_concat`.
    pub fn new(name: &str, separator: Option<String>) -> Result<Self> {
        Ok(match name.to_ascii_lowercase().as_str() {
            "count" => Self::Count(0),
            "sum" => Self::Sum(SumState::default()),
            "total" => Self::Total(SumState::default()),
            "avg" => Self::Avg(SumState::default()),
            "min" => Self::Min {
                best: None,
                collation: Collation::default(),
            },
            "max" => Self::Max {
                best: None,
                collation: Collation::default(),
            },
            "group_concat" | "string_agg" => Self::GroupConcat {
                separator: separator.unwrap_or_else(|| ",".to_owned()),
                parts: Vec::new(),
            },
            "median" => Self::Percentile(PercentileState::new(PercentileKind::Median)),
            "percentile" => Self::Percentile(PercentileState::new(PercentileKind::Percent)),
            "percentile_cont" => Self::Percentile(PercentileState::new(PercentileKind::Continuous)),
            "percentile_disc" => Self::Percentile(PercentileState::new(PercentileKind::Discrete)),
            "json_group_array" => Self::JsonGroupArray(Vec::new()),
            "json_group_object" => Self::JsonGroupObject(Vec::new()),
            "jsonb_group_array" => Self::JsonbGroupArray(Vec::new()),
            "jsonb_group_object" => Self::JsonbGroupObject(Vec::new()),
            "geopoly_group_bbox" => Self::GeoGroupBbox(None),
            "decimal_sum" => Self::DecimalSum(DecimalSum::new()),
            "sha3_agg" => Self::Sha3Agg(None),
            "zipfile" => Self::Zipfile(ZipfileAggregate::new()),
            _ => return Err(Error::Function(name.to_owned())),
        })
    }

    /// Sets the collation `min`/`max` use to compare text values.
    #[must_use]
    pub fn with_collation(mut self, collation: Collation) -> Self {
        match &mut self {
            Self::Min {
                collation: current, ..
            }
            | Self::Max {
                collation: current, ..
            } => *current = collation,
            _ => {}
        }
        self
    }

    /// Folds one argument value into the state.
    pub fn step(&mut self, value: &Value) {
        match self {
            Self::Count(count) => {
                if !value.is_null() {
                    *count += 1;
                }
            }
            Self::Sum(state) | Self::Total(state) | Self::Avg(state) => state.step(value),
            Self::Min { best, collation } => {
                if !value.is_null()
                    && best.as_ref().is_none_or(|current| {
                        value.sort_cmp_with(current, *collation) == Ordering::Less
                    })
                {
                    *best = Some(value.clone());
                }
            }
            Self::Max { best, collation } => {
                if !value.is_null()
                    && best.as_ref().is_none_or(|current| {
                        value.sort_cmp_with(current, *collation) == Ordering::Greater
                    })
                {
                    *best = Some(value.clone());
                }
            }
            Self::GroupConcat { separator, parts } => {
                if !value.is_null() {
                    if !parts.is_empty() {
                        parts.push(separator.clone());
                    }
                    parts.push(value.to_cli_string());
                }
            }
            Self::Percentile(state) => state.step(value, None),
            Self::JsonGroupArray(items) | Self::JsonbGroupArray(items) => {
                items.push(value.clone());
            }
            Self::GeoGroupBbox(current) => {
                if let Some(poly) = crate::exec::eval::functions::geopoly::polygon(value) {
                    let next = poly.bbox_coords();
                    match current {
                        None => *current = Some(next),
                        Some(current) => {
                            current[0] = current[0].min(next[0]);
                            current[1] = current[1].max(next[1]);
                            current[2] = current[2].min(next[2]);
                            current[3] = current[3].max(next[3]);
                        }
                    }
                }
            }
            Self::DecimalSum(state) => state.step(value),
            Self::Sha3Agg(state) => {
                if state.is_none() {
                    *state = Some(Sha3Aggregate::new(256));
                }
                if let Some(hash) = state.as_mut() {
                    hash.step(value);
                }
            }
            // `zipfile` uses step_values(); `json_group_object` needs a key
            // and a value, and its arity is checked before construction.
            Self::Zipfile(_) | Self::JsonGroupObject(_) | Self::JsonbGroupObject(_) => {}
        }
    }

    /// Folds one two-argument aggregate row into the state.
    ///
    /// The second value is the separator for `group_concat`/`string_agg`, the
    /// fraction for the percentile family and the key for `json_group_object`.
    pub fn step_pair(&mut self, first: &Value, second: &Value) {
        match self {
            Self::GroupConcat { parts, .. } => {
                if first.is_null() {
                    return;
                }
                if !parts.is_empty() {
                    parts.push(second.to_cli_string());
                }
                parts.push(first.to_cli_string());
            }
            Self::Percentile(state) => state.step(first, Some(second)),
            Self::JsonGroupObject(pairs) if !first.is_null() => {
                pairs.push((first.clone(), second.clone()));
            }
            Self::JsonbGroupObject(pairs) if !first.is_null() => {
                pairs.push((first.clone(), second.clone()));
            }
            Self::Sha3Agg(state) => {
                if state.is_none() {
                    let size = crate::exec::eval::functions::shell::sha3_agg_size(Some(second));
                    *state = Some(Sha3Aggregate::new(size));
                }
                if let Some(hash) = state.as_mut() {
                    hash.step(first);
                }
            }
            _ => {}
        }
    }

    /// Folds one `group_concat` value with the separator evaluated for the
    /// same row, as SQLite does: the separator in front of each value after
    /// the first is that row's second argument (a NULL separator appends
    /// nothing). `None` falls back to the constructor's separator.
    pub fn step_concat(&mut self, value: &Value, separator: Option<&Value>) {
        let Self::GroupConcat {
            separator: stored,
            parts,
        } = self
        else {
            return;
        };
        if value.is_null() {
            return;
        }
        if !parts.is_empty() {
            match separator {
                Some(separator) => parts.push(separator.to_cli_string()),
                None => parts.push(stored.clone()),
            }
        }
        parts.push(value.to_cli_string());
    }

    /// Folds a full argument tuple into aggregates that take several
    /// arguments (`zipfile`).
    pub fn step_values(&mut self, values: &[Value]) {
        if let Self::Zipfile(state) = self {
            state.step(values);
        }
    }

    /// Produces the aggregate result.
    pub fn finish(self) -> Result<Value> {
        Ok(match self {
            Self::Count(count) => Value::Integer(count),
            Self::Sum(state) => state.finish_sum()?,
            Self::Total(state) => state.finish_total(),
            Self::Avg(state) => state.finish_avg(),
            Self::Min { best, .. } | Self::Max { best, .. } => best.unwrap_or(Value::Null),
            Self::GroupConcat { parts, .. } => {
                if parts.is_empty() {
                    Value::Null
                } else {
                    Value::Text(parts.concat())
                }
            }
            Self::Percentile(state) => state.finish()?,
            Self::JsonGroupArray(items) => crate::exec::eval::functions::json::group_array(&items)?,
            Self::JsonGroupObject(pairs) => {
                crate::exec::eval::functions::json::group_object(&pairs)?
            }
            Self::JsonbGroupArray(items) => {
                crate::exec::eval::functions::jsonb::group_array(&items)?
            }
            Self::JsonbGroupObject(pairs) => {
                crate::exec::eval::functions::jsonb::group_object(&pairs)?
            }
            Self::GeoGroupBbox(bbox) => match bbox {
                Some(coords) => {
                    Value::Blob(crate::exec::eval::functions::geopoly::bbox_blob(coords))
                }
                None => Value::Null,
            },
            Self::DecimalSum(state) => state.finish(),
            Self::Sha3Agg(state) => state.map_or(Value::Null, Sha3Aggregate::finish),
            Self::Zipfile(state) => state.finish()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Small deterministic generator so the property test needs no crates.
    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            self.0
        }

        fn value(&mut self) -> Value {
            match self.next() % 7 {
                0 => Value::Null,
                1 => Value::Integer((self.next() % 200) as i64 - 100),
                2 => Value::Real(((self.next() % 200) as f64 - 100.0) / 4.0),
                3 => Value::Text(format!("t{}", self.next() % 5)),
                4 => Value::Text(format!("{}", self.next() % 50)),
                5 => Value::Integer(self.next() as i64),
                _ => Value::Blob(vec![(self.next() % 4) as u8]),
            }
        }
    }

    fn fold(name: &str, values: &[Value]) -> Result<Value> {
        let mut accumulator = Accumulator::new(name, None)?;
        for value in values {
            accumulator.step(value);
        }
        accumulator.finish()
    }

    /// Folds two-argument aggregate rows.
    fn fold_pair(name: &str, pairs: &[(Value, Value)]) -> Result<Value> {
        let mut accumulator = Accumulator::new(name, None)?;
        for (first, second) in pairs {
            accumulator.step_pair(first, second);
        }
        accumulator.finish()
    }

    fn fold_collated(name: &str, values: &[Value], collation: Collation) -> Result<Value> {
        let mut accumulator = Accumulator::new(name, None)?.with_collation(collation);
        for value in values {
            accumulator.step(value);
        }
        accumulator.finish()
    }

    fn expected_count(values: &[Value]) -> Value {
        Value::Integer(values.iter().filter(|value| !value.is_null()).count() as i64)
    }

    fn expected_min_max(values: &[Value], min: bool) -> Value {
        let mut best: Option<&Value> = None;
        for value in values.iter().filter(|value| !value.is_null()) {
            best = Some(match best {
                None => value,
                Some(current) => {
                    let ordering = value.sort_cmp(current);
                    let replace = if min {
                        ordering == Ordering::Less
                    } else {
                        ordering == Ordering::Greater
                    };
                    if replace { value } else { current }
                }
            });
        }
        best.cloned().unwrap_or(Value::Null)
    }

    fn expected_avg(values: &[Value]) -> Value {
        let mut sum = 0.0;
        let mut count = 0u32;
        for value in values.iter().filter(|value| !value.is_null()) {
            sum += eval::numeric(value).map_or(0.0, |number| number.to_f64());
            count += 1;
        }
        if count == 0 {
            Value::Null
        } else {
            Value::Real(sum / f64::from(count))
        }
    }

    #[test]
    fn count_skips_nulls() {
        let values = [Value::Integer(1), Value::Null, Value::Text("x".into())];
        assert_eq!(fold("count", &values).unwrap(), Value::Integer(2));
    }

    #[test]
    fn empty_aggregates() {
        assert_eq!(fold("count", &[]).unwrap(), Value::Integer(0));
        assert_eq!(fold("sum", &[]).unwrap(), Value::Null);
        assert_eq!(fold("total", &[]).unwrap(), Value::Real(0.0));
        assert_eq!(fold("avg", &[]).unwrap(), Value::Null);
        assert_eq!(fold("min", &[]).unwrap(), Value::Null);
        assert_eq!(fold("group_concat", &[]).unwrap(), Value::Null);
    }

    #[test]
    fn sum_types() {
        assert_eq!(
            fold("sum", &[Value::Integer(1), Value::Integer(2)]).unwrap(),
            Value::Integer(3)
        );
        assert_eq!(
            fold("sum", &[Value::Integer(1), Value::Real(2.5)]).unwrap(),
            Value::Real(3.5)
        );
        // An integral REAL is still a real input: sum stays REAL.
        assert_eq!(fold("sum", &[Value::Real(2.0)]).unwrap(), Value::Real(2.0));
        assert_eq!(
            fold("total", &[Value::Integer(1)]).unwrap(),
            Value::Real(1.0)
        );
    }

    #[test]
    fn sum_overflow_is_an_error() {
        assert!(fold("sum", &[Value::Integer(i64::MAX), Value::Integer(1)]).is_err());
    }

    #[test]
    fn sum_overflow_before_a_real_is_not_an_error() {
        let values = [
            Value::Integer(i64::MAX),
            Value::Integer(1),
            Value::Real(1.0),
        ];
        assert_eq!(
            fold("sum", &values).unwrap(),
            Value::Real(9_223_372_036_854_775_808.0)
        );
    }

    #[test]
    fn sum_overflow_is_still_an_error_after_more_integers() {
        let values = [
            Value::Integer(i64::MAX),
            Value::Integer(1),
            Value::Integer(1),
        ];
        assert!(fold("sum", &values).is_err());
    }

    #[test]
    fn sum_is_compensated() {
        let values = [Value::Real(1e16), Value::Real(1.0), Value::Real(-1e16)];
        assert_eq!(fold("sum", &values).unwrap(), Value::Real(1.0));
        assert_eq!(fold("total", &values).unwrap(), Value::Real(1.0));
    }

    #[test]
    fn avg_of_large_integers_is_exact() {
        // 2^53 + 1 is not representable as a double; the exact integer total
        // must be divided, not an incrementally rounded double sum.
        let values = [Value::Integer(9_007_199_254_740_993), Value::Integer(1)];
        assert_eq!(
            fold("avg", &values).unwrap(),
            Value::Real(4_503_599_627_370_497.0)
        );
    }

    #[test]
    fn min_max_honour_collation() {
        let values = [Value::Text("B".into()), Value::Text("a".into())];
        assert_eq!(
            fold_collated("min", &values, Collation::NoCase).unwrap(),
            Value::Text("a".into())
        );
        assert_eq!(
            fold_collated("max", &values, Collation::NoCase).unwrap(),
            Value::Text("B".into())
        );
        // Ties keep the first value, like SQLite's strict comparison.
        let ties = [Value::Text("a".into()), Value::Text("A".into())];
        assert_eq!(
            fold_collated("min", &ties, Collation::NoCase).unwrap(),
            Value::Text("a".into())
        );
        assert_eq!(
            fold_collated("max", &ties, Collation::NoCase).unwrap(),
            Value::Text("a".into())
        );
    }

    #[test]
    fn group_concat_uses_separator() {
        let mut accumulator = Accumulator::new("group_concat", Some(";".to_owned())).unwrap();
        for value in [Value::Text("a".into()), Value::Null, Value::Integer(2)] {
            accumulator.step(&value);
        }
        assert_eq!(accumulator.finish().unwrap(), Value::Text("a;2".into()));
    }

    #[test]
    fn group_concat_per_row_separator() {
        let mut accumulator = Accumulator::new("group_concat", None).unwrap();
        let rows = [
            (Value::Text("a".into()), Value::Text("-".into())),
            (Value::Text("b".into()), Value::Null),
            (Value::Text("c".into()), Value::Text("+".into())),
        ];
        for (value, separator) in &rows {
            accumulator.step_pair(value, separator);
        }
        assert_eq!(accumulator.finish().unwrap(), Value::Text("ab+c".into()));
    }

    #[test]
    fn string_agg_is_group_concat() {
        let pairs = [
            (Value::Text("a".into()), Value::Text("-".into())),
            (Value::Null, Value::Text("+".into())),
            (Value::Text("b".into()), Value::Text("+".into())),
        ];
        assert_eq!(
            fold_pair("string_agg", &pairs).unwrap(),
            Value::Text("a+b".into())
        );
    }

    #[test]
    fn percentile_results() {
        let values = [
            Value::Integer(1),
            Value::Integer(2),
            Value::Integer(3),
            Value::Integer(4),
        ];
        // median of an even count is the mean of the middle pair
        assert_eq!(fold("median", &values).unwrap(), Value::Real(2.5));
        let odd = &values[..3];
        assert_eq!(fold("median", odd).unwrap(), Value::Real(2.0));
        // percentile takes 0..100, the cont/disc forms take 0..1
        let pairs = |fraction: f64| {
            values
                .iter()
                .map(|value| (value.clone(), Value::Real(fraction)))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            fold_pair("percentile", &pairs(50.0)).unwrap(),
            Value::Real(2.5)
        );
        assert_eq!(
            fold_pair("percentile_cont", &pairs(0.25)).unwrap(),
            Value::Real(1.75)
        );
        assert_eq!(
            fold_pair("percentile_disc", &pairs(0.25)).unwrap(),
            Value::Real(1.0)
        );
        // empty input is NULL
        assert_eq!(fold_pair("percentile", &[]).unwrap(), Value::Null);
    }

    #[test]
    fn percentile_errors() {
        let text = Value::Text("abc".into());
        assert_eq!(
            fold("median", &[text]).unwrap_err().to_string(),
            "input to median() is not numeric"
        );
        let out_of_range = [(Value::Integer(1), Value::Real(101.0))];
        assert_eq!(
            fold_pair("percentile", &out_of_range)
                .unwrap_err()
                .to_string(),
            "the fraction argument to percentile() is not between 0.0 and 100.0"
        );
        let mismatched = [
            (Value::Integer(1), Value::Real(50.0)),
            (Value::Integer(2), Value::Real(60.0)),
        ];
        assert_eq!(
            fold_pair("percentile", &mismatched)
                .unwrap_err()
                .to_string(),
            "the fraction argument to percentile() is not the same for all input rows"
        );
        let infinity = [(Value::Real(f64::INFINITY), Value::Real(0.5))];
        assert_eq!(
            fold_pair("percentile_cont", &infinity)
                .unwrap_err()
                .to_string(),
            "Inf input to percentile_cont()"
        );
    }

    #[test]
    fn json_group_aggregates() {
        let items = [
            Value::Integer(1),
            Value::Text("a".into()),
            Value::Null,
            Value::Real(2.5),
        ];
        assert_eq!(
            fold("json_group_array", &items).unwrap(),
            Value::Text("[1,\"a\",null,2.5]".into())
        );
        assert_eq!(
            fold("json_group_array", &[]).unwrap(),
            Value::Text("[]".into())
        );
        let pairs = [
            (Value::Text("a".into()), Value::Integer(1)),
            (Value::Null, Value::Integer(2)),
            (Value::Text("a".into()), Value::Text("x".into())),
        ];
        assert_eq!(
            fold_pair("json_group_object", &pairs).unwrap(),
            Value::Text("{\"a\":1,\"a\":\"x\"}".into())
        );
        assert_eq!(
            fold_pair("json_group_object", &[]).unwrap(),
            Value::Text("{}".into())
        );
    }

    #[test]
    fn jsonb_group_aggregates() {
        // Expected bytes were taken from SQLite 3.55.0.
        let items = [
            Value::Integer(1),
            Value::Text("a".into()),
            Value::Null,
            Value::Real(2.5),
        ];
        assert_eq!(
            fold("jsonb_group_array", &items).unwrap(),
            Value::Blob(vec![
                0x9B, 0x13, 0x31, 0x17, 0x61, 0x00, 0x35, 0x32, 0x2E, 0x35
            ])
        );
        assert_eq!(
            fold("jsonb_group_array", &[]).unwrap(),
            Value::Blob(vec![0x0B])
        );
        let pairs = [
            (Value::Text("a".into()), Value::Integer(1)),
            (Value::Text("b".into()), Value::Text("x".into())),
        ];
        assert_eq!(
            fold_pair("jsonb_group_object", &pairs).unwrap(),
            Value::Blob(vec![0x8C, 0x17, 0x61, 0x13, 0x31, 0x17, 0x62, 0x17, 0x78])
        );
        assert_eq!(
            fold_pair("jsonb_group_object", &[]).unwrap(),
            Value::Blob(vec![0x0C])
        );
    }

    #[test]
    fn accumulator_matches_naive_aggregates() {
        let mut rng = Lcg(0x5eed);
        for _ in 0..40 {
            let values: Vec<Value> = (0..(rng.next() % 30)).map(|_| rng.value()).collect();
            assert_eq!(fold("count", &values).unwrap(), expected_count(&values));
            assert_eq!(
                fold("min", &values).unwrap(),
                expected_min_max(&values, true)
            );
            assert_eq!(
                fold("max", &values).unwrap(),
                expected_min_max(&values, false)
            );
            match fold("avg", &values).unwrap() {
                Value::Null => assert_eq!(expected_avg(&values), Value::Null),
                Value::Real(avg) => match expected_avg(&values) {
                    Value::Real(expected) => {
                        // Exact averaging can differ from a naive double sum
                        // by a rounding step.
                        assert!(
                            (avg - expected).abs() <= 1e-12 * expected.abs().max(1.0),
                            "{avg} vs {expected}"
                        );
                    }
                    other => panic!("unexpected {other:?}"),
                },
                other => panic!("unexpected {other:?}"),
            }
        }
    }
}
