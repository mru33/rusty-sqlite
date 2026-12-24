//! SQLite-compatible date and time functions.
//!
//! This module is a dependency-free port of SQLite's `date.c`.  Times are
//! represented internally as `iJD`: the Julian day number multiplied by
//! 86,400,000, i.e. milliseconds since Julian day 0.  Valid values range from
//! `0` (4713-11-24 12:00 proleptic Gregorian) to `MAX_JD_MS`
//! (9999-12-31 23:59:59.999).
//!
//! Calendar conversions use Howard Hinnant's `days_from_civil` /
//! `civil_from_days` algorithms (proleptic Gregorian calendar).
//!
//! `localtime` and `utc` follow SQLite's state machine.  The host time zone is
//! read from the `TZ` environment variable or `/etc/localtime` (a `TZif` file),
//! with a UTC fallback when no zone information is available.

#![allow(clippy::format_push_string, clippy::many_single_char_names)]

use crate::storage::record::Value;

/// Milliseconds from Julian day 0 to the Unix epoch (1970-01-01T00:00:00Z).
pub const UNIX_EPOCH_JD_MS: i64 = 210_866_760_000_000;
/// Milliseconds in one day.
pub const MS_PER_DAY: i64 = 86_400_000;
/// Largest valid `iJD`: 9999-12-31 23:59:59.999.
pub const MAX_JD_MS: i64 = 464_269_060_799_999;

const MS_PER_HOUR: i64 = 3_600_000;
const MS_PER_MINUTE: i64 = 60_000;
const HALF_DAY_MS: i64 = 43_200_000;
const SECS_PER_DAY: i64 = 86_400;
/// Julian day number of 1970-01-01 00:00 when rounded to the day.
const UNIX_EPOCH_DAY_NUMBER: i64 = 2_440_588;

/// Evaluates a date/time function.
///
/// `name` is one of `date`, `time`, `datetime`, `julianday`, `unixepoch` or
/// `strftime` (matched case-insensitively).  `args` are the already-evaluated
/// arguments.  `now_ms` is the current time as `iJD`, used for `now` and for
/// calls without a time argument.
///
/// Returns [`Value::Null`] for invalid input, an invalid modifier or an
/// out-of-range result.
pub fn date_function(name: &str, args: &[Value], now_ms: i64) -> Value {
    match name.to_ascii_lowercase().as_str() {
        "date" => date_func(args, now_ms),
        "time" => time_func(args, now_ms),
        "datetime" => datetime_func(args, now_ms),
        "julianday" => julianday_func(args, now_ms),
        "unixepoch" => unixepoch_func(args, now_ms),
        "strftime" => strftime_func(args, now_ms),
        "timediff" => timediff_func(args, now_ms),
        _ => Value::Null,
    }
}

/// Whether a date/time call would read non-deterministic state (the current
/// time or the host time zone).
///
/// SQLite evaluates date/time functions in CHECK constraints and generated
/// columns through `OP_PureFunc`, so a call that reaches `now`, `subsec`,
/// `localtime` or `utc` fails with a "non-deterministic use" error.  Invalid
/// dates that fail before a modifier is reached do not count.
pub fn non_pure_use(name: &str, args: &[Value], now_ms: i64) -> bool {
    let mut non_pure = false;
    match name.to_ascii_lowercase().as_str() {
        "strftime" => {
            if !args.is_empty() && value_as_text(&args[0]).is_some() {
                let _ = is_date_inner(&args[1..], now_ms, &mut non_pure);
            }
        }
        "timediff" => {
            if args.len() == 2 {
                let _ = is_date_inner(&args[..1], now_ms, &mut non_pure);
                let _ = is_date_inner(&args[1..2], now_ms, &mut non_pure);
            }
        }
        "date" | "time" | "datetime" | "julianday" | "unixepoch" => {
            let _ = is_date_inner(args, now_ms, &mut non_pure);
        }
        _ => {}
    }
    non_pure
}

/// Internal date/time state, mirroring SQLite's `DateTime`.
#[derive(Debug, Clone, Default)]
#[allow(clippy::struct_excessive_bools)]
struct DateTime {
    ijd: i64,
    y: i32,
    mo: i32,
    d: i32,
    h: i32,
    mi: i32,
    /// Timezone offset in minutes.
    tz: i32,
    s: f64,
    valid_jd: bool,
    valid_ymd: bool,
    valid_hms: bool,
    raw_s: bool,
    is_error: bool,
    use_subsec: bool,
    /// True when the value is known to be in UTC (SQLite's `isUtc`).
    is_utc: bool,
    /// True when the value is known to be local time (SQLite's `isLocal`).
    is_local: bool,
    /// Days that a `floor` modifier would subtract to resolve day overflow.
    n_floor: i32,
}

impl DateTime {
    fn error(&mut self) {
        *self = Self::default();
        self.is_error = true;
    }
}

