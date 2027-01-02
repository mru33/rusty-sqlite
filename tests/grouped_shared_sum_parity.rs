use std::io::Write;
use std::process::{Command, Output, Stdio};

const SQLITE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/no rust/sqlite3");
const OURS: &str = env!("CARGO_BIN_EXE_rusty-sqlite");

fn run(program: &str, sql: &str, scalar: bool) -> Output {
    let mut command = Command::new(program);
    command
        .arg(":memory:")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if scalar {
        command.env("RUSTY_VECTOR", "0");
    } else {
        command.env_remove("RUSTY_VECTOR");
    }
    let mut child = command.spawn().expect("start database shell");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(sql.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

const DATA: &str = "
CREATE TABLE t(k COLLATE NOCASE, v, w);
WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<2300)
INSERT INTO t SELECT
  CASE WHEN i%11=0 THEN NULL WHEN i%2=0 THEN 'Alpha' ELSE 'alpha' END,
  CASE i%7 WHEN 0 THEN NULL WHEN 1 THEN 1.25 WHEN 2 THEN '12'
    WHEN 3 THEN '3xyz' WHEN 4 THEN x'32' ELSE i END,
  i%13
FROM n;
";

#[test]
fn grouped_shared_sum_matches_sqlite_and_scalar() {
    for query in [
        "SELECT k, count(*), sum(v), avg(v), total(v), max(w) FROM t GROUP BY k ORDER BY k;",
        "SELECT k, avg(v), sum(w), total(v), sum(v), avg(w) FROM t WHERE w > 3 GROUP BY k ORDER BY k;",
        "SELECT k, sum(v), avg(v), total(v) FROM t WHERE w < 0 GROUP BY k ORDER BY k;",
    ] {
        let sql = format!("{DATA}\n{query}");
        let expected = run(SQLITE, &sql, false);
        assert!(expected.status.success(), "SQLite: {:?}", expected);
        for scalar in [false, true] {
            let actual = run(OURS, &sql, scalar);
            assert!(actual.status.success(), "{query}: {actual:?}");
            assert_eq!(actual.stdout, expected.stdout, "{query}, scalar={scalar}");
        }
    }
}

#[test]
fn grouped_shared_sum_preserves_overflow_and_real_transition() {
    for (values, overflow) in [
        ("(1,9223372036854775807),(1,1)", true),
        ("(1,9223372036854775807),(1,1),(1,0.5)", false),
    ] {
        let sql = format!(
            "CREATE TABLE t(k,v); INSERT INTO t VALUES {values}; \
             SELECT k,sum(v),avg(v),total(v) FROM t GROUP BY k;"
        );
        let expected = run(SQLITE, &sql, false);
        for scalar in [false, true] {
            let actual = run(OURS, &sql, scalar);
            assert_eq!(
                actual.status.success(),
                expected.status.success(),
                "{actual:?}"
            );
            if overflow {
                assert!(String::from_utf8_lossy(&actual.stderr).contains("integer overflow"));
                assert!(String::from_utf8_lossy(&expected.stderr).contains("integer overflow"));
            } else {
                assert_eq!(actual.stdout, expected.stdout);
            }
        }
    }
}
