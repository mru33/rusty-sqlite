//! Incremental aggregate accumulators.
//!
//! [`Accumulator`] is the single implementation of aggregate semantics: the
//! row-at-a-time path folds a slice of values through it, and the vectorized
//! hash aggregate feeds it one value at a time.

use std::cmp::Ordering;

use crate::{
    error::{Error, Result},
    exec::eval,
    storage::record::{Affinity, Value},
};

/// The running state of one aggregate function.
#[derive(Debug, Clone)]
pub enum Accumulator {
    /// `count(...)`: number of non-NULL values.
    Count(i64),
    /// `sum(...)`.
    Sum {
        /// Exact integer total so far.
        integer_sum: i64,
        /// Floating point total, used when any input is real.
        real_sum: f64,
        /// Whether a real value was seen.
        is_real: bool,
        /// Whether the integer total overflowed.
        overflow: bool,
        /// Whether any non-NULL value was seen.
        any: bool,
    },
    /// `total(...)`: like `sum`, but always REAL and never NULL.
    Total {
        /// Floating point total.
        real_sum: f64,
    },
    /// `avg(...)`.
    Avg {
        /// Numeric total.
        sum: f64,
        /// Number of non-NULL values.
        count: u32,
    },
    /// `min(...)`.
    Min(Option<Value>),
    /// `max(...)`.
    Max(Option<Value>),
    /// `group_concat(...)`.
    GroupConcat {
        /// Separator between values.
        separator: String,
        /// Rendered non-NULL values.
        parts: Vec<String>,
    },
}

impl Accumulator {
    /// Creates the accumulator for an aggregate function.
    ///
    /// `separator` is only used by `group_concat`.
    pub fn new(name: &str, separator: Option<String>) -> Result<Self> {
        Ok(match name.to_ascii_lowercase().as_str() {
            "count" => Self::Count(0),
            "sum" => Self::Sum {
                integer_sum: 0,
                real_sum: 0.0,
                is_real: false,
                overflow: false,
                any: false,
            },
            "total" => Self::Total { real_sum: 0.0 },
            "avg" => Self::Avg { sum: 0.0, count: 0 },
            "min" => Self::Min(None),
            "max" => Self::Max(None),
            "group_concat" => Self::GroupConcat {
                separator: separator.unwrap_or_else(|| ",".to_owned()),
                parts: Vec::new(),
            },
            _ => return Err(Error::Function(name.to_owned())),
        })
    }

    /// Folds one argument value into the state.
    pub fn step(&mut self, value: &Value) {
        match self {
            Self::Count(count) => {
                if !value.is_null() {
                    *count += 1;
                }
            }
            Self::Sum {
                integer_sum,
                real_sum,
                is_real,
                overflow,
                any,
            } => {
                if value.is_null() {
                    return;
                }
                *any = true;
                match value.apply_affinity(Affinity::Numeric) {
                    Value::Integer(integer) => {
                        if let Some(result) = integer_sum.checked_add(integer) {
                            *integer_sum = result;
                        } else {
                            *overflow = true;
                            *integer_sum = integer_sum.wrapping_add(integer);
                        }
                        *real_sum += integer as f64;
                    }
                    other => {
                        *is_real = true;
                        *real_sum += eval::numeric(&other).map_or(0.0, |number| number.to_f64());
                    }
                }
            }
            Self::Total { real_sum } => {
                if value.is_null() {
                    return;
                }
                match value.apply_affinity(Affinity::Numeric) {
                    Value::Integer(integer) => *real_sum += integer as f64,
                    other => {
                        *real_sum += eval::numeric(&other).map_or(0.0, |number| number.to_f64());
                    }
                }
            }
            Self::Avg { sum, count } => {
                if value.is_null() {
                    return;
                }
                *sum += eval::numeric(value).map_or(0.0, |number| number.to_f64());
                *count += 1;
            }
            Self::Min(best) => {
                if !value.is_null()
                    && best
                        .as_ref()
                        .is_none_or(|current| value.sort_cmp(current) == Ordering::Less)
                {
                    *best = Some(value.clone());
                }
            }
            Self::Max(best) => {
                if !value.is_null()
                    && best
                        .as_ref()
                        .is_none_or(|current| value.sort_cmp(current) == Ordering::Greater)
                {
                    *best = Some(value.clone());
                }
            }
            Self::GroupConcat { parts, .. } => {
                if !value.is_null() {
                    parts.push(value.to_cli_string());
                }
            }
        }
    }

    /// Produces the aggregate result.
    pub fn finish(self) -> Result<Value> {
        Ok(match self {
            Self::Count(count) => Value::Integer(count),
            Self::Sum {
                integer_sum,
                real_sum,
                is_real,
                overflow,
                any,
            } => {
                if !any {
                    Value::Null
                } else if overflow {
                    return Err(Error::Message("integer overflow".to_owned()));
                } else if is_real {
                    Value::Real(real_sum)
                } else {
                    Value::Integer(integer_sum)
                }
            }
            Self::Total { real_sum } => Value::Real(real_sum),
            Self::Avg { sum, count } => {
                if count == 0 {
                    Value::Null
                } else {
                    Value::Real(sum / f64::from(count))
                }
            }
            Self::Min(best) | Self::Max(best) => best.unwrap_or(Value::Null),
            Self::GroupConcat { separator, parts } => {
                if parts.is_empty() {
                    Value::Null
                } else {
                    Value::Text(parts.join(&separator))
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
    fn group_concat_uses_separator() {
        let mut accumulator = Accumulator::new("group_concat", Some(";".to_owned())).unwrap();
        for value in [Value::Text("a".into()), Value::Null, Value::Integer(2)] {
            accumulator.step(&value);
        }
        assert_eq!(accumulator.finish().unwrap(), Value::Text("a;2".into()));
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
                    Value::Real(expected) => assert!((avg - expected).abs() < 1e-9),
                    other => panic!("unexpected {other:?}"),
                },
                other => panic!("unexpected {other:?}"),
            }
        }
    }
}