/// Returns true when `ijd` is a valid Julian-day-millisecond value.
fn valid_julian_day(ijd: i64) -> bool {
    (0..=MAX_JD_MS).contains(&ijd)
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Hinnant).
fn days_from_civil(year: i32, month: i32, day: i32) -> i64 {
    let y = i64::from(year) - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // [0, 399]
    let mp = i64::from((month + 9) % 12); // [0, 11], March == 0
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Proleptic Gregorian date for a day count since 1970-01-01 (Hinnant).
fn civil_from_days(days: i64) -> (i32, i32, i32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let y = y + i64::from(m <= 2);
    (y as i32, m as i32, d as i32)
}

/// Number of days in a month.
fn days_of_month(year: i32, month: i32) -> i32 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Sets `n_floor` to the day overflow of the current YMD.
fn compute_floor(p: &mut DateTime) {
    let max_day = days_of_month(p.y, p.mo);
    p.n_floor = if p.d > max_day { p.d - max_day } else { 0 };
}

fn clear_ymd_hms_tz(p: &mut DateTime) {
    p.valid_ymd = false;
    p.valid_hms = false;
    p.tz = 0;
}

impl DateTime {
    /// Converts YMD/HMS into `ijd` (SQLite's `computeJD`).
    fn compute_jd(&mut self) {
        if self.valid_jd {
            return;
        }
        let (year, month, day) = if self.valid_ymd {
            (self.y, self.mo, self.d)
        } else {
            let mut day = 1;
            if self.valid_hms && self.h == 24 {
                self.h = 0;
                day = 2;
            }
            (2000, 1, day)
        };
        if !(-4713..=9999).contains(&year) || self.raw_s {
            self.error();
            return;
        }
        let days = days_from_civil(year, month, day);
        let mut ijd = days * MS_PER_DAY + UNIX_EPOCH_JD_MS;
        self.valid_jd = true;
        if self.valid_hms {
            ijd += i64::from(self.h) * MS_PER_HOUR
                + i64::from(self.mi) * MS_PER_MINUTE
                + (self.s * 1000.0 + 0.5) as i64;
            if self.tz != 0 {
                ijd -= i64::from(self.tz) * MS_PER_MINUTE;
                self.valid_ymd = false;
                self.valid_hms = false;
                self.tz = 0;
                self.is_utc = true;
                self.is_local = false;
            }
        }
        self.ijd = ijd;
    }

    /// Derives YMD from `ijd` (SQLite's `computeYMD`).
    fn compute_ymd(&mut self) {
        if self.valid_ymd {
            return;
        }
        if !self.valid_jd {
            self.y = 2000;
            self.mo = 1;
            self.d = 1;
        } else if !valid_julian_day(self.ijd) {
            self.error();
            return;
        } else {
            let day_number = (self.ijd + HALF_DAY_MS).div_euclid(MS_PER_DAY);
            let (y, m, d) = civil_from_days(day_number - UNIX_EPOCH_DAY_NUMBER);
            self.y = y;
            self.mo = m;
            self.d = d;
        }
        self.valid_ymd = true;
    }

    /// Derives HMS from `ijd` (SQLite's `computeHMS`).
    fn compute_hms(&mut self) {
        if self.valid_hms {
            return;
        }
        self.compute_jd();
        let day_ms = (self.ijd + HALF_DAY_MS) % MS_PER_DAY;
        self.s = (day_ms % MS_PER_MINUTE) as f64 / 1000.0;
        let day_min = day_ms / MS_PER_MINUTE;
        self.mi = (day_min % 60) as i32;
        self.h = (day_min / 60) as i32;
        self.raw_s = false;
        self.valid_hms = true;
    }

    fn compute_ymd_hms(&mut self) {
        self.compute_ymd();
        self.compute_hms();
    }
}

/// Parses integers according to a SQLite `getDigits` format string.
///
/// Each four-byte group is `N` (digit count), `min`, `max` (as `a`..`f`) and an
/// optional separator.  Returns `None` if any field fails to parse.
fn get_digits(input: &[u8], format: &str) -> Option<Vec<i32>> {
    let fmt = format.as_bytes();
    let mut pos = 0;
    let mut out = Vec::new();
    let mut k = 0;
    while k < fmt.len() {
        let n = usize::from(fmt[k] - b'0');
        let min = i32::from(fmt[k + 1] - b'0');
        let max = match fmt[k + 2] {
            b'a' => 12,
            b'b' => 14,
            b'c' => 24,
            b'd' => 31,
            b'e' => 59,
            _ => 14712,
        };
        let sep = fmt.get(k + 3).copied().unwrap_or(0);
        let mut val = 0i32;
        for _ in 0..n {
            let c = *input.get(pos)?;
            if !c.is_ascii_digit() {
                return None;
            }
            val = val * 10 + i32::from(c - b'0');
            pos += 1;
        }
        if val < min || val > max {
            return None;
        }
        if sep != 0 && input.get(pos).copied() != Some(sep) {
            return None;
        }
        out.push(val);
        // The C helper always steps past the separator; it only matters when
        // another field follows.
        if k + 4 < fmt.len() {
            pos += 1;
        }
        k += 4;
    }
    Some(out)
}

/// Parses a complete numeric string the way `sqlite3AtoF` does (returning
/// `Some` only when it succeeds and consumes the whole string).
fn parse_number(z: &str) -> Option<f64> {
    let t = z.trim_matches(is_space_char);
    let b = t.as_bytes();
    let mut i = 0;
    let mut neg = false;
    match b.first() {
        Some(b'-') => {
            neg = true;
            i += 1;
        }
        Some(b'+') => i += 1,
        _ => {}
    }
    let int_start = i;
    while b.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    let int_len = i - int_start;
    let mut frac_start = i;
    let mut frac_len = 0;
    if b.get(i) == Some(&b'.') {
        i += 1;
        frac_start = i;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        frac_len = i - frac_start;
        if int_len == 0 && frac_len == 0 {
            return None;
        }
    } else if int_len == 0 {
        if t[i..].eq_ignore_ascii_case("inf") {
            return Some(if neg {
                f64::NEG_INFINITY
            } else {
                f64::INFINITY
            });
        }
        return None;
    }
    let mut exp: i64 = 0;
    if matches!(b.get(i), Some(b'e' | b'E')) {
        let save = i;
        i += 1;
        let mut esign = 1i64;
        if b.get(i) == Some(&b'-') {
            esign = -1;
            i += 1;
        } else if b.get(i) == Some(&b'+') {
            i += 1;
        }
        let exp_start = i;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == exp_start {
            i = save;
        } else {
            let mut e: i64 = 0;
            for c in &b[exp_start..i] {
                e = (e * 10 + i64::from(c - b'0')).min(100_000);
            }
            exp = esign * e;
        }
    }
    if i != b.len() {
        return None;
    }
    let int_part = if int_len == 0 {
        "0"
    } else {
        &t[int_start..int_start + int_len]
    };
    let frac_part = if frac_len == 0 {
        "0"
    } else {
        &t[frac_start..frac_start + frac_len]
    };
    let sign = if neg { "-" } else { "" };
    format!("{sign}{int_part}.{frac_part}e{exp}").parse().ok()
}

/// Sets the raw numeric value (SQLite's `setRawDateNumber`).
fn set_raw_date_number(p: &mut DateTime, r: f64) {
    p.s = r;
    p.raw_s = true;
    if (0.0..5_373_484.5).contains(&r) {
        p.ijd = (r * 86_400_000.0 + 0.5) as i64;
        p.valid_jd = true;
    }
}

/// Uses `now_ms` as the current time.  Returns false when it is not usable.
fn set_current(p: &mut DateTime, now_ms: i64) -> bool {
    if now_ms > 0 {
        p.ijd = now_ms;
        p.valid_jd = true;
        p.is_utc = true;
        p.is_local = false;
        clear_ymd_hms_tz(p);
        true
    } else {
        false
    }
}

/// Parses `HH:MM[:SS[.FFF]][Z|(+|-)HH:MM]`.  Returns true on success.
fn parse_hh_mm_ss(input: &[u8], p: &mut DateTime, allow_tz: bool) -> bool {
    let Some(vals) = get_digits(input, "20c:20e") else {
        return false;
    };
    let (h, m) = (vals[0], vals[1]);
    let mut pos = 5;
    let mut s = 0;
    let mut ms = 0.0f64;
    if input.get(pos) == Some(&b':') {
        pos += 1;
        let Some(sv) = get_digits(&input[pos..], "20e") else {
            return false;
        };
        s = sv[0];
        pos += 2;
        if input.get(pos) == Some(&b'.') && input.get(pos + 1).is_some_and(u8::is_ascii_digit) {
            let mut scale = 1.0;
            pos += 1;
            while let Some(c) = input.get(pos) {
                if !c.is_ascii_digit() {
                    break;
                }
                ms = ms * 10.0 + f64::from(c - b'0');
                scale *= 10.0;
                pos += 1;
            }
            ms /= scale;
            // Truncate to avoid sub-millisecond rounding surprises.
            if ms > 0.999 {
                ms = 0.999;
            }
        }
    }
    if h == 24 && (m != 0 || s != 0 || ms != 0.0) {
        return false;
    }
    p.valid_jd = false;
    p.raw_s = false;
    p.valid_hms = true;
    p.h = h;
    p.mi = m;
    p.s = f64::from(s) + ms;
    if !allow_tz {
        while input.get(pos).is_some_and(|byte| is_space(*byte)) {
            pos += 1;
        }
        if pos < input.len() {
            return false;
        }
    }
    parse_timezone(&input[pos..], p)
}

/// Parses a trailing timezone (`Z` or `(+|-)HH:MM`).  Returns true on success.
fn parse_timezone(input: &[u8], p: &mut DateTime) -> bool {
    let mut pos = 0;
    while input.get(pos).is_some_and(|byte| is_space(*byte)) {
        pos += 1;
    }
    p.tz = 0;
    let c = input.get(pos).copied().unwrap_or(0);
    let sign = if c == b'-' {
        -1
    } else if c == b'+' {
        1
    } else if c == b'Z' || c == b'z' {
        pos += 1;
        p.is_local = false;
        p.is_utc = true;
        while input.get(pos).is_some_and(|byte| is_space(*byte)) {
            pos += 1;
        }
        return pos == input.len();
    } else {
        return c == 0;
    };
    pos += 1;
    let Some(vals) = get_digits(&input[pos..], "20b:20e") else {
        return false;
    };
    pos += 5;
    p.tz = sign * (vals[1] + vals[0] * 60);
    if p.tz == 0 {
        p.is_local = false;
        p.is_utc = true;
    }
    while input.get(pos).is_some_and(|byte| is_space(*byte)) {
        pos += 1;
    }
    pos == input.len()
}

/// Parses `YYYY-MM-DD[ T]HH:MM[:SS[.FFF]][Z|(+|-)HH:MM]`.  Returns true on success.
fn parse_yyyy_mm_dd(input: &[u8], p: &mut DateTime) -> bool {
    let (start, neg) = if input.first() == Some(&b'-') {
        (1, true)
    } else {
        (0, false)
    };
    let Some(vals) = get_digits(&input[start..], "40f-21a-21d") else {
        return false;
    };
    let mut y = vals[0];
    if neg {
        y = -y;
    }
    let mut m = vals[1];
    let mut d = vals[2];
    let mut pos = start + 10;
    while input.get(pos).is_some_and(|c| is_space(*c) || *c == b'T') {
        pos += 1;
    }
    if parse_hh_mm_ss(&input[pos..], p, true) {
        if p.h == 24 {
            let max_day = days_of_month(y, m);
            p.h = 0;
            d += 1;
            if d > max_day {
                d -= max_day;
                m += 1;
                if m > 12 {
                    m = 1;
                    y += 1;
                }
            }
        }
    } else if pos == input.len() {
        p.valid_hms = false;
    } else {
        return false;
    }
    p.valid_jd = false;
    p.valid_ymd = true;
    p.y = y;
    p.mo = m;
    p.d = d;
    compute_floor(p);
    if p.tz != 0 {
        p.compute_jd();
    }
    true
}

/// Parses any accepted date/time input.  Returns true when parsing fails.
fn parse_date_or_time(z: &str, p: &mut DateTime, now_ms: i64, non_pure: &mut bool) -> bool {
    let b = z.as_bytes();
    if parse_yyyy_mm_dd(b, p) {
        return false;
    }
    if parse_hh_mm_ss(b, p, true) {
        return false;
    }
    if z.eq_ignore_ascii_case("now") {
        *non_pure = true;
        return !set_current(p, now_ms);
    }
    if let Some(r) = parse_number(z) {
        set_raw_date_number(p, r);
        return false;
    }
    if z.eq_ignore_ascii_case("subsec") || z.eq_ignore_ascii_case("subsecond") {
        *non_pure = true;
        p.use_subsec = true;
        return !set_current(p, now_ms);
    }
    true
}

/// Converts text/numeric values to text for parsing.
/// SQLite's whitespace set (`sqlite3Isspace`), which includes the vertical tab.
fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\x0B' | b'\x0C' | b'\r')
}

