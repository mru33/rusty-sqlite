//! Differential tests for parameter binding in VALUES clauses.

use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
};

use rusty_sqlite::{
    exec::{executor, params::Params},
    storage::{pager::Pager, record::Value},
};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn oracle(script: &str) -> String {
    static NEXT_SCRIPT: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "rusty-sqlite-params-values-oracle-{}-{}.sql",
        std::process::id(),
        NEXT_SCRIPT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::write(&path, script).expect("failed to write the oracle script");
    let input = fs::File::open(&path).expect("failed to open the oracle script");
    let output = Command::new(SQLITE3)
        .arg(":memory:")
        .stdin(Stdio::from(input))
        .output()
        .expect("failed to run the reference sqlite3");
    let _ = fs::remove_file(&path);
    assert!(
        output.status.success() || (!output.stdout.is_empty() && output.stderr.is_empty()),
        "sqlite3 failed for {script:?} ({:?}): stdout {:?}, stderr {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "sqlite3 stderr for {script:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

fn render(rows: &[Vec<Value>]) -> String {
    let mut out = String::new();
    for row in rows {
        let cells: Vec<String> = row
            .iter()
            .map(|value| match value {
                Value::Null => "NULL".to_owned(),
                Value::Integer(value) => value.to_string(),
                Value::Real(value) => value.to_string(),
                Value::Text(value) => value.clone(),
                Value::Blob(value) => {
                    use std::fmt::Write as _;
                    let mut hex = String::with_capacity(value.len() * 2);
                    for byte in value {
                        let _ = write!(hex, "{byte:02x}");
                    }
                    hex
                }
            })
            .collect();
        out.push_str(&cells.join("|"));
        out.push('\n');
    }
    out
}

fn oracle_with_bindings(sql: &str, bindings: &[(&str, &str)]) -> String {
    use std::fmt::Write as _;
    let mut script = String::from(".nullvalue NULL\n");
    for (name, value) in bindings {
        let _ = writeln!(script, ".parameter set \"{name}\" {value}");
    }
    script.push_str(sql);
    script.push('\n');
    oracle(&script)
}

fn with_db(name: &str, test: impl FnOnce(&mut Pager)) {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-params-values-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("params.db");
    let _ = fs::remove_file(&db);
    let mut pager = Pager::open_or_create(&db).unwrap();
    test(&mut pager);
}

fn rows(pager: &mut Pager, sql: &str, params: &Params) -> Vec<Vec<Value>> {
    executor::execute_with_params(pager, sql, params)
        .unwrap()
        .rows
}

#[test]
fn binds_parameters_in_standalone_values() {
    with_db("standalone", |pager| {
        let mut params = Params::new();
        params.push(Value::Integer(42));
        params.push(Value::Text("hi".to_owned()));
        params.push(Value::Integer(7));

        assert_eq!(
            rows(pager, "VALUES(?1, ?2), (?3, ?1)", &params),
            vec![
                vec![Value::Integer(42), Value::Text("hi".to_owned())],
                vec![Value::Integer(7), Value::Integer(42)],
            ]
        );
    });
}

#[test]
fn binds_named_parameters_in_values() {
    with_db("named", |pager| {
        let mut params = Params::new();
        params.bind(":x", Value::Integer(10));
        params.bind("@y", Value::Text("ok".to_owned()));

        assert_eq!(
            rows(pager, "VALUES(:x, @y, :x)", &params),
            vec![vec![
                Value::Integer(10),
                Value::Text("ok".to_owned()),
                Value::Integer(10),
            ]]
        );
    });
}

#[test]
fn binds_parameters_in_values_cte_and_subquery() {
    with_db("cte-subquery", |pager| {
        let mut named = Params::new();
        named.bind(":v", Value::Integer(9));
        assert_eq!(
            rows(
                pager,
                "WITH t(x) AS (VALUES(:v)) SELECT x, :v FROM t",
                &named
            ),
            vec![vec![Value::Integer(9), Value::Integer(9)]]
        );

        let mut params = Params::new();
        params.push(Value::Integer(7));
        params.push(Value::Integer(8));
        assert_eq!(
            rows(
                pager,
                "SELECT * FROM (VALUES(?1, ?2))",
                &params
            ),
            vec![vec![Value::Integer(7), Value::Integer(8)]]
        );
    });
}

#[test]
fn values_parameters_match_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    with_db("oracle", |pager| {
        let sql = "VALUES(?1, ?2), (?3, ?1);";
        let mut params = Params::new();
        params.push(Value::Integer(5));
        params.push(Value::Integer(6));
        params.push(Value::Integer(7));

        let ours = render(&rows(pager, sql, &params));
        let expected = oracle_with_bindings(sql, &[("?1", "5"), ("?2", "6"), ("?3", "7")]);
        assert_eq!(ours, expected, "standalone VALUES parameter binding");

        let sql = "VALUES(:a, @b, $c);";
        let mut named = Params::new();
        named.bind(":a", Value::Integer(11));
        named.bind("@b", Value::Integer(22));
        named.bind("$c", Value::Integer(33));
        let ours = render(&rows(pager, sql, &named));
        let expected = oracle_with_bindings(sql, &[(":a", "11"), ("@b", "22"), ("$c", "33")]);
        assert_eq!(ours, expected, "named VALUES parameter binding");
    });
}
