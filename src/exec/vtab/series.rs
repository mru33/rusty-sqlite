//! The `generate_series()` table-valued function.

use crate::ext::{
    Column, Constraint, ConstraintOp, Cursor, IndexInfo, Module, OrderBy, Table, TableSchema,
};
use crate::storage::record::Value;

use super::{Error, Result};

/// Hard cap on rows materialized when the series is open-ended.
///
/// SQLite streams the series; this engine materializes a FROM source, so an
/// unbounded series would never finish. A stopped series is never capped.
const MAX_ROWS: i64 = 1_000_000;

/// The error SQLite reports when no `start` argument is supplied.
fn missing_start_argument() -> Error {
    Error::Syntax {
        message: "first argument to \"generate_series()\" missing or unusable".to_owned(),
        offset: usize::MAX,
    }
}

/// The `generate_series` module.
pub struct GenerateSeries;

/// One `generate_series` table instance.
pub struct SeriesTable {
    schema: TableSchema,
}

/// A cursor over a generated series.
pub struct SeriesCursor {
    value: i64,
    start: i64,
    stop: i64,
    step: i64,
    started: bool,
    done: bool,
    rowid: i64,
    count: i64,
}

impl Module for GenerateSeries {
    fn name(&self) -> &'static str {
        "generate_series"
    }

    fn eponymous(&self) -> bool {
        true
    }

    fn eponymous_only(&self) -> bool {
        true
    }

    fn connect(&self, _args: &[Value]) -> Result<Box<dyn Table>> {
        Ok(Box::new(SeriesTable {
            schema: TableSchema::new(vec![
                Column::new("value", ""),
                Column::hidden("start", ""),
                Column::hidden("stop", ""),
                Column::hidden("step", ""),
            ]),
        }))
    }
}

impl Table for SeriesTable {
    fn schema(&self) -> &TableSchema {
        &self.schema
    }

    fn best_index(
        &mut self,
        constraints: &[Constraint],
        _order_by: &[OrderBy],
    ) -> Result<IndexInfo> {
        let mut info = IndexInfo {
            estimated_cost: 1000.0,
            ..IndexInfo::default()
        };
        // The cursor expects positional arguments in hidden-column order
        // `[start, stop, step]`. A WHERE equality and the function-call
        // argument can both target the same column; prefer the synthetic
        // function argument (pushed after WHERE constraints by
        // `build_constraints`) and leave the WHERE constraint as a
        // post-filter, like SQLite.
        let mut has_start = false;
        for column in 1..=3usize {
            if let Some((position, _)) = constraints
                .iter()
                .enumerate()
                .rev()
                .find(|(_, constraint)| {
                    constraint.usable
                        && constraint.column == column
                        && constraint.op == ConstraintOp::Eq
                })
            {
                if column == 1 {
                    has_start = true;
                }
                info.used.push(position);
            }
        }
        if !has_start {
            return Err(missing_start_argument());
        }
        info.idx_num = info.used.len() as i64;
        Ok(info)
    }

    fn open(&mut self) -> Result<Box<dyn Cursor>> {
        Ok(Box::new(SeriesCursor {
            value: 0,
            start: 0,
            stop: i64::MAX,
            step: 1,
            started: false,
            done: true,
            rowid: 0,
            count: 0,
        }))
    }
}

impl Cursor for SeriesCursor {
    fn filter(&mut self, _idx_num: i64, _idx_str: Option<&str>, args: &[Value]) -> Result<()> {
        if args.is_empty() {
            return Err(missing_start_argument());
        }
        // Any NULL argument makes the result empty, matching SQLite.
        if args.iter().any(|v| matches!(v, Value::Null)) {
            self.value = 0;
            self.start = 0;
            self.stop = 0;
            self.step = 1;
            self.started = true;
            self.rowid = 0;
            self.count = 0;
            self.done = true;
            return Ok(());
        }
        let integer = |item: &Value| match item {
            Value::Integer(number) => *number,
            Value::Real(number) => *number as i64,
            Value::Text(text) => text.parse().unwrap_or(0),
            _ => 0,
        };
        let mut start = 0i64;
        let mut stop = i64::MAX;
        let mut increment = 1i64;
        if let Some(arg) = args.first() {
            start = integer(arg);
        }
        if let Some(arg) = args.get(1) {
            stop = integer(arg);
        }
        if let Some(arg) = args.get(2) {
            increment = integer(arg);
        }
        if increment == 0 {
            increment = 1;
        }
        self.value = start;
        self.start = start;
        self.stop = stop;
        self.step = increment;
        self.started = true;
        self.rowid = start;
        self.count = 1;
        self.done = if increment > 0 {
            start > stop
        } else {
            start < stop
        };
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        if self.done {
            return Ok(());
        }
        self.count += 1;
        let next = self.value.saturating_add(self.step);
        if (self.step > 0 && next > self.stop) || (self.step < 0 && next < self.stop) {
            self.done = true;
        } else {
            self.value = next;
            self.rowid = next;
        }
        Ok(())
    }

    fn eof(&self) -> bool {
        self.done || self.count >= MAX_ROWS
    }

    fn column(&mut self, column: usize) -> Result<Value> {
        Ok(match column {
            0 => Value::Integer(self.value),
            1 => Value::Integer(self.start),
            2 => Value::Integer(self.stop),
            _ => Value::Integer(self.step),
        })
    }

    fn rowid(&mut self) -> Result<i64> {
        Ok(self.value)
    }
}