fn is_space_char(character: char) -> bool {
    character.is_ascii() && is_space(character as u8)
}

fn value_as_text(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        // C strings stop at the first NUL.
        Value::Text(s) => Some(match s.find('\0') {
            Some(index) => s[..index].to_owned(),
            None => s.clone(),
        }),
        Value::Integer(i) => Some(i.to_string()),
        // SQLite renders reals with the shell's %!.17g conversion.
        Value::Real(_) => Some(v.to_cli_string()),
        Value::Blob(b) => Some(String::from_utf8_lossy(b).into_owned()),
    }
}

/// Parses the date and all modifiers.  Returns `None` on any error.
fn is_date(args: &[Value], now_ms: i64) -> Option<DateTime> {
    is_date_inner(args, now_ms, &mut false)
}

fn is_date_inner(args: &[Value], now_ms: i64, non_pure: &mut bool) -> Option<DateTime> {
    let mut p = DateTime::default();
    if args.is_empty() {
        *non_pure = true;
        return set_current(&mut p, now_ms).then_some(p);
    }
    match &args[0] {
        Value::Integer(i) => set_raw_date_number(&mut p, *i as f64),
        Value::Real(r) => set_raw_date_number(&mut p, *r),
        other => {
            let z = value_as_text(other)?;
            if parse_date_or_time(&z, &mut p, now_ms, non_pure) {
                return None;
            }
        }
    }
    for (i, arg) in args.iter().enumerate().skip(1) {
        let z = value_as_text(arg)?;
        if parse_modifier(&z, &mut p, i, non_pure) || p.is_error {
            return None;
        }
    }
    p.compute_jd();
    if p.is_error || !valid_julian_day(p.ijd) {
        return None;
    }
    if p.valid_ymd && p.d > 28 {
        // Force YYYY-MM-DD normalization through `ijd`.
        p.valid_ymd = false;
    }
    Some(p)
}

/// Adjusts a raw number that is out of Julian-day range when it looks like a
/// Unix timestamp (SQLite's `autoAdjustDate`).
fn auto_adjust_date(p: &mut DateTime) {
    if !p.raw_s || p.valid_jd {
        p.raw_s = false;
    } else if p.s >= -210_866_760_000.0 && p.s <= 253_402_300_799.0 {
        let r = p.s * 1000.0 + 210_866_760_000_000.0;
        clear_ymd_hms_tz(p);
        p.ijd = (r + 0.5) as i64;
        p.valid_jd = true;
        p.raw_s = false;
    }
}

/// A parsed `TZif` time zone: transition instants and the UTC offset of each
/// local-time type, in seconds east of UTC.
struct ZoneInfo {
    /// Transition instants as Unix seconds, ascending.
    transitions: Vec<i64>,
    /// Index into `offsets` for each transition.
    transition_types: Vec<u8>,
    /// UTC offset for each local time type.
    offsets: Vec<i32>,
}

impl ZoneInfo {
    fn fixed(offset: i32) -> Self {
        Self {
            transitions: Vec::new(),
            transition_types: Vec::new(),
            offsets: vec![offset],
        }
    }

    /// Offset in seconds east of UTC that applies at `unix` seconds.
    fn offset_at(&self, unix: i64) -> i32 {
        let Some(first) = self.transitions.first() else {
            return self.offsets.first().copied().unwrap_or(0);
        };
        if unix < *first {
            return self.offsets.first().copied().unwrap_or(0);
        }
        let idx = match self.transitions.binary_search(&unix) {
            Ok(index) => index,
            Err(index) => index - 1,
        };
        let type_index = usize::from(self.transition_types.get(idx).copied().unwrap_or(0));
        self.offsets.get(type_index).copied().unwrap_or(0)
    }
}

/// Parses a `TZif` (RFC 8536) file.  Only the transition table is needed here.
fn parse_tzif(data: &[u8]) -> Option<ZoneInfo> {
    if data.len() < 44 || data.get(..4) != Some(b"TZif") {
        return None;
    }
    let version = data[4];
    let counts = |header: usize| -> Option<[usize; 6]> {
        let mut counts = [0usize; 6];
        for (i, count) in counts.iter_mut().enumerate() {
            let start = header + 20 + i * 4;
            let bytes: [u8; 4] = data.get(start..start + 4)?.try_into().ok()?;
            *count = u32::from_be_bytes(bytes) as usize;
        }
        // isutcnt, isstdcnt, leapcnt, timecnt, typecnt, charcnt
        Some(counts)
    };
    let [isutcnt, isstdcnt, leapcnt, timecnt, typecnt, charcnt] = counts(0)?;
    let (header, time_size) = if version >= b'2' {
        let v1_len =
            timecnt * 4 + timecnt + typecnt * 6 + charcnt + leapcnt * 8 + isstdcnt + isutcnt;
        let header = 44 + v1_len;
        if data.get(header..header + 4) != Some(b"TZif") {
            return None;
        }
        (header, 8)
    } else {
        (0, 4)
    };
    let [isutcnt, isstdcnt, leapcnt, timecnt, typecnt, charcnt] = counts(header)?;
    let _ = (isutcnt, isstdcnt, leapcnt, charcnt);
    let mut pos = header + 44;
    let mut transitions = Vec::with_capacity(timecnt);
    for _ in 0..timecnt {
        let raw = data.get(pos..pos + time_size)?;
        let value = if time_size == 8 {
            i64::from_be_bytes(raw.try_into().ok()?)
        } else {
            i64::from(i32::from_be_bytes(raw.try_into().ok()?))
        };
        transitions.push(value);
        pos += time_size;
    }
    let transition_types = data.get(pos..pos + timecnt)?.to_vec();
    pos += timecnt;
    let mut offsets = Vec::with_capacity(typecnt);
    for _ in 0..typecnt {
        let raw: [u8; 4] = data.get(pos..pos + 4)?.try_into().ok()?;
        offsets.push(i32::from_be_bytes(raw));
        pos += 6;
    }
    Some(ZoneInfo {
        transitions,
        transition_types,
        offsets,
    })
}

fn read_zone_file(path: &std::path::Path) -> Option<ZoneInfo> {
    parse_tzif(&std::fs::read(path).ok()?)
}

/// Loads the host time zone from `TZ` or `/etc/localtime`.
fn load_zone() -> Option<ZoneInfo> {
    use std::path::Path;
    match std::env::var_os("TZ") {
        None => read_zone_file(Path::new("/etc/localtime")),
        Some(value) if value.is_empty() => Some(ZoneInfo::fixed(0)),
        Some(value) => {
            let name = value.to_string_lossy();
            let name = name.strip_prefix(':').unwrap_or(&name);
            if name.starts_with('/') {
                return read_zone_file(Path::new(name));
            }
            for dir in ["/usr/share/zoneinfo", "/usr/lib/zoneinfo", "/etc/zoneinfo"] {
                let path = Path::new(dir).join(name);
                if let Some(zone) = read_zone_file(&path) {
                    return Some(zone);
                }
            }
            None
        }
    }
}

/// Offset in seconds east of UTC of the host time zone at `unix` seconds.
fn local_offset(unix: i64) -> i32 {
    static ZONE: std::sync::OnceLock<Option<ZoneInfo>> = std::sync::OnceLock::new();
    ZONE.get_or_init(load_zone)
        .as_ref()
        .map_or(0, |zone| zone.offset_at(unix))
}

/// Converts `ijd` to local time (SQLite's `toLocaltime`).
fn to_localtime(p: &mut DateTime) {
    p.compute_jd();
    if !valid_julian_day(p.ijd) {
        p.error();
        return;
    }
    let mut year_diff = 0;
    let mut mapped = p.ijd;
    // localtime_r() only works for the years 1970 through 2037, so SQLite
    // maps the year into an equivalent year in that range and back again.
    if !(210_866_760_000_000..=213_014_145_600_000).contains(&p.ijd) {
        let mut x = p.clone();
        x.compute_ymd_hms();
        year_diff = (2000 + x.y % 4) - x.y;
        x.y += year_diff;
        x.valid_jd = false;
        x.compute_jd();
        mapped = x.ijd;
    }
    let unix = mapped / 1000 - 21_086_676 * 10_000;
    let local = unix + i64::from(local_offset(unix));
    let days = local.div_euclid(SECS_PER_DAY);
    let secs = local.rem_euclid(SECS_PER_DAY);
    let (y, mo, d) = civil_from_days(days);
    p.y = y - year_diff;
    p.mo = mo;
    p.d = d;
    p.h = (secs / 3600) as i32;
    p.mi = ((secs % 3600) / 60) as i32;
    p.s = (secs % 60) as f64 + (p.ijd % 1000) as f64 * 0.001;
    p.valid_ymd = true;
    p.valid_hms = true;
    p.valid_jd = false;
    p.raw_s = false;
    p.tz = 0;
    p.is_error = false;
}

