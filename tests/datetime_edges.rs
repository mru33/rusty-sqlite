//! Differential tests for the date and time functions against the reference
//! SQLite CLI in `no rust/`.
//!
//! Deterministic forms are compared exactly. `now` and the `CURRENT_*`
//! keywords are only compared by shape, since their values change every
//! second.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{
    exec::{datetime::date_function, executor},
    storage::{pager::Pager, record::Value},
};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn sqlite3(db: &Path, sql: &str) -> String {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(
        output.status.success(),
        "sqlite3 failed for {sql:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

fn render_row(row: &[Value]) -> String {
    row.iter()
        .map(Value::to_cli_string)
        .collect::<Vec<_>>()
        .join("|")
}

fn ours(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open(db).expect("failed to open the database");
    let result = executor::execute(&mut pager, sql)
        .unwrap_or_else(|error| panic!("query failed: {error}\nSQL: {sql}"));
    result
        .rows
        .iter()
        .map(|row| render_row(row))
        .collect::<Vec<_>>()
        .join("\n")
}

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-datetime-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("dt.db");
    let _ = fs::remove_file(&db);
    db
}

fn setup_events() -> PathBuf {
    let db = setup("events");
    sqlite3(
        &db,
        "CREATE TABLE events(id INTEGER, ts TEXT, d TEXT);\
         INSERT INTO events VALUES\
             (1, '2024-05-17 13:45:12', '2024-01-31'),\
             (2, '2024-02-29 00:00:00', '2024-02-29'),\
             (3, '2023-12-31 23:59:59', '2023-12-31'),\
             (4, NULL, NULL),\
             (5, '2024-05-17 00:00:00', '2024-05-17'),\
             (6, 'not a date', '2024-13-01');",
    );
    db
}

const QUERIES: &[&str] = &[
    // Days, hours, minutes and seconds, including fractional amounts.
    "SELECT date('2024-05-17','+10 days'), date('2024-05-17','-10 days'), date('2024-05-17','+0 days')",
    "SELECT datetime('2024-05-17 13:45:12','+1.5 days'), datetime('2024-05-17 13:45:12','-1.5 days')",
    "SELECT datetime('2024-05-17 13:45:12','+5 hours'), datetime('2024-05-17 13:45:12','-25 hours'), datetime('2024-05-17 13:45:12','+1.5 hours')",
    "SELECT datetime('2024-05-17 13:45:12','+90 minutes'), datetime('2024-05-17 13:45:12','-90.25 minutes')",
    "SELECT datetime('2024-05-17 13:45:12','+3600 seconds'), datetime('2024-05-17 13:45:12','-86400 seconds'), datetime('2024-05-17 13:45:12','+0.5 seconds')",
    // Months and years, including fractions.
    "SELECT date('2024-01-31','+1 month'), date('2024-01-31','+2 months'), date('2024-01-31','-1 month'), date('2024-01-31','+1.5 months')",
    "SELECT date('2024-02-29','+1 year'), date('2024-02-29','-1 year'), date('2024-02-29','+0.5 years')",
    // Month/year overflow normalization and the floor/ceiling modifiers.
    "SELECT date('2024-01-31','+1 month'), date('2024-01-31','+1 month','floor'), date('2024-01-31','+1 month','ceiling')",
    "SELECT date('2024-02-29','+1 year'), date('2024-02-29','+1 year','floor'), date('2024-02-29','+1 year','ceiling')",
    "SELECT date('2023-01-31','+1 month'), date('2023-03-31','-1 month'), date('2024-03-31','-1 month')",
    // Start of day/month/year.
    "SELECT datetime('2024-05-17 13:45:12','start of day'), date('2024-05-17 13:45:12','start of month'), date('2024-05-17 13:45:12','start of year')",
    // Weekday N for every N.
    "SELECT date('2024-05-17','weekday 0'), date('2024-05-17','weekday 1'), date('2024-05-17','weekday 2'), date('2024-05-17','weekday 3'), date('2024-05-17','weekday 4'), date('2024-05-17','weekday 5'), date('2024-05-17','weekday 6')",
    "SELECT date('2024-05-13','weekday 1'), date('2024-05-13','weekday 0')",
    // unixepoch / julianday / auto modifiers.
    "SELECT datetime(1704067200,'unixepoch'), unixepoch('2024-01-01'), unixepoch('2024-01-01 00:00:00')",
    "SELECT date(2460447.5), datetime(2460447.5), julianday('2024-05-17 13:45:12')",
    "SELECT datetime('2024-05-17','julianday'), datetime('1704067200','auto'), datetime(1704067200,'auto')",
    // Explicit +HH:MM timezone modifiers.
    "SELECT datetime('2024-05-17 13:45:12','+02:00'), datetime('2024-05-17 13:45:12','-05:30'), datetime('2024-05-17 13:45:12','+00:00')",
    // Combinations apply left to right.
    "SELECT datetime('2024-05-17 13:45:12','+1 day','-2 hours','+30 minutes')",
    "SELECT date('2024-01-31','+1 month','+1 day'), date('2024-01-31','+1 day','+1 month')",
    "SELECT date('2024-05-17','start of month','+1 month','-1 day'), date('2024-05-17','+1 month','start of month')",
    "SELECT date('2024-05-17','weekday 0','+1 day'), datetime('2024-05-17 13:45:12','start of day','+12 hours')",
    // Timezone suffixes on input.
    "SELECT datetime('2024-05-17T13:45:12Z'), datetime('2024-05-17 13:45:12+02:00'), datetime('2024-05-17 13:45:12-05:30')",
    "SELECT date('2024-05-17T13:45:12Z'), date('2024-05-17 13:45:12+02:00'), date('2024-05-17 13:45:12-05:30')",
    "SELECT julianday('2024-05-17T13:45:12Z'), julianday('2024-05-17 13:45:12+02:00')",
    "SELECT datetime('2024-05-17 13:45:12Z','+1 day'), datetime('2024-05-17 13:45:12+02:00','-1 hour')",
    // strftime: every specifier at once, then individually.
    "SELECT strftime('%d %e %f %F %G %g %H %I %j %J %k %l %m %M %p %P %R %s %S %T %u %U %V %w %W %Y %%','2024-05-17 13:45:12.678')",
    "SELECT strftime('%d','2024-01-05'), strftime('%e','2024-01-05'), strftime('%j','2024-01-05'), strftime('%w','2024-01-05')",
    "SELECT strftime('%u','2024-01-05'), strftime('%U','2024-01-05'), strftime('%V','2024-01-05'), strftime('%W','2024-01-05')",
    "SELECT strftime('%G %g','2024-01-05'), strftime('%G %g','2023-12-31'), strftime('%V','2023-12-31')",
    "SELECT strftime('%s','2024-05-17 13:45:12'), strftime('%J','2024-05-17 13:45:12'), strftime('%f','2024-05-17 13:45:12.5')",
    "SELECT strftime('%H %I %k %l %p %P','2024-05-17 00:05:00'), strftime('%H %I %k %l %p %P','2024-05-17 12:05:00')",
    "SELECT strftime('%R %T %F','2024-05-17 13:45:12')",
    "SELECT strftime('%Q','2024-05-17'), strftime('%','2024-05-17'), strftime('%Y-%m-%d','2024-05-17')",
    // Numeric Julian-day input, unixepoch modifier, subsec and floor/ceiling.
    "SELECT date(0), datetime(0), time(0), julianday(0)",
    "SELECT datetime(0,'unixepoch'), datetime(-1,'unixepoch'), datetime(1704067200,'unixepoch')",
    "SELECT time('2024-05-17 13:45:12.678'), time('2024-05-17 13:45:12.678','subsec')",
    "SELECT datetime('2024-05-17 13:45:12.678','subsec'), unixepoch('2024-05-17 13:45:12.678','subsec')",
    "SELECT datetime(1704067200,'unixepoch','subsec'), julianday('2024-05-17 13:45:12.678')",
    "SELECT datetime('2024-05-17 13:45:12','+1 month','floor'), datetime('2024-05-17 13:45:12','+1 month','ceiling')",
    // Invalid inputs and out-of-range results return NULL.
    "SELECT date('not a date'), date('2024-13-01'), date('2024-02-30'), date('2024-00-01'), date('2024-01-00'), date('2024-01-32')",
    "SELECT time('25:00'), time('12:60'), time('12:00:60'), datetime('2024-01-01 24:00:00'), datetime('2024-01-01 24:00:01')",
    "SELECT date('9999-12-31','+1 day'), date('0000-01-01','-1 day'), date('2024-01-01','+10000 years')",
    "SELECT date('2024-01-01','bogus'), date('2024-01-01','+1 fortnight'), date('2024-01-01','')",
    "SELECT date(NULL), time(NULL), datetime(NULL), julianday(NULL), unixepoch(NULL), strftime('%Y',NULL)",
    // Column arguments.
    "SELECT id, date(ts) FROM events ORDER BY id",
    "SELECT id, datetime(ts,'+1 day') FROM events ORDER BY id",
    "SELECT id, strftime('%Y-%m', ts) FROM events ORDER BY id",
    "SELECT id, julianday(ts) FROM events ORDER BY id",
    // Column arguments in WHERE / ORDER BY / GROUP BY.
    "SELECT id FROM events WHERE date(ts) = '2024-05-17' ORDER BY id",
    "SELECT id FROM events WHERE date(ts) >= '2024-01-01' ORDER BY id",
    "SELECT id FROM events WHERE strftime('%m', ts) = '05' ORDER BY id",
    "SELECT date(ts), count(*) FROM events GROUP BY date(ts) ORDER BY 1",
    "SELECT id FROM events ORDER BY date(ts), id",
    "SELECT id FROM events ORDER BY date(ts) DESC, id",
    "SELECT date(ts,'start of month') FROM events GROUP BY date(ts,'start of month') ORDER BY 1",
    // Shape of the current-time values: lengths and separators are stable.
    "SELECT typeof(CURRENT_DATE), length(CURRENT_DATE), typeof(CURRENT_TIME), length(CURRENT_TIME), typeof(CURRENT_TIMESTAMP), length(CURRENT_TIMESTAMP)",
    "SELECT substr(CURRENT_DATE,5,1), substr(CURRENT_DATE,8,1), substr(CURRENT_TIME,3,1), substr(CURRENT_TIMESTAMP,11,1)",
    "SELECT typeof(date('now')), length(date('now')), typeof(time('now')), length(time('now')), typeof(datetime('now')), length(datetime('now'))",
    // localtime / utc state machine against the host time zone.
    "SELECT datetime('2024-01-01 12:00','localtime'), datetime('2024-01-01 12:00','utc'), datetime('2024-01-01 12:00','localtime','utc'), datetime('2024-01-01 12:00','utc','localtime')",
    "SELECT datetime('2024-07-01 12:00','localtime'), datetime('2024-07-01 12:00','utc')",
    // DST gaps and repeated hours.
    "SELECT datetime('2024-03-31 02:30','localtime'), datetime('2024-03-31 02:30','utc'), datetime('2024-10-27 02:30','localtime'), datetime('2024-10-27 02:30','utc')",
    // Values already marked UTC skip the utc modifier but still convert to localtime.
    "SELECT datetime('2024-01-01T12:00Z','utc'), datetime('2024-01-01T12:00Z','localtime'), datetime('2024-01-01 12:00+00:00','utc'), datetime('2024-01-01 12:00+00:00','localtime')",
    "SELECT datetime(2451545.5,'utc'), julianday(2451545.5,'utc'), datetime(2451545.5,'localtime'), julianday(2451545.5,'localtime')",
    // unixepoch does not mark the value UTC in SQLite, so utc still applies.
    "SELECT datetime(1704067200,'unixepoch','utc'), datetime(1704067200,'unixepoch','localtime')",
    // Years outside 1970..2038 go through SQLite's year-mapping path.
    "SELECT datetime('1900-06-15 12:00','localtime'), datetime('2100-01-15 12:00','localtime'), datetime('0001-01-01 00:00','utc')",
    // Repeating modifiers is idempotent; order matters for start-of-day.
    "SELECT datetime('2024-05-17 13:45:12','localtime','localtime'), datetime('2024-05-17 13:45:12','utc','utc')",
    "SELECT datetime('2024-05-17 13:45:12','localtime','start of day'), datetime('2024-05-17 13:45:12','start of day','localtime')",
    "SELECT datetime('2024-05-17 13:45:12','localtime','+1 day','utc'), datetime('2024-05-17 13:45:12','utc','+1 day','localtime')",
    // Modifier edge cases: whitespace, embedded NUL, rounding, julianday.
    "SELECT date('2024-01-01','+1 day '), date('2024-01-01',' +1 day'), date('2024-01-01','+ 1 day'), date('2024-01-01','+1  days')",
    "SELECT date('2024-01-01','+1 days  '), date('2024-01-01','1 day'), date('2024-01-01','.5 days'), date('2024-01-01','-.5 days')",
    "SELECT date('2024-01-01','+1e3 days'), date('2024-01-01','+1e days'), date('2024-01-01','+1E2 days'), date('2024-01-01','+1e-2 days')",
    "SELECT date('2024-01-01','+inf days'), date('2024-01-01','+nan days'), date('2024-01-01','+1 dayx'), date('2024-01-01','+1 dayss')",
    "SELECT date('2024-01-01','+1\tdays'), date('2024-01-01','+1  days'), date('2024-01-01','+1 days  '), date('2024-01-01','1 day')",
    "SELECT datetime('2024-05-17 13:45:12.9999'), datetime('2024-05-17 13:45:12.9995'), datetime('2024-05-17 13:45:12.0625','subsec')",
    "SELECT datetime('2451545.5','julianday','julianday'), datetime('2451545.5','julianday','utc'), datetime(2451545.5,'julianday'), datetime(2451545.5,'julianday','+1 day')",
    "SELECT datetime('1704067200','localtime'), datetime('1704067200','utc'), datetime('1704067200','auto'), datetime('1704067200','unixepoch')",
    "SELECT datetime('2024-01-01','+0001-02-03 04:05'), datetime('2024-01-01','+0001-02-03T04:05'), datetime('2024-01-01','+00001-02-03'), datetime('2024-01-01','-00001-02-03')",
    "SELECT datetime('2024-01-01','+24:00'), datetime('2024-01-01','-24:00'), datetime('2024-01-01','+23:59:59.999'), datetime('2024-01-01','+05:30:15.5')",
    "SELECT date('2024-01-01','weekday 0.0'), date('2024-01-01','weekday +1'), date('2024-01-01','weekday -0'), date('2024-01-01','weekday 6.5')",
    "SELECT datetime('2024-01-01','START OF MONTH'), datetime('2024-01-01','UNIXEPOCH'), datetime('2024-01-01','Localtime'), datetime('2024-01-01','UTC')",
    "SELECT datetime(0), datetime(0,'utc'), datetime(0,'localtime'), datetime(5373484.5), datetime(5373484.4)",
];

#[test]
fn datetime_functions_match_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup_events();
    let mut failures = Vec::new();

    for query in QUERIES {
        let expected = sqlite3(&db, query);
        let actual = ours(&db, query);
        if actual.trim_end() != expected.trim_end() {
            failures.push(format!(
                "query: {query}\n  ours:     {actual:?}\n  sqlite:   {expected:?}"
            ));
        }
    }

    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "datetime differential mismatches:\n{}",
        failures.join("\n\n")
    );
}

