//! Date and time functions.
//!
//! The state machine lives in [`crate::exec::datetime`]; this module only
//! normalises arguments and supplies the current time.

use crate::error::Result;
use crate::exec::datetime::{UNIX_EPOCH_JD_MS, date_function};
use crate::storage::record::Value;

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
/// This is recomputed on every call, so `now` may differ by a few
/// microseconds between two date functions in the same statement.
fn current_jd_ms() -> i64 {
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