/// Applies the `utc` modifier: converts a local time value to UTC.
fn apply_utc(p: &mut DateTime) {
    let use_subsec = p.use_subsec;
    p.compute_jd();
    let original = p.ijd;
    let mut guess = original;
    let mut error = 0i64;
    let mut count = 0;
    loop {
        guess -= error;
        let mut new = DateTime {
            ijd: guess,
            valid_jd: true,
            ..DateTime::default()
        };
        to_localtime(&mut new);
        if new.is_error {
            p.error();
            return;
        }
        new.compute_jd();
        error = new.ijd - original;
        if error == 0 || count >= 3 {
            break;
        }
        count += 1;
    }
    *p = DateTime::default();
    p.ijd = guess;
    p.valid_jd = true;
    p.is_utc = true;
    p.is_local = false;
    p.use_subsec = use_subsec;
}

/// A relative-time unit accepted after a number in a modifier.
struct Xform {
    name: &'static str,
    limit: f64,
    scale: f64,
    kind: XformKind,
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum XformKind {
    Plain,
    Month,
    Year,
}

const XFORMS: [Xform; 6] = [
    Xform {
        name: "second",
        limit: 4.6427e14,
        scale: 1.0,
        kind: XformKind::Plain,
    },
    Xform {
        name: "minute",
        limit: 7.7379e12,
        scale: 60.0,
        kind: XformKind::Plain,
    },
    Xform {
        name: "hour",
        limit: 1.2897e11,
        scale: 3600.0,
        kind: XformKind::Plain,
    },
    Xform {
        name: "day",
        limit: 5_373_485.0,
        scale: 86_400.0,
        kind: XformKind::Plain,
    },
    Xform {
        name: "month",
        limit: 176_546.0,
        scale: 2_592_000.0,
        kind: XformKind::Month,
    },
    Xform {
        name: "year",
        limit: 14_713.0,
        scale: 31_536_000.0,
        kind: XformKind::Year,
    },
];

/// Applies a `(+|-)HH:MM[:SS[.FFF]]` shift.
fn time_shift(b: &[u8], p: &mut DateTime, z2off: usize, time_only: bool) -> bool {
    let mut zz = z2off;
    if !b.get(zz).is_some_and(u8::is_ascii_digit) {
        zz += 1;
    }
    let mut tx = DateTime::default();
    if !parse_hh_mm_ss(&b[zz.min(b.len())..], &mut tx, false) {
        return true;
    }
    let is_24hr = tx.h == 24;
    tx.compute_jd();
    tx.ijd -= HALF_DAY_MS;
    let day = tx.ijd / MS_PER_DAY;
    tx.ijd -= day * MS_PER_DAY;
    if is_24hr {
        tx.ijd += MS_PER_DAY;
    }
    if b[0] == b'-' {
        tx.ijd = -tx.ijd;
    }
    p.compute_jd();
    clear_ymd_hms_tz(p);
    p.ijd += tx.ijd;
    if time_only {
        p.n_floor = 0;
    }
    false
}

/// Applies a numeric modifier (`+N days`, `+HH:MM`, `+YYYY-MM-DD`, ...).
#[allow(clippy::too_many_lines)]
fn numeric_modifier(b: &[u8], p: &mut DateTime) -> bool {
    let z0 = b[0];
    let mut n = 1;
    while n < b.len() {
        let c = b[n];
        if c == b':' || is_space(c) {
            break;
        }
        if c == b'-' {
            if n == 5 && get_digits(&b[1..], "40f").is_some() {
                break;
            }
            if n == 6 && get_digits(&b[1..], "50f").is_some() {
                break;
            }
        }
        n += 1;
    }
    let Ok(prefix) = std::str::from_utf8(&b[..n]) else {
        return true;
    };
    let Some(mut r) = parse_number(prefix) else {
        return true;
    };
    let mut zoff = 0;
    if b.get(n) == Some(&b'-') {
        // (+|-)YYYY-MM-DD or (+|-)YYYYY-MM-DD, optionally followed by HH:MM.
        if z0 != b'+' && z0 != b'-' {
            return true;
        }
        let (yy, mm, mut dd);
        if n == 5 {
            let Some(v) = get_digits(&b[1..], "40f-20a-20d") else {
                return true;
            };
            (yy, mm, dd) = (v[0], v[1], v[2]);
        } else if n == 6 {
            let Some(v) = get_digits(&b[1..], "50f-20a-20d") else {
                return true;
            };
            (yy, mm, dd) = (v[0], v[1], v[2]);
            zoff = 1;
        } else {
            return true;
        }
        if mm >= 12 || dd >= 31 {
            return true;
        }
        p.compute_ymd_hms();
        p.valid_jd = false;
        if z0 == b'-' {
            p.y -= yy;
            p.mo -= mm;
            dd = -dd;
        } else {
            p.y += yy;
            p.mo += mm;
        }
        let x = if p.mo > 0 {
            (p.mo - 1) / 12
        } else {
            (p.mo - 12) / 12
        };
        p.y += x;
        p.mo -= x * 12;
        compute_floor(p);
        p.compute_jd();
        p.valid_hms = false;
        p.valid_ymd = false;
        p.ijd += i64::from(dd) * MS_PER_DAY;
        let at = |i: usize| b.get(zoff + i).copied().unwrap_or(0);
        if at(11) == 0 {
            return false;
        }
        if is_space(at(11)) && get_digits(&b[zoff + 12..], "20c:20e").is_some() {
            return time_shift(b, p, zoff + 12, false);
        }
        return true;
    }
    if b.get(n) == Some(&b':') {
        return time_shift(b, p, 0, true);
    }
    // "NNN units"
    let mut rest = &b[n..];
    while rest.first().is_some_and(|byte| is_space(*byte)) {
        rest = &rest[1..];
    }
    let mut len = rest.len();
    if !(3..=10).contains(&len) {
        return true;
    }
    if rest[len - 1].eq_ignore_ascii_case(&b's') {
        len -= 1;
    }
    p.compute_jd();
    let rounder = if r < 0.0 { -0.5 } else { 0.5 };
    p.n_floor = 0;
    for unit in &XFORMS {
        if unit.name.len() == len
            && rest[..len].eq_ignore_ascii_case(unit.name.as_bytes())
            && r > -unit.limit
            && r < unit.limit
        {
            match unit.kind {
                XformKind::Month => {
                    p.compute_ymd_hms();
                    p.mo += r as i32;
                    let x = if p.mo > 0 {
                        (p.mo - 1) / 12
                    } else {
                        (p.mo - 12) / 12
                    };
                    p.y += x;
                    p.mo -= x * 12;
                    compute_floor(p);
                    p.valid_jd = false;
                    r -= f64::from(r as i32);
                }
                XformKind::Year => {
                    let y = r as i32;
                    p.compute_ymd_hms();
                    p.y += y;
                    compute_floor(p);
                    p.valid_jd = false;
                    r -= f64::from(r as i32);
                }
                XformKind::Plain => {}
            }
            p.compute_jd();
            p.ijd += (r * 1000.0 * unit.scale + rounder) as i64;
            clear_ymd_hms_tz(p);
            return false;
        }
    }
    clear_ymd_hms_tz(p);
    true
}

/// Applies one modifier.  Returns true on error (including unknown modifiers).
#[allow(clippy::float_cmp, clippy::too_many_lines)]
fn parse_modifier(z: &str, p: &mut DateTime, idx: usize, non_pure: &mut bool) -> bool {
    let b = z.as_bytes();
    let Some(&first) = b.first() else {
        return true;
    };
    match first.to_ascii_lowercase() {
        b'a' => {
            if z.eq_ignore_ascii_case("auto") {
                if idx > 1 {
                    return true;
                }
                auto_adjust_date(p);
                return false;
            }
            true
        }
        b'c' => {
            if z.eq_ignore_ascii_case("ceiling") {
                p.compute_jd();
                clear_ymd_hms_tz(p);
                p.n_floor = 0;
                return false;
            }
            true
        }
        b'e' => {
            let Some(rest) = z.get(7..) else {
                return true;
            };
            if !z[..7].eq_ignore_ascii_case("end of ") {
                return true;
            }
            if !p.valid_jd && !p.valid_ymd && !p.valid_hms {
                return true;
            }
            p.compute_ymd();
            p.valid_hms = true;
            p.h = 23;
            p.mi = 59;
            p.s = 59.999;
            p.raw_s = false;
            p.tz = 0;
            p.valid_jd = false;
            match rest.to_ascii_lowercase().as_str() {
                "month" => {
                    p.d = days_of_month(p.y, p.mo);
                    p.n_floor = 0;
                    false
                }
                "year" => {
                    p.mo = 12;
                    p.d = 31;
                    p.n_floor = 0;
                    false
                }
                "day" => false,
                _ => true,
            }
        }
        b'f' => {
            if z.eq_ignore_ascii_case("floor") {
                p.compute_jd();
                p.ijd -= i64::from(p.n_floor) * MS_PER_DAY;
                p.n_floor = 0;
                clear_ymd_hms_tz(p);
                return false;
            }
            true
        }
        b'j' => {
            if z.eq_ignore_ascii_case("julianday") {
                if idx > 1 {
                    return true;
                }
                if p.valid_jd && p.raw_s {
                    p.raw_s = false;
                    return false;
                }
                return true;
            }
            true
        }
        b'l' => {
            if !z.eq_ignore_ascii_case("localtime") {
                return true;
            }
            *non_pure = true;
            if !p.is_local {
                to_localtime(p);
            }
            p.is_utc = false;
            p.is_local = true;
            false
        }
        b'u' => {
            if z.eq_ignore_ascii_case("unixepoch") && p.raw_s {
                if idx > 1 {
                    return true;
                }
                let r = p.s * 1000.0 + 210_866_760_000_000.0;
                if (0.0..464_269_060_800_000.0).contains(&r) {
                    clear_ymd_hms_tz(p);
                    p.ijd = (r + 0.5) as i64;
                    p.valid_jd = true;
                    p.raw_s = false;
                    return false;
                }
                return true;
            }
            if z.eq_ignore_ascii_case("utc") {
                *non_pure = true;
                if !p.is_utc {
                    apply_utc(p);
                }
                return false;
            }
            true
        }
        b'w' => {
            if z.len() < 8 || !z[..8].eq_ignore_ascii_case("weekday ") {
                return true;
            }
            let Some(r) = parse_number(&z[8..]) else {
                return true;
            };
            if !(-6.0..=6.0).contains(&r) || r != f64::from(r as i32) {
                return true;
            }
            let mut n = r as i32;
            p.compute_ymd_hms();
            p.tz = 0;
            p.valid_jd = false;
            p.compute_jd();
            let mut weekday = ((p.ijd + 129_600_000) / MS_PER_DAY) % 7;
            if n < 0 {
                n = -n;
            }
            if weekday != i64::from(n) {
                if weekday > i64::from(n) {
                    weekday -= 7;
                }
                p.ijd += (i64::from(n) - weekday) * MS_PER_DAY;
                if z[8..].contains('-') {
                    p.ijd -= 7 * MS_PER_DAY;
                }
            }
            clear_ymd_hms_tz(p);
            p.n_floor = 0;
            false
        }
        b's' => {
            if !z
                .get(..9)
                .is_some_and(|pre| pre.eq_ignore_ascii_case("start of "))
            {
                if z.eq_ignore_ascii_case("subsec") || z.eq_ignore_ascii_case("subsecond") {
                    p.use_subsec = true;
                    return false;
                }
                return true;
            }
            if !p.valid_jd && !p.valid_ymd && !p.valid_hms {
                return true;
            }
            let rest = &z[9..];
            p.compute_ymd();
            p.valid_hms = true;
            p.h = 0;
            p.mi = 0;
            p.s = 0.0;
            p.raw_s = false;
            p.tz = 0;
            p.valid_jd = false;
            match rest.to_ascii_lowercase().as_str() {
                "month" => {
                    p.d = 1;
                    p.n_floor = 0;
                    false
                }
                "year" => {
                    p.mo = 1;
                    p.d = 1;
                    p.n_floor = 0;
                    false
                }
                "day" => false,
                _ => true,
            }
        }
        b'+' | b'-' | b'0'..=b'9' => numeric_modifier(b, p),
        _ => true,
    }
}

/// Formats a year as at least four digits, with a leading `-` when negative.
fn append_year(out: &mut String, year: i32) {
    if year < 0 {
        out.push_str(&format!("-{:04}", -year));
    } else {
        out.push_str(&format!("{year:04}"));
    }
}

fn format_ymd(y: i32, m: i32, d: i32) -> String {
    let mut out = String::new();
    append_year(&mut out, y);
    out.push_str(&format!("-{m:02}-{d:02}"));
    out
}

fn format_hms(h: i32, mi: i32, s: f64, use_subsec: bool) -> String {
    if use_subsec {
        let ms = (1000.0 * s + 0.5) as i32;
        format!("{h:02}:{mi:02}:{:02}.{:03}", ms / 1000, ms % 1000)
    } else {
        format!("{h:02}:{mi:02}:{:02}", s as i32)
    }
}

fn date_func(args: &[Value], now_ms: i64) -> Value {
    let Some(mut x) = is_date(args, now_ms) else {
        return Value::Null;
    };
    x.compute_ymd();
    Value::Text(format_ymd(x.y, x.mo, x.d))
}

fn time_func(args: &[Value], now_ms: i64) -> Value {
    let Some(mut x) = is_date(args, now_ms) else {
        return Value::Null;
    };
    x.compute_hms();
    Value::Text(format_hms(x.h, x.mi, x.s, x.use_subsec))
}

fn datetime_func(args: &[Value], now_ms: i64) -> Value {
    let Some(mut x) = is_date(args, now_ms) else {
        return Value::Null;
    };
    x.compute_ymd_hms();
    let date = format_ymd(x.y, x.mo, x.d);
    let time = format_hms(x.h, x.mi, x.s, x.use_subsec);
    Value::Text(format!("{date} {time}"))
}

fn julianday_func(args: &[Value], now_ms: i64) -> Value {
    let Some(mut x) = is_date(args, now_ms) else {
        return Value::Null;
    };
    x.compute_jd();
    Value::Real(x.ijd as f64 / 86_400_000.0)
}

fn unixepoch_func(args: &[Value], now_ms: i64) -> Value {
    let Some(mut x) = is_date(args, now_ms) else {
        return Value::Null;
    };
    x.compute_jd();
    if x.use_subsec {
        Value::Real((x.ijd - UNIX_EPOCH_JD_MS) as f64 / 1000.0)
    } else {
        Value::Integer(x.ijd / 1000 - 210_866_760_000)
    }
}

/// Milliseconds from Julian day 0 to 2000-01-01T00:00:00, used by
/// `timediff` to turn its day-seconds back into a calendar date.
const TIMEDIFF_EPOCH_MS: i64 = 1_486_995_408 * 100_000;

/// `timediff(DATE1, DATE2)`: the amount of time to add to DATE2 to get DATE1.
fn timediff_func(args: &[Value], now_ms: i64) -> Value {
    if args.len() != 2 {
        return Value::Null;
    }
    let Some(mut d1) = is_date(&args[..1], now_ms) else {
        return Value::Null;
    };
    let Some(mut d2) = is_date(&args[1..2], now_ms) else {
        return Value::Null;
    };
    d1.compute_ymd_hms();
    d2.compute_ymd_hms();
    let sign;
    let mut years;
    let mut months;
    if d1.ijd >= d2.ijd {
        sign = '+';
        years = d1.y - d2.y;
        if years != 0 {
            d2.y = d1.y;
            d2.valid_jd = false;
            d2.compute_jd();
        }
        months = d1.mo - d2.mo;
        if months < 0 {
            years -= 1;
            months += 12;
        }
        if months != 0 {
            d2.mo = d1.mo;
            d2.valid_jd = false;
            d2.compute_jd();
        }
        while d1.ijd < d2.ijd {
            months -= 1;
            if months < 0 {
                months = 11;
                years -= 1;
            }
            d2.mo -= 1;
            if d2.mo < 1 {
                d2.mo = 12;
                d2.y -= 1;
            }
            d2.valid_jd = false;
            d2.compute_jd();
        }
        d1.ijd -= d2.ijd;
        d1.ijd += TIMEDIFF_EPOCH_MS;
    } else {
        sign = '-';
        years = d2.y - d1.y;
        if years != 0 {
            d2.y = d1.y;
            d2.valid_jd = false;
            d2.compute_jd();
        }
        months = d2.mo - d1.mo;
        if months < 0 {
            years -= 1;
            months += 12;
        }
        if months != 0 {
            d2.mo = d1.mo;
            d2.valid_jd = false;
            d2.compute_jd();
        }
        while d1.ijd > d2.ijd {
            months -= 1;
            if months < 0 {
                months = 11;
                years -= 1;
            }
            d2.mo += 1;
            if d2.mo > 12 {
                d2.mo = 1;
                d2.y += 1;
            }
            d2.valid_jd = false;
            d2.compute_jd();
        }
        d1.ijd = d2.ijd - d1.ijd;
        d1.ijd += TIMEDIFF_EPOCH_MS;
    }
    clear_ymd_hms_tz(&mut d1);
    d1.compute_ymd_hms();
    Value::Text(format!(
        "{sign}{years:04}-{months:02}-{:02} {:02}:{:02}:{:06.3}",
        d1.d - 1,
        d1.h,
        d1.mi,
        d1.s
    ))
}

/// Days after the most recent January 1 (0-based day of year).
fn days_after_jan01(p: &DateTime) -> i32 {
    let mut jan01 = p.clone();
    jan01.valid_jd = false;
    jan01.mo = 1;
    jan01.d = 1;
    jan01.compute_jd();
    ((p.ijd - jan01.ijd + HALF_DAY_MS) / MS_PER_DAY) as i32
}

/// Days after the most recent Monday (0 = Monday).
fn days_after_monday(p: &DateTime) -> i32 {
    ((p.ijd + HALF_DAY_MS) / MS_PER_DAY % 7) as i32
}

/// Days after the most recent Sunday (0 = Sunday).
fn days_after_sunday(p: &DateTime) -> i32 {
    ((p.ijd + 129_600_000) / MS_PER_DAY % 7) as i32
}

/// C-style `%.*g` formatting.
fn format_g(value: f64, precision: usize) -> String {
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0".into()
        } else {
            "0".into()
        };
    }
    if !value.is_finite() {
        return format!("{value}");
    }
    let p = precision.max(1);
    let sci = format!("{:.*e}", p - 1, value);
    let (mantissa, exp_str) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp_str.parse().unwrap_or(0);
    let neg = mantissa.starts_with('-');
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    if exp < -4 || exp >= p as i32 {
        out.push(digits.as_bytes()[0] as char);
        let rest = digits[1..].trim_end_matches('0');
        if !rest.is_empty() {
            out.push('.');
            out.push_str(rest);
        }
        out.push('e');
        out.push(if exp < 0 { '-' } else { '+' });
        out.push_str(&format!("{:02}", exp.abs()));
    } else {
        let dec = p as i32 - 1 - exp;
        if dec <= 0 {
            out.push_str(&digits);
            for _ in 0..(-dec) {
                out.push('0');
            }
        } else {
            let dec = dec as usize;
            if digits.len() > dec {
                out.push_str(&digits[..digits.len() - dec]);
                out.push('.');
                out.push_str(&digits[digits.len() - dec..]);
            } else {
                out.push_str("0.");
                for _ in 0..(dec - digits.len()) {
                    out.push('0');
                }
                out.push_str(&digits);
            }
            while out.ends_with('0') {
                out.pop();
            }
            if out.ends_with('.') {
                out.pop();
            }
        }
    }
    out
}