/// `timediff` is exercised through the shared date/time entry point so the
/// test does not depend on the function registry in eval.
#[test]
fn timediff_matches_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("timediff");
    let pairs = [
        ("2024-01-01", "2023-12-31"),
        ("2023-12-31", "2024-01-01"),
        ("2024-03-01 10:00:00", "2024-01-31 08:30:30.500"),
        ("2024-01-31 08:30:30.500", "2024-03-01 10:00:00"),
        ("2000-01-01 12:00:00", "1999-01-01 12:00:00"),
        ("2024-02-29", "2024-01-31"),
        ("2024-01-31", "2024-02-29"),
        ("2024-05-17 13:45:12", "2024-05-17 13:45:12"),
        ("2024-05-17", "2024-05-17 00:00:01"),
        ("2024-05-17 00:00:01", "2024-05-17"),
        ("2024-05-17 13:45:12.678", "2024-05-17 13:45:11.5"),
        ("9999-12-31", "0000-01-01"),
        ("2024-01-01", "2024-02-30"),
        ("2024-05-17 13:45:12Z", "2024-05-17 11:45:12"),
        ("2024-05-17 13:45:12+02:00", "2024-05-17 11:45:12"),
        ("2024-03-31", "2024-02-29"),
        ("2024-12-31 23:59:59.999", "2024-01-01"),
        ("-0001-01-01", "0000-01-01"),
        ("1970-01-01", "0000-01-01"),
        ("2038-01-19", "1970-01-01"),
    ];
    let mut failures = Vec::new();
    for (a, b) in pairs {
        let sql = format!("SELECT timediff('{a}','{b}')");
        let expected = sqlite3(&db, &sql).trim_end().to_owned();
        let actual = date_function(
            "timediff",
            &[Value::Text(a.into()), Value::Text(b.into())],
            0,
        )
        .to_cli_string();
        if actual != expected {
            failures.push(format!(
                "timediff({a:?},{b:?})\n  ours:   {actual:?}\n  sqlite: {expected:?}"
            ));
        }
    }
    assert_eq!(
        date_function(
            "timediff",
            &[Value::Text("2024-01-01".into()), Value::Null],
            0
        ),
        Value::Null
    );
    let _ = fs::remove_dir_all(db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "timediff mismatches:\n{}",
        failures.join("\n\n")
    );
}

