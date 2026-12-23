//! Incremental aggregate accumulators.
//!
//! [`Accumulator`] is the single implementation of aggregate semantics: the
//! row-at-a-time path folds a slice of values through it, and the vectorized
//! hash aggregate feeds it one value at a time.

use std::cmp::Ordering;

use crate::{
    error::{Error, Result},
    exec::eval,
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
    /// `group_concat(...)`.
    GroupConcat {
        /// Separator between values (`,` unless the second argument differs).
        separator: String,
        /// Rendered non-NULL values and the separators between them.
        parts: Vec<String>,
    },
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
    fn step(&mut self, value: &Value) {
        match value {
            Value::Null => {}
            Value::Integer(integer) => self.step_integer(*integer),
            Value::Real(real) => self.step_real(*real),
            // Only text gets numeric affinity; a REAL or BLOB keeps its type,
            // exactly like `sqlite3_value_numeric_type`.
            Value::Text(_) => match value.apply_affinity(Affinity::Numeric) {
                Value::Integer(integer) => self.step_integer(integer),
                other => {
                    self.step_real(eval::numeric(&other).map_or(0.0, |number| number.to_f64()));
                }
            },
            Value::Blob(_) => {
                self.step_real(eval::numeric(value).map_or(0.0, |number| number.to_f64()));
            }
        }
    }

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
    fn real_total(&self) -> f64 {
        if self.real_err.is_finite() {
            self.real_sum + self.real_err
        } else {
            self.real_sum
        }
    }

    fn finish_sum(self) -> Result<Value> {
        if self.count == 0 {
            return Ok(Value::Null);
        }
        if self.approx {
            if self.overflow {
                return Err(Error::Message("integer overflow".to_owned()));
            }
            Ok(Value::Real(self.real_total()))
        } else {
            Ok(Value::Integer(self.integer_sum))
        }
    }

    fn finish_avg(self) -> Value {
        if self.count == 0 {
            return Value::Null;
        }
        let total = if self.approx {
            self.real_total()
        } else {
            self.integer_sum as f64
        };
        Value::Real(total / self.count as f64)
    }

    fn finish_total(self) -> Value {
        let total = if self.approx {
            self.real_total()
        } else {
            self.integer_sum as f64
        };
        Value::Real(total)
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
            "group_concat" => Self::GroupConcat {
                separator: separator.unwrap_or_else(|| ",".to_owned()),
                parts: Vec::new(),
            },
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
            accumulator.step_concat(value, Some(separator));
        }
        assert_eq!(accumulator.finish().unwrap(), Value::Text("ab+c".into()));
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