#[allow(clippy::too_many_lines)]
fn strftime_func(args: &[Value], now_ms: i64) -> Value {
    if args.is_empty() {
        return Value::Null;
    }
    let Some(fmt) = value_as_text(&args[0]) else {
        return Value::Null;
    };
    let Some(mut x) = is_date(&args[1..], now_ms) else {
        return Value::Null;
    };
    x.compute_jd();
    x.compute_ymd_hms();
    let bytes = fmt.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    let mut j = 0;
    while i < bytes.len() {
        if bytes[i] != b'%' {
            i += 1;
            continue;
        }
        if j < i {
            out.push_str(&fmt[j..i]);
        }
        i += 1;
        j = i + 1;
        if i >= bytes.len() || !bytes[i].is_ascii() {
            return Value::Null;
        }
        match bytes[i] {
            b'd' => out.push_str(&format!("{:02}", x.d)),
            b'e' => out.push_str(&format!("{:2}", x.d)),
            // glibc rounds ties away from zero; Rust rounds to even.
            b'f' => {
                let milliseconds = (x.s * 1000.0 + 0.5).floor() as i64;
                out.push_str(&format!(
                    "{:02}.{:03}",
                    milliseconds / 1000,
                    milliseconds % 1000
                ));
            }
            b'F' => {
                append_year(&mut out, x.y);
                out.push_str(&format!("-{:02}-{:02}", x.mo, x.d));
            }
            b'G' => {
                let mut y = x.clone();
                y.ijd += i64::from(3 - days_after_monday(&x)) * MS_PER_DAY;
                y.valid_ymd = false;
                y.compute_ymd();
                append_year(&mut out, y.y);
            }
            b'g' => {
                let mut y = x.clone();
                y.ijd += i64::from(3 - days_after_monday(&x)) * MS_PER_DAY;
                y.valid_ymd = false;
                y.compute_ymd();
                let abs = if y.y < 0 { -y.y } else { y.y };
                out.push_str(&format!("{:02}", abs % 100));
            }
            b'H' => out.push_str(&format!("{:02}", x.h)),
            b'k' => out.push_str(&format!("{:2}", x.h)),
            b'I' | b'l' => {
                let mut h = x.h;
                if h > 12 {
                    h -= 12;
                }
                if h == 0 {
                    h = 12;
                }
                if bytes[i] == b'I' {
                    out.push_str(&format!("{h:02}"));
                } else {
                    out.push_str(&format!("{h:2}"));
                }
            }
            b'j' => out.push_str(&format!("{:03}", days_after_jan01(&x) + 1)),
            b'J' => out.push_str(&format_g(x.ijd as f64 / 86_400_000.0, 16)),
            b'm' => out.push_str(&format!("{:02}", x.mo)),
            b'M' => out.push_str(&format!("{:02}", x.mi)),
            b'p' => out.push_str(if x.h >= 12 { "PM" } else { "AM" }),
            b'P' => out.push_str(if x.h >= 12 { "pm" } else { "am" }),
            b'R' => out.push_str(&format!("{:02}:{:02}", x.h, x.mi)),
            b's' => {
                if x.use_subsec {
                    out.push_str(&format!(
                        "{:.3}",
                        (x.ijd - UNIX_EPOCH_JD_MS) as f64 / 1000.0
                    ));
                } else {
                    out.push_str(&(x.ijd / 1000 - 210_866_760_000).to_string());
                }
            }
            b'S' => out.push_str(&format!("{:02}", x.s as i32)),
            b'T' => out.push_str(&format!("{:02}:{:02}:{:02}", x.h, x.mi, x.s as i32)),
            b'u' | b'w' => {
                let mut c = days_after_sunday(&x);
                if c == 0 && bytes[i] == b'u' {
                    c = 7;
                }
                out.push_str(&c.to_string());
            }
            b'U' => out.push_str(&format!(
                "{:02}",
                (days_after_jan01(&x) - days_after_sunday(&x) + 7) / 7
            )),
            b'V' => {
                let mut y = x.clone();
                y.ijd += i64::from(3 - days_after_monday(&x)) * MS_PER_DAY;
                y.valid_ymd = false;
                y.compute_ymd();
                out.push_str(&format!("{:02}", days_after_jan01(&y) / 7 + 1));
            }
            b'W' => out.push_str(&format!(
                "{:02}",
                (days_after_jan01(&x) - days_after_monday(&x) + 7) / 7
            )),
            b'Y' => append_year(&mut out, x.y),
            b'%' => out.push('%'),
            _ => return Value::Null,
        }
        i += 1;
    }
    if j < i {
        out.push_str(&fmt[j..i]);
    }
    Value::Text(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> Value {
        Value::Text(s.to_string())
    }

    fn call(name: &str, args: &[Value]) -> Value {
        date_function(name, args, 0)
    }

    fn s(v: &str) -> Value {
        text(v)
    }

    fn r(v: f64) -> Value {
        Value::Real(v)
    }

    fn i(v: i64) -> Value {
        Value::Integer(v)
    }

    fn assert_text(name: &str, args: &[Value], expected: Option<&str>) {
        let got = call(name, args);
        match expected {
            Some(e) => assert_eq!(got, s(e), "{name}({args:?})"),
            None => assert_eq!(got, Value::Null, "{name}({args:?})"),
        }
    }

    #[test]
    fn input_formats() {
        assert_text("date", &[s("2024-02-29")], Some("2024-02-29"));
        assert_text("date", &[s("2024-02-30")], Some("2024-03-01"));
        assert_text("date", &[s("2024-13-01")], None);
        assert_text("date", &[s("2024-00-10")], None);
        assert_text("date", &[s("2024-01-32")], None);
        assert_text("date", &[s("2024-1-1")], None);
        assert_text("date", &[s("-0001-01-01")], Some("-0001-01-01"));
        assert_text("date", &[s("0000-01-01")], Some("0000-01-01"));
        assert_text("date", &[s("9999-12-31")], Some("9999-12-31"));
        assert_text("date", &[s("10000-01-01")], None);
        assert_text("date", &[s("2024-01-01T12:00")], Some("2024-01-01"));
        assert_text("date", &[s("2024-01-01 ")], Some("2024-01-01"));
    }

    #[test]
    fn time_inputs() {
        assert_text("time", &[s("12:34:56.789")], Some("12:34:56"));
        assert_text("time", &[s("12:34")], Some("12:34:00"));
        assert_text("time", &[s("24:00")], Some("00:00:00"));
        assert_text("time", &[s("24:00:01")], None);
        assert_text("date", &[s("12:34")], Some("2000-01-01"));
    }

    #[test]
    fn timezone_inputs() {
        assert_text(
            "datetime",
            &[s("2024-01-01 12:00+05:30")],
            Some("2024-01-01 06:30:00"),
        );
        assert_text(
            "datetime",
            &[s("2024-01-01 12:00-05:30")],
            Some("2024-01-01 17:30:00"),
        );
        assert_text(
            "datetime",
            &[s("2024-01-01T12:00Z")],
            Some("2024-01-01 12:00:00"),
        );
        assert_text("datetime", &[s("2024-01-01 12:00:00+05")], None);
        assert_text("datetime", &[s("2024-01-01 12:00:00+05:3")], None);
        assert_text(
            "datetime",
            &[s("2024-01-01 12:00:00 +05:30")],
            Some("2024-01-01 06:30:00"),
        );
        assert_text(
            "datetime",
            &[s("2024-01-01 24:00:00")],
            Some("2024-01-02 00:00:00"),
        );
    }

    #[test]
    fn numeric_inputs() {
        assert_text("date", &[r(2_451_545.0)], Some("2000-01-01"));
        assert_text("date", &[s("2451545")], Some("2000-01-01"));
        assert_text("date", &[i(0)], Some("-4713-11-24"));
        assert_text("date", &[r(5_373_484.5)], None);
        assert_text("date", &[r(5_373_484.4)], Some("9999-12-31"));
        assert_text("date", &[i(-1)], None);
        assert_text("date", &[s("2451545"), s("unixepoch")], Some("1970-01-29"));
        assert_text("date", &[s("2451545"), s("julianday")], Some("2000-01-01"));
        assert_text(
            "datetime",
            &[i(1_700_000_000), s("unixepoch")],
            Some("2023-11-14 22:13:20"),
        );
        assert_text(
            "datetime",
            &[i(1_700_000_000), s("auto")],
            Some("2023-11-14 22:13:20"),
        );
        assert_text(
            "datetime",
            &[i(2_451_545), s("auto")],
            Some("2000-01-01 12:00:00"),
        );
        assert_text("datetime", &[s("2024-01-01"), s("julianday")], None);
        assert_text("datetime", &[i(1_700_000_000), s("julianday")], None);
    }

    #[test]
    fn simple_modifiers() {
        let base = s("2024-01-31 10:20:30.500");
        assert_text(
            "datetime",
            &[base.clone(), s("+1 day")],
            Some("2024-02-01 10:20:30"),
        );
        assert_text(
            "datetime",
            &[base.clone(), s("-1 day")],
            Some("2024-01-30 10:20:30"),
        );
        assert_text(
            "datetime",
            &[base.clone(), s("+1.5 days")],
            Some("2024-02-01 22:20:30"),
        );
        assert_text(
            "datetime",
            &[base.clone(), s("+1 hour")],
            Some("2024-01-31 11:20:30"),
        );
        assert_text(
            "datetime",
            &[base.clone(), s("-90 minutes")],
            Some("2024-01-31 08:50:30"),
        );
        assert_text(
            "datetime",
            &[base, s("+30 seconds")],
            Some("2024-01-31 10:21:00"),
        );
    }

    #[test]
    fn month_year_normalization() {
        let base = s("2024-01-31 10:20:30.500");
        assert_text(
            "datetime",
            &[base.clone(), s("+1 month")],
            Some("2024-03-02 10:20:30"),
        );
        assert_text(
            "datetime",
            &[base.clone(), s("+1 year")],
            Some("2025-01-31 10:20:30"),
        );
        assert_text(
            "datetime",
            &[base.clone(), s("+1.5 months")],
            Some("2024-03-17 10:20:30"),
        );
        assert_text(
            "datetime",
            &[base.clone(), s("+1.5 years")],
            Some("2025-08-01 22:20:30"),
        );
        assert_text(
            "datetime",
            &[base.clone(), s("-0.5 months")],
            Some("2024-01-16 10:20:30"),
        );
        assert_text(
            "datetime",
            &[base, s("-0.5 years")],
            Some("2023-08-01 22:20:30"),
        );
        assert_text(
            "date",
            &[s("2024-01-31"), s("+1 month")],
            Some("2024-03-02"),
        );
        assert_text("date", &[s("2024-02-29"), s("+1 year")], Some("2025-03-01"));
        assert_text(
            "datetime",
            &[s("2024-01-31"), s("+1 month"), s("floor")],
            Some("2024-02-29 00:00:00"),
        );
        assert_text(
            "datetime",
            &[s("2024-01-31"), s("+1 month"), s("ceiling")],
            Some("2024-03-02 00:00:00"),
        );
    }

    #[test]
    fn start_of_modifiers() {
        let base = s("2024-01-31 10:20:30.500");
        assert_text(
            "datetime",
            &[base.clone(), s("start of month")],
            Some("2024-01-01 00:00:00"),
        );
        assert_text(
            "datetime",
            &[base.clone(), s("start of year")],
            Some("2024-01-01 00:00:00"),
        );
        assert_text(
            "datetime",
            &[base.clone(), s("start of day")],
            Some("2024-01-31 00:00:00"),
        );
        assert_text(
            "datetime",
            &[base.clone(), s("end of month")],
            Some("2024-01-31 23:59:59"),
        );
        assert_text(
            "datetime",
            &[base.clone(), s("end of year")],
            Some("2024-12-31 23:59:59"),
        );
        assert_text(
            "datetime",
            &[base, s("end of day")],
            Some("2024-01-31 23:59:59"),
        );
    }

    #[test]
    fn weekday_modifier() {
        assert_text(
            "date",
            &[s("2024-01-01"), s("weekday 0")],
            Some("2024-01-07"),
        );
        assert_text(
            "date",
            &[s("2024-01-01"), s("weekday 1")],
            Some("2024-01-01"),
        );
        assert_text(
            "date",
            &[s("2024-01-01"), s("weekday 3")],
            Some("2024-01-03"),
        );
        assert_text(
            "date",
            &[s("2024-01-01"), s("weekday 6")],
            Some("2024-01-06"),
        );
        assert_text(
            "date",
            &[s("2024-01-01"), s("weekday -1")],
            Some("2024-01-01"),
        );
        assert_text(
            "date",
            &[s("2024-01-01"), s("weekday -0")],
            Some("2023-12-31"),
        );
        assert_text("date", &[s("2024-01-01"), s("weekday 7")], None);
        assert_text("date", &[s("2024-01-01"), s("weekday 1.5")], None);
    }

    #[test]
    fn subsec_and_fractional_output() {
        let base = s("2024-01-31 10:20:30.500");
        assert_text(
            "datetime",
            &[base.clone(), s("subsec")],
            Some("2024-01-31 10:20:30.500"),
        );
        assert_text(
            "time",
            &[base.clone(), s("subsecond")],
            Some("10:20:30.500"),
        );
        assert_eq!(
            call("unixepoch", &[base, s("subsec")]),
            Value::Real(1_706_696_430.5)
        );
        assert_text(
            "datetime",
            &[s("2024-02-30"), s("floor")],
            Some("2024-02-29 00:00:00"),
        );
        assert_text(
            "datetime",
            &[s("2024-02-30"), s("ceiling")],
            Some("2024-03-01 00:00:00"),
        );
    }

    #[test]
    fn time_shift_modifiers() {
        let base = s("2024-01-31 10:20:30.500");
        assert_text(
            "datetime",
            &[base.clone(), s("+05:30")],
            Some("2024-01-31 15:50:30"),
        );
        assert_text(
            "datetime",
            &[base.clone(), s("-01:15")],
            Some("2024-01-31 09:05:30"),
        );
        assert_text(
            "datetime",
            &[base.clone(), s("+12:34:56.789")],
            Some("2024-01-31 22:55:27"),
        );
        assert_text(
            "datetime",
            &[base, s("-00:00:30")],
            Some("2024-01-31 10:20:00"),
        );
    }

    #[test]
    fn ymd_shift_modifiers() {
        let base = s("2024-01-31 10:20:30.500");
        assert_text(
            "datetime",
            &[base.clone(), s("+2024-01-01")],
            Some("4048-03-03 10:20:30"),
        );
        assert_text(
            "datetime",
            &[base.clone(), s("-0001-02-03")],
            Some("2022-11-28 10:20:30"),
        );
        assert_text(
            "datetime",
            &[base.clone(), s("+0001-02-03 04:05")],
            Some("2025-04-03 14:25:30"),
        );
        assert_text(
            "datetime",
            &[s("2024-01-31"), s("+0000-01-31"), s("floor")],
            None,
        );
        assert_text(
            "datetime",
            &[base, s("+1 day"), s("start of month"), s("-1 hour")],
            Some("2024-01-31 23:00:00"),
        );
    }

    #[test]
    fn timezone_modifiers_state_machine() {
        let base = s("2024-01-31 10:20:30.500");
        let plain = call("datetime", std::slice::from_ref(&base));
        // Repeating a modifier is idempotent.
        assert_eq!(
            call("datetime", &[base.clone(), s("localtime")]),
            call("datetime", &[base.clone(), s("localtime"), s("localtime")])
        );
        assert_eq!(
            call("datetime", &[base.clone(), s("utc")]),
            call("datetime", &[base.clone(), s("utc"), s("utc")])
        );
        // localtime and utc are inverses in either order.
        assert_eq!(
            call("datetime", &[base.clone(), s("localtime"), s("utc")]),
            plain
        );
        assert_eq!(call("datetime", &[base, s("utc"), s("localtime")]), plain);
        // A value parsed with an explicit Z is already UTC, so `utc` is a
        // no-op but `localtime` still applies.
        let zulu = s("2024-01-31T10:20:30Z");
        assert_eq!(
            call("datetime", &[zulu.clone(), s("utc")]),
            call("datetime", &[zulu])
        );
    }

    #[test]
    fn timediff_results() {
        let td = |a: &str, b: &str| call("timediff", &[s(a), s(b)]);
        assert_eq!(
            td("2024-01-01", "2023-12-31"),
            s("+0000-00-01 00:00:00.000")
        );
        assert_eq!(
            td("2023-12-31", "2024-01-01"),
            s("-0000-00-01 00:00:00.000")
        );
        assert_eq!(
            td("2024-03-01 10:00:00", "2024-01-31 08:30:30.500"),
            s("+0000-00-30 01:29:29.500")
        );
        assert_eq!(
            td("2024-01-31 08:30:30.500", "2024-03-01 10:00:00"),
            s("-0000-01-01 01:29:29.500")
        );
        assert_eq!(
            td("2000-01-01 12:00:00", "1999-01-01 12:00:00"),
            s("+0001-00-00 00:00:00.000")
        );
        assert_eq!(
            td("2024-02-29", "2024-01-31"),
            s("+0000-00-29 00:00:00.000")
        );
        assert_eq!(
            td("2024-01-31", "2024-02-29"),
            s("-0000-00-29 00:00:00.000")
        );
        assert_eq!(
            td("2024-05-17 13:45:12.678", "2024-05-17 13:45:11.5"),
            s("+0000-00-00 00:00:01.178")
        );
        assert_eq!(
            td("9999-12-31", "0000-01-01"),
            s("+9999-11-30 00:00:00.000")
        );
        assert_eq!(
            td("2024-01-01", "2024-02-30"),
            s("-0000-02-00 00:00:00.000")
        );
        assert_eq!(
            call("timediff", &[s("2024-01-01"), Value::Null]),
            Value::Null
        );
        assert_eq!(
            call("timediff", &[Value::Null, s("2024-01-01")]),
            Value::Null
        );
        assert_eq!(call("timediff", &[s("2024-01-01")]), Value::Null);
        assert_eq!(
            call(
                "timediff",
                &[Value::Real(2_460_447.5), Value::Real(2_460_446.5)]
            ),
            s("+0000-00-01 00:00:00.000")
        );
    }

    #[test]
    fn invalid_modifiers() {
        let base = s("2024-01-31 10:20:30.500");
        assert_text("datetime", &[base.clone(), s("bogus")], None);
        assert_text("datetime", &[base.clone(), s("+1 day"), s("bogus")], None);
        assert_text("datetime", &[base, s("+1 fortnight")], None);
    }

    #[test]
    fn julianday_and_unixepoch() {
        assert_eq!(
            call("julianday", &[s("2000-01-01 12:00:00")]),
            Value::Real(2_451_545.0)
        );
        assert_eq!(
            call("unixepoch", &[s("1970-01-01 00:00:00")]),
            Value::Integer(0)
        );
        assert_eq!(
            call("unixepoch", &[s("2024-02-29 13:05:06")]),
            Value::Integer(1_709_211_906)
        );
        assert_eq!(
            call("unixepoch", &[s("2024-02-29 13:05:06.789"), s("subsec")]),
            Value::Real(1_709_211_906.789)
        );
    }

    #[test]
    fn strftime_all_specifiers() {
        assert_text(
            "strftime",
            &[
                s(
                    "%d %e %f %F %G %g %H %I %j %J %k %l %m %M %p %P %R %s %S %T %u %U %V %w %W %Y %%",
                ),
                s("2024-02-29 13:05:06.789"),
            ],
            Some(
                "29 29 06.789 2024-02-29 2024 24 13 01 060 2460370.045217465 13  1 02 05 PM pm 13:05 1709211906 06 13:05:06 4 08 09 4 09 2024 %",
            ),
        );
    }

    #[test]
    fn strftime_fraction_rounds_ties_away_from_zero() {
        // glibc's %.3f rounds exact ties up; Rust's formatter rounds to even.
        assert_text(
            "strftime",
            &[s("%f"), s("2000-01-01 00:00:00.0625")],
            Some("00.063"),
        );
        assert_text(
            "strftime",
            &[s("%f"), s("2000-01-01 00:00:12.0625")],
            Some("12.063"),
        );
    }

    #[test]
    fn real_arguments_render_like_sqlite() {
        // sqlite3_value_text on a REAL uses the shell's float formatting.
        assert_text(
            "strftime",
            &[Value::Real(24.0), s("2024-01-01")],
            Some("24.0"),
        );
    }

    #[test]
    fn vertical_tab_and_embedded_nul() {
        // The vertical tab is whitespace for SQLite.
        assert_text(
            "datetime",
            &[s("2024-01-01\u{b}12:00")],
            Some("2024-01-01 12:00:00"),
        );
        // C strings stop at the first NUL.
        assert_text("date", &[s("2451545\u{0}abc")], Some("2000-01-01"));
    }

    #[test]
    fn strftime_iso_week() {
        assert_text(
            "strftime",
            &[s("%G %g %V %U %W %j %u %w"), s("2021-01-01 00:00:00")],
            Some("2020 20 53 00 00 001 5 5"),
        );
        assert_text(
            "strftime",
            &[s("%G %g %V %U %W %j %u %w"), s("2020-12-31 00:00:00")],
            Some("2020 20 53 52 52 366 4 4"),
        );
        assert_text(
            "strftime",
            &[s("%G %g %V %U %W %j %u %w"), s("2024-01-01 00:00:00")],
            Some("2024 24 01 00 01 001 1 1"),
        );
        assert_text(
            "strftime",
            &[s("%G %g %V %U %W %j %u %w"), s("2019-12-30 00:00:00")],
            Some("2020 20 01 52 52 364 1 1"),
        );
    }

    #[test]
    fn strftime_misc() {
        assert_text(
            "strftime",
            &[s("%f %J %s"), s("1970-01-01 00:00:00")],
            Some("00.000 2440587.5 0"),
        );
        assert_text(
            "strftime",
            &[s("%f %J %s"), s("2024-02-29 13:05:06.789"), s("subsec")],
            Some("06.789 2460370.045217465 1709211906.789"),
        );
        assert_text(
            "strftime",
            &[s("%e|%k|%l|%I|%H"), s("2024-02-29 05:05:06")],
            Some("29| 5| 5|05|05"),
        );
        assert_text(
            "strftime",
            &[s("%p|%P|%R|%T"), s("2024-02-29 13:05:06")],
            Some("PM|pm|13:05|13:05:06"),
        );
        assert_text("strftime", &[s("%d"), s("2024-02-29"), s("bogus")], None);
        assert_text("strftime", &[s("%Q"), s("2024-02-29")], None);
        assert_text("strftime", &[s("%"), s("2024-02-29")], None);
        assert_text("strftime", &[s("abc"), s("2024-02-29")], Some("abc"));
    }

    #[test]
    fn invalid_values() {
        assert_text("date", &[Value::Null], None);
        assert_text("date", &[s("not a date")], None);
        assert_text("date", &[], None); // now_ms is 0 here
        assert_eq!(date_function("nope", &[s("2024-01-01")], 0), Value::Null);
        assert_text("date", &[s("2024-01-01"), Value::Null], None);
    }

    #[test]
    fn now_uses_supplied_time() {
        // 2000-01-01 12:00:00 as iJD.
        let now = 2_451_545 * MS_PER_DAY;
        assert_eq!(date_function("date", &[s("now")], now), s("2000-01-01"));
        assert_eq!(
            date_function("datetime", &[s("now"), s("+1 day")], now),
            s("2000-01-02 12:00:00")
        );
        assert_eq!(date_function("date", &[], now), s("2000-01-01"));
    }

    #[test]
    fn julian_day_bounds() {
        // Minimum valid iJD is Julian day 0.
        assert_eq!(
            date_function("julianday", &[Value::Integer(0)], 0),
            Value::Real(0.0)
        );
        // 9999-12-31 23:59:59.999 is the maximum.
        let max = s("9999-12-31 23:59:59.999");
        assert_eq!(
            date_function("datetime", &[max], 0),
            s("9999-12-31 23:59:59")
        );
    }
}