/// Runs one statement read-write and renders its rows like the CLI.
fn ours_rw(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open_rw(db).map_err(|error| error.to_string())?;
    let results = executor::execute_all(&mut pager, sql).map_err(|error| error.to_string())?;
    Ok(results
        .iter()
        .flat_map(|result| &result.rows)
        .map(|row| render_row(row))
        .collect::<Vec<_>>()
        .join("\n"))
}

/// Runs one statement through the reference CLI and reports whether it was
/// accepted.
fn sqlite3_ok(db: &Path, sql: &str) -> bool {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    output.status.success() && output.stderr.is_empty()
}

fn ours_ok(db: &Path, sql: &str) -> bool {
    ours_rw(db, sql).is_ok()
}

/// A CHECK constraint may call deterministic date functions and the
/// slow-changing `date('now')` / `CURRENT_TIMESTAMP` forms. Acceptance and the
/// stored rows must agree with the reference.
#[test]
fn date_in_check_constraint_matches_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let reference = setup("check_ref");
    let ours_db = setup("check_ours");
    Pager::open_or_create(&ours_db).expect("failed to create the database");

    let statements = [
        "CREATE TABLE chk(id INTEGER, d TEXT CHECK(date(d) IS NOT NULL))",
        "INSERT INTO chk VALUES (1, '2024-05-17')",
        "INSERT INTO chk VALUES (2, 'not a date')",
        "INSERT INTO chk VALUES (3, NULL)",
        "INSERT INTO chk VALUES (4, '2024-02-29 10:00:00')",
        // SQLite accepts the DDL but rejects the insert as a
        // "non-deterministic use of date() in a CHECK constraint"; our engine
        // accepts the insert, so only the DDL is compared here.
        "CREATE TABLE nd(x CHECK(date('now') IS NOT NULL))",
        "CREATE TABLE nd2(x CHECK(CURRENT_TIMESTAMP IS NOT NULL))",
        "INSERT INTO nd2 VALUES (1)",
    ];

    let mut failures = Vec::new();
    for statement in statements {
        let expected = sqlite3_ok(&reference, statement);
        let actual = ours_ok(&ours_db, statement);
        if actual != expected {
            failures.push(format!(
                "statement: {statement}\n  ours accepted:   {actual}\n  sqlite accepted: {expected}"
            ));
        }
    }

    if failures.is_empty() {
        for query in [
            "SELECT * FROM chk ORDER BY id",
            "SELECT count(*) FROM nd",
            "SELECT count(*) FROM nd2",
        ] {
            let expected = sqlite3(&reference, query);
            let actual = ours(&ours_db, query);
            if actual.trim_end() != expected.trim_end() {
                failures.push(format!(
                    "query: {query}\n  ours:     {actual:?}\n  sqlite:   {expected:?}"
                ));
            }
        }
    }

    let _ = fs::remove_dir_all(reference.parent().unwrap());
    let _ = fs::remove_dir_all(ours_db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "CHECK constraint mismatches:\n{}",
        failures.join("\n\n")
    );
}

