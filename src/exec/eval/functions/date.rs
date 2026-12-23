//! Date and time functions.
//!
//! The state machine lives in [`crate::exec::datetime`]; this module only
//! normalises arguments and supplies the current time.

use std::cell::Cell;

use crate::error::Result;
use crate::exec::datetime::{UNIX_EPOCH_JD_MS, date_function};
use crate::storage::record::Value;

thread_local! {
    /// The current time captured at the start of the running statement.
    static STATEMENT_NOW: Cell<Option<i64>> = const { Cell::new(None) };
    /// Nesting of statement execution, so only the outermost captures time.
    static STATEMENT_DEPTH: Cell<usize> = const { Cell::new(0) };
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
#[allow(clippy::unnecessary_wraps)] // The registry requires a uniform Result signature.
pub(super) fn call(name: &str, args: &[Value]) -> Result<Value> {
    let lower = name.to_ascii_lowercase();
    let name = match lower.as_str() {
        "current_date" => "date",
        "current_time" => "time",
        "current_timestamp" => "datetime",
        other => other,
    };
    Ok(date_function(name, &date_arguments(args), current_jd_ms()))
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

/// The date functions take every argument as text: non-TEXT values are
/// stringified and NULL is kept as NULL so it propagates.
fn date_arguments(args: &[Value]) -> Vec<Value> {
    args.iter()
        .map(|arg| match arg {
            Value::Null | Value::Text(_) => arg.clone(),
            other => Value::Text(other.to_cli_string()),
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
