//! Differential parity tests for `ORDER BY ... LIMIT/OFFSET`.
//!
//! The oracle is the reference SQLite CLI in `no rust/sqlite3` (3.55.0).
//! Every query is executed by both engines and the rendered rows must match
//! exactly.  Rejected queries must fail in both engines with the same core
//! error message (after stripping the CLI's `Parse error in 2nd command line
//! argument:` framing and the engine's internal `constraint failed:` prefix).

use std::fmt::Write as _;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{
    exec::executor,
    storage::{pager::Pager, record::Value},
};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

#[derive(Debug)]
struct Outcome {
    success: bool,
    stdout: String,
    stderr: String,
}

fn oracle_run(db: &Path, sql: &str) -> Outcome {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    Outcome {
        success: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn render(result: &executor::QueryResult) -> String {
    result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn ours_run(db: &Path, sql: &str) -> Outcome {
    let mut pager = Pager::open(db).expect("failed to open the database");
    match executor::execute(&mut pager, sql) {
        Ok(result) => Outcome {
            success: true,
            stdout: render(&result),
            stderr: String::new(),
        },
        Err(error) => Outcome {
            success: false,
            stdout: String::new(),
            stderr: error.to_string(),
        },
    }
}

/// The engine part of the reference CLI's error, without the CLI's command
/// line argument framing or caret context.
fn oracle_core_error(stderr: &str) -> String {
    let first = stderr.lines().next().unwrap_or("").trim();
    for prefix in [
        "Parse error in 2nd command line argument: ",
        "Error in 2nd command line argument: ",
        "Runtime error in 2nd command line argument: ",
    ] {
        if let Some(rest) = first.strip_prefix(prefix) {
            return rest.trim().to_owned();
        }
    }
    first.to_owned()
}

/// Our engine wraps `Error::Constraint` messages with `constraint failed:` at
/// the library boundary; the CLI strips that prefix before printing.
fn ours_core_error(stderr: &str) -> String {
    let first = stderr.lines().next().unwrap_or("").trim();
    first
        .strip_prefix("constraint failed: ")
        .unwrap_or(first)
        .trim()
        .to_owned()
}

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-order-by-direct-key-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    db
}

fn seed(db: &Path, sql: &str) {
    let outcome = oracle_run(db, sql);
    assert!(
        outcome.success,
        "failed to seed fixture with the reference sqlite3:\n{}\nSQL:\n{sql}",
        outcome.stderr
    );
}

fn check_queries(name: &str, db: &Path, queries: &[&str]) {
    let mut failures = Vec::new();
    for &sql in queries {
        let expected = oracle_run(db, sql);
        let actual = ours_run(db, sql);
        match (expected.success, actual.success) {
            (true, true) => {
                let expected_out = expected.stdout.trim_end();
                let actual_out = actual.stdout.trim_end();
                if expected_out != actual_out {
                    failures.push(format!(
                        "{name}: output mismatch for `{sql}`\n  oracle: {expected_out:?}\n  ours:   {actual_out:?}"
                    ));
                }
            }
            (false, false) => {
                let expected_err = oracle_core_error(&expected.stderr);
                let actual_err = ours_core_error(&actual.stderr);
                if expected_err != actual_err {
                    failures.push(format!(
                        "{name}: error mismatch for `{sql}`\n  oracle: {expected_err:?}\n  ours:   {actual_err:?}"
                    ));
                }
            }
            (true, false) => failures.push(format!(
                "{name}: oracle accepted but ours failed for `{sql}`: {}",
                actual.stderr
            )),
            (false, true) => failures.push(format!(
                "{name}: oracle rejected ({}) but ours returned {:?} for `{sql}`",
                oracle_core_error(&expected.stderr),
                actual.stdout
            )),
        }
    }
    assert!(
        failures.is_empty(),
        "{name}: ORDER BY/LIMIT parity failures:\n{}",
        failures.join("\n")
    );
}

#[test]
fn plain_order_by_asc_desc_with_limit_offset() {
    if !oracle_available() {
        eprintln!("skipping: reference {SQLITE3} is not available");
        return;
    }
    let db = setup("plain");
    let mut sql = String::from("CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER, s TEXT);");
    for i in 0..30 {
        let v = (i * 7) % 13;
        let s = format!("row{:02}", (i * 11) % 17);
        sql.write_fmt(format_args!("INSERT INTO t(v,s) VALUES({v},'{s}');")).expect("write to String cannot fail");
    }
    seed(&db, &sql);

    check_queries(
        "plain",
        &db,
        &[
            // Heap top-N path: boundary = 5, rows = 30.
            "SELECT id, v FROM t ORDER BY v LIMIT 5;",
            "SELECT id, v FROM t ORDER BY v ASC LIMIT 5;",
            "SELECT id, v FROM t ORDER BY v DESC LIMIT 5;",
            // Heap path with offset.
            "SELECT id, v FROM t ORDER BY v LIMIT 3 OFFSET 2;",
            "SELECT id, v FROM t ORDER BY v DESC LIMIT 4 OFFSET 1;",
            // Full-sort path: boundary >= rows / 4.
            "SELECT id, v FROM t ORDER BY v LIMIT 12;",
            "SELECT id, v FROM t ORDER BY v DESC LIMIT 5 OFFSET 5;",
            "SELECT id, v FROM t ORDER BY v LIMIT 3 OFFSET 10;",
            "SELECT id, v FROM t ORDER BY v DESC LIMIT 2 OFFSET 20;",
            // LIMIT/OFFSET edge values.
            "SELECT id, v FROM t ORDER BY v LIMIT 0;",
            "SELECT id, v FROM t ORDER BY v DESC LIMIT 0 OFFSET 5;",
            "SELECT id, v FROM t ORDER BY v LIMIT -1;",
            "SELECT id, v FROM t ORDER BY v LIMIT -1 OFFSET 10;",
            "SELECT id, v FROM t ORDER BY v LIMIT 4 OFFSET 100;",
            "SELECT id, v FROM t ORDER BY v LIMIT 1 OFFSET 29;",
            "SELECT id, v FROM t ORDER BY v LIMIT 2, 4;",
            "SELECT id, v FROM t ORDER BY v DESC LIMIT 2 OFFSET -1;",
            // Multiple key columns, each with its own direction.
            "SELECT id, v, s FROM t ORDER BY s, id LIMIT 4;",
            "SELECT id, v, s FROM t ORDER BY s DESC, id ASC LIMIT 4 OFFSET 3;",
            "SELECT id, v, s FROM t ORDER BY v ASC, s DESC, id DESC LIMIT 7 OFFSET 2;",
        ],
    );
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn nulls_first_last_and_default_null_placement() {
    if !oracle_available() {
        eprintln!("skipping: reference {SQLITE3} is not available");
        return;
    }
    let db = setup("nulls");
    seed(
        &db,
        "CREATE TABLE t(id INTEGER PRIMARY KEY, g INTEGER, tag TEXT);\
         INSERT INTO t(g,tag) VALUES\
           (NULL,'n1'),(3,'a'),(NULL,'n2'),(1,'b'),(2,'c'),\
           (3,'d'),(NULL,'n3'),(1,'e'),(2,'f'),(3,'g'),\
           (NULL,'n4'),(1,'h'),(2,'i'),(3,'j'),(2,'k'),\
           (1,'l'),(3,'m'),(2,'n'),(1,'o'),(3,'p');",
    );

    check_queries(
        "nulls",
        &db,
        &[
            // Defaults: ASC places NULL first, DESC places NULL last.
            "SELECT id, g FROM t ORDER BY g LIMIT 4;",
            "SELECT id, g FROM t ORDER BY g ASC LIMIT 4;",
            "SELECT id, g FROM t ORDER BY g DESC LIMIT 4;",
            // Explicit NULLS FIRST/LAST in both directions.
            "SELECT id, g FROM t ORDER BY g ASC NULLS FIRST LIMIT 4;",
            "SELECT id, g FROM t ORDER BY g ASC NULLS LAST LIMIT 4;",
            "SELECT id, g FROM t ORDER BY g DESC NULLS FIRST LIMIT 4;",
            "SELECT id, g FROM t ORDER BY g DESC NULLS LAST LIMIT 4;",
            // Heap path with explicit NULL placement.
            "SELECT id, g FROM t ORDER BY g LIMIT 2;",
            "SELECT id, g FROM t ORDER BY g DESC LIMIT 2;",
            // Offsets across the NULL boundary.
            "SELECT id, g FROM t ORDER BY g ASC NULLS LAST LIMIT 3 OFFSET 4;",
            "SELECT id, g FROM t ORDER BY g DESC NULLS FIRST LIMIT 2 OFFSET 3;",
            "SELECT id, g FROM t ORDER BY g ASC NULLS LAST LIMIT 10 OFFSET 10;",
            "SELECT id, g FROM t ORDER BY g DESC LIMIT -1 OFFSET 15;",
            // Multiple keys, one with NULLS placement.
            "SELECT id, g, tag FROM t ORDER BY g ASC NULLS LAST, id DESC LIMIT 5;",
            "SELECT id, g, tag FROM t ORDER BY g DESC NULLS FIRST, id ASC LIMIT 5 OFFSET 1;",
        ],
    );
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn collations_nocase_rtrim_and_binary() {
    if !oracle_available() {
        eprintln!("skipping: reference {SQLITE3} is not available");
        return;
    }
    let db = setup("collations");
    seed(
        &db,
        "CREATE TABLE c(id INTEGER PRIMARY KEY, s TEXT COLLATE NOCASE, r TEXT COLLATE RTRIM);\
         INSERT INTO c(s,r) VALUES\
           ('a','a'),('A','a '),('b','a  '),('B','b'),\
           ('a ','b '),(NULL,NULL),('A ','c'),('alpha','alpha'),\
           ('ALPHA','alpha '),('beta','alpha  '),('BETA','beta'),\
           ('alpha ','beta '),('Beta','gamma'),('a','gamma '),(NULL,'zzz');",
    );

    check_queries(
        "collations",
        &db,
        &[
            // Schema-declared NOCASE collation.
            "SELECT id, s FROM c ORDER BY s LIMIT 4;",
            "SELECT id, s FROM c ORDER BY s LIMIT 3 OFFSET 1;",
            "SELECT id, s FROM c ORDER BY s DESC LIMIT 4;",
            "SELECT id, s FROM c ORDER BY s DESC LIMIT 3 OFFSET 2;",
            "SELECT id, s FROM c ORDER BY s COLLATE NOCASE LIMIT 4 OFFSET 1;",
            "SELECT id, s FROM c ORDER BY s COLLATE NOCASE DESC LIMIT 2 OFFSET 4;",
            // Explicit BINARY overrides the declared collation and its ties.
            "SELECT id, s FROM c ORDER BY s COLLATE BINARY LIMIT 4;",
            "SELECT id, s FROM c ORDER BY s COLLATE BINARY DESC LIMIT 4 OFFSET 2;",
            // Schema-declared RTRIM collation.
            "SELECT id, r FROM c ORDER BY r LIMIT 4;",
            "SELECT id, r FROM c ORDER BY r DESC LIMIT 4;",
            "SELECT id, r FROM c ORDER BY r COLLATE RTRIM LIMIT 3 OFFSET 2;",
            "SELECT id, r FROM c ORDER BY r COLLATE BINARY LIMIT 4 OFFSET 1;",
            // Mixed collations and directions across multiple keys.
            "SELECT id, s, r FROM c ORDER BY s COLLATE NOCASE, r COLLATE RTRIM DESC, id LIMIT 6;",
            "SELECT id, s, r FROM c ORDER BY r COLLATE BINARY, s DESC LIMIT 5 OFFSET 3;",
            // LIMIT/OFFSET edge through a collation.
            "SELECT id, s FROM c ORDER BY s LIMIT -1 OFFSET 5;",
        ],
    );
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn ties_keep_stable_rowid_order_across_heap_boundaries() {
    if !oracle_available() {
        eprintln!("skipping: reference {SQLITE3} is not available");
        return;
    }
    let db = setup("ties");
    let mut sql = String::from("CREATE TABLE t(id INTEGER PRIMARY KEY, g INTEGER, s TEXT);");
    for i in 0..24 {
        let id = (i + 1) * 10;
        let g = (i * 3) % 4;
        sql.write_fmt(format_args!("INSERT INTO t(id,g,s) VALUES({id},{g},'t{i:02}');")).expect("write to String cannot fail");
    }
    seed(&db, &sql);

    check_queries(
        "ties",
        &db,
        &[
            // Heap path with ties spanning the LIMIT boundary.
            "SELECT id, g FROM t ORDER BY g LIMIT 4;",
            "SELECT id, g FROM t ORDER BY g LIMIT 4 OFFSET 1;",
            "SELECT id, g FROM t ORDER BY g DESC LIMIT 4 OFFSET 1;",
            "SELECT id, g FROM t ORDER BY g LIMIT 3 OFFSET 2;",
            // Full-sort path with ties.
            "SELECT id, g FROM t ORDER BY g LIMIT 10;",
            "SELECT id, g FROM t ORDER BY g DESC LIMIT 10 OFFSET 2;",
            "SELECT id, g FROM t ORDER BY g LIMIT -1 OFFSET 5;",
            // Explicit tiebreak changes the order within equal keys.
            "SELECT id, g FROM t ORDER BY g, id DESC LIMIT 5;",
            "SELECT id, g FROM t ORDER BY g DESC, id DESC LIMIT 5 OFFSET 3;",
            "SELECT id, g FROM t ORDER BY g, rowid LIMIT 4 OFFSET 2;",
            // Composite key where only the first key ties.
            "SELECT id, g, s FROM t ORDER BY g, s DESC LIMIT 6 OFFSET 1;",
        ],
    );
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn qualified_columns_aliases_and_rowid_aliases() {
    if !oracle_available() {
        eprintln!("skipping: reference {SQLITE3} is not available");
        return;
    }
    let db = setup("names");
    seed(
        &db,
        "CREATE TABLE a(id INTEGER PRIMARY KEY, k INTEGER, label TEXT);\
         CREATE TABLE b(id INTEGER PRIMARY KEY, a_id INTEGER, weight INTEGER, label TEXT);\
         CREATE TABLE r(id INTEGER PRIMARY KEY, v TEXT);\
         INSERT INTO a VALUES(1,30,'alpha'),(2,10,'beta'),(3,20,'gamma'),(4,40,'delta'),\
           (5,15,'epsilon'),(6,25,'zeta'),(7,35,'eta'),(8,5,'theta');\
         INSERT INTO b VALUES\
           (11,1,70,'b1'),(12,2,60,'b2'),(13,3,50,'b3'),(14,4,40,'b4'),\
           (15,1,90,'b5'),(16,5,20,'b6'),(17,6,10,'b7'),(18,7,80,'b8'),\
           (19,2,30,'b9'),(20,3,45,'b10'),(21,4,55,'b11'),(22,8,65,'b12');\
         INSERT INTO r VALUES(50,'fifty'),(10,'ten'),(30,'thirty'),(20,'twenty'),(40,'forty'),(60,'sixty');",
    );

    check_queries(
        "names",
        &db,
        &[
            // Qualified column names in joins.
            "SELECT a.id, a.label, b.weight FROM a JOIN b ON b.a_id = a.id ORDER BY a.k DESC LIMIT 5;",
            "SELECT a.id, b.id, b.weight FROM a JOIN b ON b.a_id = a.id ORDER BY b.weight ASC, a.id DESC LIMIT 4 OFFSET 2;",
            "SELECT a.id, b.id FROM a JOIN b ON b.a_id = a.id ORDER BY a.k, b.weight DESC LIMIT 6;",
            "SELECT a.id, b.id FROM a JOIN b ON b.a_id = a.id ORDER BY b.a_id DESC, b.weight LIMIT 3 OFFSET 1;",
            // Qualified rowid aliases.
            "SELECT a.id, b.id FROM a JOIN b ON b.a_id = a.id ORDER BY a.rowid DESC, b.rowid LIMIT 3;",
            // Self join with table aliases.
            "SELECT x.id, y.id FROM a AS x JOIN a AS y ON y.id >= x.id ORDER BY x.k DESC, y.id LIMIT 7;",
            // Subquery alias qualifier.
            "SELECT sub.id, sub.k FROM (SELECT id, k FROM a) AS sub ORDER BY sub.k DESC LIMIT 4 OFFSET 1;",
            // Output aliases in ORDER BY.
            "SELECT k AS score, id AS ident FROM a ORDER BY score DESC LIMIT 3;",
            "SELECT k AS score FROM a ORDER BY score DESC LIMIT 3 OFFSET 1;",
            "SELECT k * 2 AS doubled FROM a ORDER BY doubled LIMIT 4;",
            "SELECT id, k AS id2 FROM a ORDER BY id2 DESC, id LIMIT 5;",
            "SELECT k AS Score FROM a ORDER BY sCoRe LIMIT 3;",
            // An output alias shadows a table column of the same name.
            "SELECT label AS k, k AS label FROM a ORDER BY k LIMIT 5;",
            "SELECT k + 1 AS k FROM a ORDER BY k LIMIT 4;",
            // An output alias named rowid shadows the rowid alias.
            "SELECT id AS rowid, k FROM a ORDER BY rowid LIMIT 3;",
            // rowid / _rowid_ / oid aliases.
            "SELECT id, v FROM r ORDER BY rowid LIMIT 3;",
            "SELECT id, v FROM r ORDER BY _rowid_ DESC LIMIT 3;",
            "SELECT id, v FROM r ORDER BY oid ASC LIMIT 3 OFFSET 1;",
            "SELECT r.id, r.v FROM r ORDER BY r.rowid DESC LIMIT 3;",
            "SELECT rowid, v FROM r ORDER BY rowid DESC LIMIT 4;",
            "SELECT id, v FROM r ORDER BY rowid LIMIT 2 OFFSET 1;",
        ],
    );
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn order_by_expression_fallback() {
    if !oracle_available() {
        eprintln!("skipping: reference {SQLITE3} is not available");
        return;
    }
    let db = setup("expr");
    let mut sql = String::from("CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER, s TEXT);");
    for i in 0..25 {
        let v = if i % 7 == 0 {
            "NULL".to_owned()
        } else {
            (i64::from((i * 5) % 11) - 5).to_string()
        };
        let s = format!("s{:02}", (i * 3) % 9);
        sql.write_fmt(format_args!("INSERT INTO t(v,s) VALUES({v},'{s}');")).expect("write to String cannot fail");
    }
    seed(&db, &sql);

    check_queries(
        "expr",
        &db,
        &[
            // Heap path with an expression key.
            "SELECT id, v FROM t ORDER BY -v LIMIT 4;",
            "SELECT id, v FROM t ORDER BY abs(v - 6) DESC LIMIT 4;",
            "SELECT id, v FROM t ORDER BY (v % 5) DESC, v ASC LIMIT 3 OFFSET 2;",
            "SELECT id, v FROM t ORDER BY coalesce(v * 2, -1) LIMIT 4 OFFSET 1;",
            // Full-sort path with expression keys.
            "SELECT id, v FROM t ORDER BY abs(v) LIMIT 12;",
            "SELECT id, v FROM t ORDER BY -v DESC LIMIT 10 OFFSET 3;",
            "SELECT id, v, s FROM t ORDER BY length(s), id LIMIT 4 OFFSET 2;",
            "SELECT id, v, s FROM t ORDER BY lower(s) DESC LIMIT 4;",
            "SELECT id, v FROM t ORDER BY v + 0 LIMIT 3 OFFSET 1;",
            // Expression with NULL handling.
            "SELECT id, v FROM t ORDER BY CASE WHEN v IS NULL THEN 1 ELSE 0 END, v LIMIT 5;",
            "SELECT id, v FROM t ORDER BY CASE WHEN v IS NULL THEN 1 ELSE 0 END DESC, id DESC LIMIT 5;",
            // Constant non-integer expression is not an ordinal.
            "SELECT id, v FROM t ORDER BY 1 + 0, id LIMIT 3;",
            "SELECT id, v FROM t ORDER BY length(s) DESC, id DESC LIMIT 5 OFFSET 4;",
            // Aggregate-looking expression fallback in non-aggregate query errors.
            "SELECT id FROM t ORDER BY count(*) LIMIT 1;",
        ],
    );
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn distinct_with_order_by_limit_offset() {
    if !oracle_available() {
        eprintln!("skipping: reference {SQLITE3} is not available");
        return;
    }
    let db = setup("distinct");
    seed(
        &db,
        "CREATE TABLE t(id INTEGER PRIMARY KEY, g INTEGER, label TEXT);\
         CREATE TABLE nc(id INTEGER PRIMARY KEY, x TEXT COLLATE NOCASE);\
         INSERT INTO t(g,label) VALUES\
           (2,'b'),(1,'a'),(2,'c'),(3,'a'),(1,'a'),(3,'d'),(2,'b'),(1,'c'),\
           (4,'a'),(3,'b'),(2,'a'),(1,'b'),(4,'c'),(3,'a'),(2,'d'),(1,'a');\
         INSERT INTO nc(x) VALUES('a'),('A'),('b'),('B'),('a '),('A '),('c'),(NULL);",
    );

    check_queries(
        "distinct",
        &db,
        &[
            "SELECT DISTINCT g FROM t ORDER BY g LIMIT 4;",
            "SELECT DISTINCT g FROM t ORDER BY g DESC LIMIT 4 OFFSET 1;",
            "SELECT DISTINCT g FROM t ORDER BY g LIMIT 2 OFFSET 1;",
            "SELECT DISTINCT g FROM t ORDER BY g DESC LIMIT -1;",
            "SELECT DISTINCT g, label FROM t ORDER BY g, label LIMIT 5 OFFSET 2;",
            "SELECT DISTINCT label FROM t ORDER BY label LIMIT 4;",
            "SELECT DISTINCT label FROM t ORDER BY label DESC LIMIT 2 OFFSET 2;",
            "SELECT DISTINCT g % 3 AS m FROM t ORDER BY m DESC LIMIT 3;",
            "SELECT DISTINCT g FROM t ORDER BY 1 DESC LIMIT 3;",
            "SELECT DISTINCT g FROM t ORDER BY g LIMIT 0;",
            // DISTINCT uses the declared NOCASE collation for equality/order.
            "SELECT DISTINCT x FROM nc ORDER BY x LIMIT 3;",
            "SELECT DISTINCT x FROM nc ORDER BY x DESC LIMIT 3;",
            "SELECT DISTINCT x FROM nc ORDER BY x COLLATE BINARY LIMIT 4;",
            "SELECT DISTINCT x FROM nc ORDER BY x LIMIT 2 OFFSET 1;",
        ],
    );
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn window_and_aggregate_interaction() {
    if !oracle_available() {
        eprintln!("skipping: reference {SQLITE3} is not available");
        return;
    }
    let db = setup("window_agg");
    seed(
        &db,
        "CREATE TABLE t(id INTEGER PRIMARY KEY, g TEXT, v INTEGER);\
         INSERT INTO t(g,v) VALUES\
           ('a',10),('b',20),('a',30),('c',15),('b',5),\
           ('a',10),('c',25),('b',20),('a',40),('c',5),\
           ('b',35),('a',15),('c',30),('b',10),('a',25);",
    );

    check_queries(
        "window_agg",
        &db,
        &[
            // Window function ordered by its generated alias.
            "SELECT id, v, row_number() OVER (ORDER BY v) AS rn FROM t ORDER BY rn LIMIT 5;",
            "SELECT id, v, row_number() OVER (ORDER BY v) AS rn FROM t ORDER BY rn LIMIT 5 OFFSET 3;",
            "SELECT id, v, row_number() OVER (ORDER BY v) AS rn FROM t ORDER BY rn DESC LIMIT 4;",
            // Window with partition and ordering.
            "SELECT id, g, v, rank() OVER (PARTITION BY g ORDER BY v DESC) AS rk FROM t ORDER BY rk, id LIMIT 6;",
            "SELECT id, g, v, row_number() OVER (PARTITION BY g ORDER BY v) AS rn FROM t ORDER BY g, rn LIMIT 7 OFFSET 2;",
            // Window aggregate in the order key expression.
            "SELECT id, v, sum(v) OVER (ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS running FROM t ORDER BY running DESC LIMIT 4 OFFSET 2;",
            "SELECT id, v - avg(v) OVER () AS delta FROM t ORDER BY delta LIMIT 4;",
            // Grouped aggregate queries with ORDER BY + LIMIT/OFFSET.
            "SELECT g, count(*) AS n, sum(v) AS total FROM t GROUP BY g ORDER BY total DESC LIMIT 2;",
            "SELECT g, count(*) AS n FROM t GROUP BY g ORDER BY n DESC, g ASC LIMIT 2 OFFSET 1;",
            "SELECT g, sum(v) AS total FROM t GROUP BY g HAVING count(*) > 1 ORDER BY total LIMIT 3;",
            "SELECT g, count(*) FROM t GROUP BY g ORDER BY g DESC LIMIT 2;",
            "SELECT g, count(*) FROM t GROUP BY g ORDER BY 2 DESC, 1 LIMIT 2 OFFSET 1;",
            "SELECT g FROM t GROUP BY g ORDER BY count(*) DESC LIMIT 2;",
            // Aggregate over the whole table (single row) with LIMIT/OFFSET.
            "SELECT count(*), sum(v), avg(v) FROM t ORDER BY 1 LIMIT 1;",
            "SELECT count(*), sum(v), avg(v) FROM t ORDER BY 1 LIMIT 1 OFFSET 1;",
        ],
    );
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn rejected_queries_match_oracle_error_messages() {
    if !oracle_available() {
        eprintln!("skipping: reference {SQLITE3} is not available");
        return;
    }
    let db = setup("errors");
    seed(
        &db,
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a INTEGER, b TEXT);\
         CREATE TABLE u(id INTEGER PRIMARY KEY, a INTEGER);\
         CREATE TABLE w(a PRIMARY KEY, b) WITHOUT ROWID;\
         INSERT INTO t VALUES(1,2,'x'),(2,1,'y'),(3,3,'z');\
         INSERT INTO u VALUES(1,9);\
         INSERT INTO w VALUES(1,2);",
    );

    check_queries(
        "errors",
        &db,
        &[
            // Ambiguous unqualified ORDER BY column across a join.
            "SELECT a FROM t JOIN u ORDER BY a;",
            // Unknown columns in ORDER BY, with and without LIMIT/OFFSET.
            "SELECT a FROM t ORDER BY missing;",
            "SELECT a FROM t ORDER BY missing DESC LIMIT 1;",
            "SELECT a FROM t ORDER BY missing DESC LIMIT 1 OFFSET 1;",
            "SELECT id AS x FROM t ORDER BY y;",
            // Unknown collation in ORDER BY.
            "SELECT a FROM t ORDER BY a COLLATE NOPE;",
            "SELECT a FROM t ORDER BY a COLLATE NOPE DESC LIMIT 2 OFFSET 1;",
            // rowid aliases do not exist on WITHOUT ROWID tables.
            "SELECT a FROM w ORDER BY rowid;",
            "SELECT a FROM w ORDER BY _rowid_;",
            "SELECT a FROM w ORDER BY oid DESC LIMIT 1;",
            // Non-integer LIMIT/OFFSET values report datatype mismatch.
            "SELECT a FROM t ORDER BY a LIMIT 'x';",
            "SELECT a FROM t ORDER BY a LIMIT 1 OFFSET NULL;",
            "SELECT a FROM t ORDER BY a LIMIT 1 OFFSET 'x';",
            "SELECT a FROM t ORDER BY a DESC LIMIT NULL;",
        ],
    );
    let _ = fs::remove_dir_all(db.parent().unwrap());
}