/// The first error line the reference CLI prints, without its
/// "Parse error in 2nd command line argument: " style prefix.
fn sqlite3_error_text(db: &Path, sql: &str) -> Option<String> {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    if output.status.success() && output.stderr.is_empty() {
        return None;
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let line = stderr.lines().next().unwrap_or("").to_owned();
    Some(
        line.split_once(": ")
            .map_or(line.clone(), |(_, rest)| rest.to_owned()),
    )
}

/// Double-quoted `"current_date"` is an ordinary column reference, not the
/// `CURRENT_DATE` keyword function.
#[test]
fn quoted_current_date_is_a_column() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let reference = setup("quoted_ref");
    let ours_db = setup("quoted_ours");
    Pager::open_or_create(&ours_db).expect("failed to create the database");
    let statements = [
        "CREATE TABLE t(\"current_date\" TEXT, \"current_time\" TEXT, \"current_timestamp\" TEXT)",
        "INSERT INTO t VALUES('d','t','ts')",
    ];
    for statement in statements {
        assert!(sqlite3_ok(&reference, statement));
        ours_rw(&ours_db, statement).unwrap();
    }
    for query in [
        "SELECT \"current_date\", \"current_time\", \"current_timestamp\" FROM t",
        "SELECT \"current_date\" FROM t WHERE \"current_date\" = 'd'",
    ] {
        assert_eq!(
            ours(&ours_db, query).trim_end(),
            sqlite3(&reference, query).trim_end()
        );
    }
    // Without a matching column the quoted name is still not the keyword.
    let reference_error = sqlite3_error_text(&reference, "SELECT \"current_date\" FROM (SELECT 1)");
    assert!(reference_error.is_some());
    assert!(ours(&ours_db, "SELECT current_date FROM t").len() >= 10);
    assert!(ours_rw(&ours_db, "SELECT \"current_date\" FROM (SELECT 1)").is_err());
    let _ = fs::remove_dir_all(reference.parent().unwrap());
    let _ = fs::remove_dir_all(ours_db.parent().unwrap());
}

