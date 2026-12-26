//! Hash aggregation over batches.

use std::collections::HashMap;

use crate::{
    error::{Error, Result},
    exec::{
        accumulator::Accumulator,
        batch::Batch,
        eval::{self, RowContext},
        executor::{compare_values_with, hash_values_with, values_equal_with},
        vector::{ColumnLayout, batch_row_values_into},
    },
    sql::ast::Expr,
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

struct Group {
    key: Vec<Value>,
    accumulators: Vec<Accumulator>,
}

/// Groups rows by a key and folds aggregate arguments into accumulators.
pub struct HashAggregate {
    group_by: Vec<Expr>,
    /// Collation of each GROUP BY term, parallel to `group_by`.
    collations: Vec<Collation>,
    /// Text encoding used to compare group keys.
    encoding: TextEncoding,
    aggregates: Vec<AggregateSpec>,
    layout: ColumnLayout,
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
        Self {
            group_by,
            collations,
            encoding,
            aggregates,
            layout,
            groups: Vec::new(),
            buckets: HashMap::new(),
        }
    }

    /// Number of output columns: group keys followed by aggregate results.
    #[must_use]
    pub fn output_width(&self) -> usize {
        self.group_by.len() + self.aggregates.len()
    }

    /// Folds one batch into the groups.
    pub fn push(&mut self, batch: &Batch) -> Result<()> {
        let mut values = Vec::with_capacity(batch.width());
        for logical in 0..batch.len() {
            batch_row_values_into(batch, logical, &mut values);
            let table = self.layout.table_row(&values);
            let context = RowContext::new(std::slice::from_ref(&table));
            let key = self
                .group_by
                .iter()
                .map(|expr| eval::eval(expr, &context))
                .collect::<Result<Vec<_>>>()?;
            let hash = hash_values_with(&key, &self.collations);
            let existing = self.buckets.get(&hash).and_then(|candidates| {
                candidates.iter().copied().find(|&group| {
                    values_equal_with(
                        &self.groups[group].key,
                        &key,
                        &self.collations,
                        self.encoding,
                    )
                })
            });
            let index = if let Some(group) = existing {
                group
            } else {
                let accumulators = self.new_accumulators(&context)?;
                let index = self.groups.len();
                self.groups.push(Group { key, accumulators });
                self.buckets.entry(hash).or_default().push(index);
                index
            };
            for (accumulator, spec) in self.groups[index]
                .accumulators
                .iter_mut()
                .zip(&self.aggregates)
            {
                let value = if is_star_argument(&spec.arg) {
                    Value::Integer(1)
                } else {
                    eval::eval(&spec.arg, &context)?
                };
                if let Some(sep_expr) = &spec.separator {
                    let sep = eval::eval(sep_expr, &context)?;
                    accumulator.step_concat(&value, Some(&sep));
                } else {
                    accumulator.step(&value);
                }
            }
        }
        Ok(())
    }

    fn new_accumulators(&self, context: &RowContext<'_>) -> Result<Vec<Accumulator>> {
        self.aggregates
            .iter()
            .map(|spec| {
                let separator = match &spec.separator {
                    Some(expr) => Some(eval::eval(expr, context)?.to_cli_string()),
                    None => None,
                };
                let accumulator = Accumulator::new(&spec.name, separator)?;
                if spec.name.eq_ignore_ascii_case("min") || spec.name.eq_ignore_ascii_case("max") {
                    Ok(accumulator.with_collation(eval::sort_collation(&spec.arg, context)))
                } else {
                    Ok(accumulator)
                }
            })
            .collect()
    }

    /// Produces the grouped batch: group keys then aggregate results.
    ///
    /// Without GROUP BY an empty input still yields one row (the aggregates'
    /// empty results); with GROUP BY it yields none.
    pub fn finish(self) -> Result<Batch> {
        let width = self.output_width();
        let group_width = self.group_by.len();
        let empty_accs = if group_width == 0 && self.groups.is_empty() {
            let values: Vec<Value> = Vec::new();
            let table = self.layout.table_row(&values);
            let context = RowContext::with_encoding(std::slice::from_ref(&table), self.encoding);
            Some(self.new_accumulators(&context)?)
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
        let collations = &self.collations;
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
