//! Date and time functions.
//!
//! The state machine lives in [`crate::exec::datetime`]; this module only
//! normalises arguments and supplies the current time.

use std::cell::Cell;

use crate::error::{Error, Result};
use crate::exec::datetime::{UNIX_EPOCH_JD_MS, date_function, non_pure_use};
use crate::storage::record::Value;

thread_local! {
    /// The current time captured at the start of the running statement.
    static STATEMENT_NOW: Cell<Option<i64>> = const { Cell::new(None) };
    /// Nesting of statement execution, so only the outermost captures time.
    static STATEMENT_DEPTH: Cell<usize> = const { Cell::new(0) };
    /// Where the expression being evaluated comes from, for SQLite's ban on
    /// non-deterministic date/time calls in CHECK constraints and generated
    /// columns.
    static DATE_CONTEXT: Cell<DateContext> = const { Cell::new(DateContext::None) };
}

/// The context an expression is evaluated in, for non-deterministic checks.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DateContext {
    None,
    Check,
    Generated,
}

impl DateContext {
    fn label(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Check => Some("a CHECK constraint"),
            Self::Generated => Some("a generated column"),
        }
    }
}

/// Restores the previous date-call context when dropped.
pub struct DateContextGuard {
    previous: DateContext,
}

impl DateContextGuard {
    fn enter(context: DateContext) -> Self {
        Self {
            previous: DATE_CONTEXT.with(|cell| cell.replace(context)),
        }
    }
}

impl Drop for DateContextGuard {
    fn drop(&mut self) {
        DATE_CONTEXT.with(|cell| cell.set(self.previous));
    }
}

/// Marks evaluation of a CHECK constraint's expression.
#[must_use]
pub fn check_constraint() -> DateContextGuard {
    DateContextGuard::enter(DateContext::Check)
}

/// Marks evaluation of a generated column's expression.
#[must_use]
pub fn generated_column() -> DateContextGuard {
    DateContextGuard::enter(DateContext::Generated)
}

/// Makes every date/time function in one statement see the same "now".
///
/// SQLite guarantees that `now` (and `CURRENT_TIMESTAMP`) are constant for
/// the duration of a statement; nested statements keep the outer value.
pub struct StatementNowGuard;

impl StatementNowGuard {
    /// Marks the start of a statement.
    #[must_use]
    pub fn enter() -> Self {
        let depth = STATEMENT_DEPTH.with(|depth| {
            let current = depth.get();
            depth.set(current + 1);
            current
        });
        if depth == 0 {
            STATEMENT_NOW.with(|now| now.set(Some(clock_jd_ms())));
        }
        Self
    }
}

impl Drop for StatementNowGuard {
    fn drop(&mut self) {
        STATEMENT_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

/// All date/time names share this handler.
pub(super) fn call(name: &str, args: &[Value]) -> Result<Value> {
    let lower = name.to_ascii_lowercase();
    let current_keyword = matches!(
        lower.as_str(),
        "current_date" | "current_time" | "current_timestamp"
    );
    let name = match lower.as_str() {
        "current_date" => "date",
        "current_time" => "time",
        "current_timestamp" => "datetime",
        other => other,
    };
    let args = date_arguments(args);
    let now = current_jd_ms();
    if !current_keyword
        && let Some(label) = DATE_CONTEXT.with(Cell::get).label()
        && non_pure_use(name, &args, now)
    {
        return Err(Error::Message(format!(
            "non-deterministic use of {name}() in {label}"
        )));
    }
    Ok(date_function(name, &args, now))
}

/// The current time as milliseconds since Julian day 0.
///
/// Inside a statement this is the value captured when the statement started,
/// so every `now` in the statement agrees; outside one it reads the clock.
fn current_jd_ms() -> i64 {
    STATEMENT_NOW.with(Cell::get).unwrap_or_else(clock_jd_ms)
}

/// Reads the wall clock as milliseconds since Julian day 0.
fn clock_jd_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};

    let unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        });
    UNIX_EPOCH_JD_MS.saturating_add(unix_ms)
}

/// SQLite binds the original typed values to date/time functions. Preserve
/// Integer/Real/Text/Null as-is so `datetime.rs` can use its native numeric
/// fast path. Only BLOBs are coerced to text here: `datetime.rs` truncates TEXT
/// at an embedded NUL (matching SQLite's C-string semantics) but would read a
/// BLOB's full bytes, so converting preserves NUL-truncation parity.
fn date_arguments(args: &[Value]) -> Vec<Value> {
    args.iter()
        .map(|arg| match arg {
            Value::Blob(_) => Value::Text(arg.to_cli_string()),
            _ => arg.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn now_is_stable_within_a_statement() {
        let _guard = StatementNowGuard::enter();
        let first = current_jd_ms();
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert_eq!(first, current_jd_ms());
    }
}