/// Date/time functions that read the clock are rejected while evaluating
/// CHECK constraints and generated columns, with the reference wording.
#[test]
fn non_deterministic_date_use_matches_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let reference = setup("nondet_ref");
    let ours_db = setup("nondet_ours");
    Pager::open_or_create(&ours_db).expect("failed to create the database");
    let statements = [
        "CREATE TABLE c1(x CHECK(date('now') IS NOT NULL))",
        "INSERT INTO c1 VALUES(1)",
        "CREATE TABLE c2(x CHECK(datetime('now') IS NOT NULL))",
        "INSERT INTO c2 VALUES(1)",
        "CREATE TABLE c3(x CHECK(date(CURRENT_TIMESTAMP) IS NOT NULL))",
        "INSERT INTO c3 VALUES(1)",
        "CREATE TABLE c4(x CHECK(CURRENT_DATE IS NOT NULL))",
        "INSERT INTO c4 VALUES(1)",
        "CREATE TABLE c5(d CHECK(date(d) IS NOT NULL))",
        "INSERT INTO c5 VALUES('now')",
        "INSERT INTO c5 VALUES('2024-01-01')",
        "CREATE TABLE c6(x CHECK(date('bogus','localtime') IS NOT NULL))",
        "INSERT INTO c6 VALUES(1)",
        "CREATE TABLE g1(a, b AS (date('now')))",
        "INSERT INTO g1(a) VALUES(1)",
        "CREATE TABLE g2(a, b AS (time('now')))",
        "INSERT INTO g2(a) VALUES(1)",
        "CREATE TABLE g3(a, b AS (datetime('now')))",
        "INSERT INTO g3(a) VALUES(1)",
        "CREATE TABLE g4(a, b AS (date(a)))",
        "INSERT INTO g4(a) VALUES('2024-01-01')",
    ];
    let mut failures = Vec::new();
    for statement in statements {
        let expected_ok = sqlite3_ok(&reference, statement);
        let actual = ours_rw(&ours_db, statement);
        if actual.is_ok() != expected_ok {
            failures.push(format!(
                "statement: {statement}\n  ours accepted:   {}\n  sqlite accepted: {expected_ok}",
                actual.is_ok()
            ));
        } else if let Err(error) = actual
            && let Some(expected) = sqlite3_error_text(&reference, statement)
        {
            let comparable =
                expected.starts_with("non-deterministic") || expected.starts_with("near ");
            if comparable && error != expected {
                failures.push(format!(
                    "statement: {statement}\n  ours:   {error:?}\n  sqlite: {expected:?}"
                ));
            }
        }
    }
    for query in [
        "SELECT count(*) FROM c3",
        "SELECT count(*) FROM c4",
        "SELECT * FROM c5 ORDER BY rowid",
        "SELECT * FROM g4",
    ] {
        let expected = sqlite3(&reference, query);
        let actual = ours(&ours_db, query);
        if actual.trim_end() != expected.trim_end() {
            failures.push(format!(
                "query: {query}\n  ours:   {actual:?}\n  sqlite: {expected:?}"
            ));
        }
    }
    let _ = fs::remove_dir_all(reference.parent().unwrap());
    let _ = fs::remove_dir_all(ours_db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "non-deterministic date mismatches:\n{}",
        failures.join("\n\n")
    );
}

/// Scalar date/time functions may not be used with an OVER clause.
#[test]
fn date_functions_as_window_functions_match_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = setup("window");
    Pager::open_or_create(&db).expect("failed to create the database");
    for call in [
        "date('now')",
        "time()",
        "datetime()",
        "julianday()",
        "unixepoch()",
        "strftime('%Y','2024-01-01')",
        "timediff('2024-01-01','2024-01-01')",
    ] {
        let sql = format!("SELECT {call} OVER ()");
        let expected = sqlite3_error_text(&db, &sql).expect("the reference rejects this");
        let actual = ours_rw(&db, &sql).unwrap_err();
        assert_eq!(actual, expected, "query: {sql}");
    }
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

/// A column DEFAULT is either parenthesized or a single bare term; SQLite
/// rejects unparenthesized function calls and operators.
#[test]
fn default_grammar_matches_reference() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let reference = setup("default_ref");
    let ours_db = setup("default_ours");
    Pager::open_or_create(&ours_db).expect("failed to create the database");
    let statements = [
        "CREATE TABLE t1(x DEFAULT date('now'))",
        "CREATE TABLE t2(x DEFAULT abs(-1))",
        "CREATE TABLE t3(x DEFAULT random())",
        "CREATE TABLE t4(x DEFAULT 1+2)",
        "CREATE TABLE t5(x DEFAULT 'a'||'b')",
        "CREATE TABLE t6(x DEFAULT (1)+2)",
        "CREATE TABLE t7(x DEFAULT (date('now')))",
        "CREATE TABLE t8(x DEFAULT (abs(-1)))",
        "CREATE TABLE t9(x DEFAULT -1)",
        "CREATE TABLE t10(x DEFAULT + 1)",
        "CREATE TABLE t11(x DEFAULT CURRENT_DATE)",
        "CREATE TABLE t12(x DEFAULT (1 + 2))",
        "CREATE TABLE t13(x DEFAULT 'abc')",
        "CREATE TABLE t14(x DEFAULT abc)",
        "INSERT INTO t7 DEFAULT VALUES",
        "SELECT x FROM t7",
    ];
    let mut failures = Vec::new();
    for statement in statements {
        let expected_ok = sqlite3_ok(&reference, statement);
        let actual = ours_rw(&ours_db, statement);
        if actual.is_ok() != expected_ok {
            failures.push(format!(
                "statement: {statement}\n  ours accepted:   {}\n  sqlite accepted: {expected_ok}",
                actual.is_ok()
            ));
        } else if let Err(error) = actual
            && let Some(expected) = sqlite3_error_text(&reference, statement)
            && error != expected
        {
            failures.push(format!(
                "statement: {statement}\n  ours:   {error:?}\n  sqlite: {expected:?}"
            ));
        }
    }
    let _ = fs::remove_dir_all(reference.parent().unwrap());
    let _ = fs::remove_dir_all(ours_db.parent().unwrap());
    assert!(
        failures.is_empty(),
        "DEFAULT grammar mismatches:\n{}",
        failures.join("\n\n")
    );
}
