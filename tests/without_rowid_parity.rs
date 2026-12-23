//! WITHOUT ROWID parity with the reference SQLite CLI: secondary indexes,
//! primary-key changes, DESC/collated keys, ALTER, STRICT, schema rows,
//! triggers and the REAL-affinity round trip.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use rusty_sqlite::{
    exec::executor,
    storage::{pager::Pager, record::Value},
};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn sqlite3_stdin(db: &Path, sql: &str) -> String {
    let mut child = Command::new(SQLITE3)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to run the reference sqlite3");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(sql.as_bytes())
        .expect("failed to write SQL");
    let output = child.wait_with_output().expect("failed to wait");
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

fn sqlite3_error(db: &Path, sql: &str) -> String {
    let mut child = Command::new(SQLITE3)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to run the reference sqlite3");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(sql.replace(';', ";\n").as_bytes())
        .expect("failed to write SQL");
    let output = child.wait_with_output().expect("failed to wait");
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-wr-parity-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let _ = fs::remove_file(dir.join("ours.db"));
    let _ = fs::remove_file(dir.join("ref.db"));
    dir
}

fn render(rows: &[Vec<Value>]) -> String {
    rows.iter()
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Runs a script on our engine, returning the rendered rows of every
/// statement that produced some (or an `ERR` line for a failure).
fn ours_script(db: &Path, statements: &[&str]) -> String {
    let mut pager = Pager::open_or_create(db).expect("failed to open");
    let mut out = Vec::new();
    for sql in statements {
        match executor::execute(&mut pager, sql) {
            Ok(result) => {
                let text = render(&result.rows);
                if !text.is_empty() {
                    out.push(text);
                }
            }
            Err(err) => out.push(format!("ERR {err}")),
        }
    }
    out.join("\n")
}

/// Runs the same script through the reference CLI and returns its stdout.
fn reference_script(db: &Path, statements: &[&str]) -> String {
    sqlite3_stdin(db, &statements.join(";\n"))
}

/// Differential check: both engines run the script and the visible output
/// (rows of every SELECT, or errors) must match.
fn parity(name: &str, statements: &[&str]) {
    let dir = temp_dir(name);
    let ours = ours_script(&dir.join("ours.db"), statements);
    if oracle_available() {
        let reference = reference_script(&dir.join("ref.db"), statements);
        assert_eq!(ours.trim_end(), reference.trim_end(), "{name}");
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn secondary_indexes_follow_primary_key_changes() {
    parity(
        "indexes",
        &[
            "CREATE TABLE t(a INT PRIMARY KEY, b TEXT UNIQUE, c INT) WITHOUT ROWID",
            "CREATE INDEX t_c ON t(c)",
            "INSERT INTO t VALUES(1,'x',10),(2,'y',20),(3,'z',30)",
            "UPDATE t SET a=4 WHERE a=1",
            "UPDATE t SET b='w' WHERE a=2",
            "INSERT OR REPLACE INTO t VALUES(3,'q',33)",
            "DELETE FROM t WHERE a=4",
            "SELECT * FROM t ORDER BY a",
        ],
    );
}

#[test]
fn desc_primary_key_round_trip() {
    parity(
        "desc",
        &[
            "CREATE TABLE t(a INT, v TEXT, PRIMARY KEY(a DESC)) WITHOUT ROWID",
            "INSERT INTO t VALUES(1,'x'),(3,'z'),(2,'y')",
            "UPDATE t SET a=4 WHERE a=1",
            "SELECT * FROM t",
        ],
    );
}

#[test]
fn collated_primary_key() {
    parity(
        "collated",
        &[
            "CREATE TABLE t(a TEXT COLLATE NOCASE PRIMARY KEY, v TEXT) WITHOUT ROWID",
            "INSERT INTO t VALUES('b',1),('A',2)",
            "SELECT * FROM t",
        ],
    );
}

#[test]
fn upsert_battery() {
    parity(
        "upsert",
        &[
            "CREATE TABLE w(a INT PRIMARY KEY, v TEXT UNIQUE, n INT) WITHOUT ROWID",
            "INSERT INTO w VALUES(1,'x',10)",
            "INSERT INTO w VALUES(1,'q',11) ON CONFLICT DO NOTHING",
            "INSERT INTO w VALUES(1,'q',12) ON CONFLICT(a) DO UPDATE SET n=n+excluded.n",
            "INSERT INTO w VALUES(2,'y',20)",
            "INSERT INTO w VALUES(2,'x',21) ON CONFLICT(v) DO UPDATE SET n=99",
            "INSERT INTO w VALUES(3,'y',30) ON CONFLICT(v) DO UPDATE SET n=n+1 WHERE w.n < 25",
            "INSERT INTO w VALUES(4,'z',40) ON CONFLICT(a) DO UPDATE SET a=a+10",
            "SELECT * FROM w ORDER BY a",
        ],
    );
}

#[test]
fn upsert_target_on_a_column_that_is_both_primary_key_and_unique() {
    parity(
        "upsert-ambiguous",
        &[
            "CREATE TABLE w(a INT PRIMARY KEY UNIQUE, v TEXT) WITHOUT ROWID",
            "INSERT INTO w VALUES(1,'x')",
            "INSERT INTO w VALUES(1,'y') ON CONFLICT(a) DO UPDATE SET v=excluded.v",
            "SELECT * FROM w",
        ],
    );
}

#[test]
fn conflict_battery() {
    parity(
        "conflicts",
        &[
            "CREATE TABLE w(a INT PRIMARY KEY, v TEXT UNIQUE) WITHOUT ROWID",
            "INSERT INTO w VALUES(1,'x'),(2,'y')",
            "INSERT OR IGNORE INTO w VALUES(1,'z')",
            "INSERT OR REPLACE INTO w VALUES(1,'y')",
            "INSERT OR IGNORE INTO w VALUES(3,'y')",
            "INSERT OR REPLACE INTO w VALUES(3,'y')",
            "UPDATE OR IGNORE w SET v='y' WHERE a=1",
            "UPDATE OR REPLACE w SET v='y' WHERE a=1",
            "SELECT * FROM w ORDER BY a",
        ],
    );
}

#[test]
fn returning_battery() {
    parity(
        "returning",
        &[
            "CREATE TABLE w(a INT PRIMARY KEY, v TEXT UNIQUE) WITHOUT ROWID",
            "INSERT INTO w VALUES(1,'x') RETURNING a, v",
            "INSERT INTO w VALUES(1,'y') ON CONFLICT(a) DO UPDATE SET v=excluded.v RETURNING a, v",
            "UPDATE w SET v='z' WHERE a=1 RETURNING a, v",
            "DELETE FROM w WHERE a=1 RETURNING a, v",
        ],
    );
}

#[test]
fn alter_add_and_drop_column() {
    parity(
        "alter",
        &[
            "CREATE TABLE t(a INT PRIMARY KEY, b TEXT, c INT) WITHOUT ROWID",
            "INSERT INTO t VALUES(2,'y',20),(1,'x',10)",
            "ALTER TABLE t ADD COLUMN d INT DEFAULT 7",
            "ALTER TABLE t ADD COLUMN e TEXT",
            "SELECT * FROM t",
            "ALTER TABLE t DROP COLUMN b",
            "SELECT * FROM t",
            "ALTER TABLE t RENAME COLUMN c TO cc",
            "SELECT * FROM t",
        ],
    );
}

#[test]
fn alter_drop_column_before_a_composite_primary_key() {
    parity(
        "alter-composite",
        &[
            "CREATE TABLE t(x INT, a INT, b TEXT, y INT, PRIMARY KEY(b, a)) WITHOUT ROWID",
            "INSERT INTO t VALUES(1,10,'b',100),(2,20,'a',200),(3,10,'a',300)",
            "ALTER TABLE t DROP COLUMN x",
            "SELECT * FROM t",
            "INSERT INTO t VALUES(11,'c',400)",
            "SELECT * FROM t",
        ],
    );
}

#[test]
fn real_affinity_survives_a_cross_engine_update() {
    if !oracle_available() {
        return;
    }
    let dir = temp_dir("real-cross");
    let db = dir.join("ours.db");
    sqlite3_stdin(
        &db,
        "CREATE TABLE w(a REAL PRIMARY KEY, v REAL) WITHOUT ROWID;\
         INSERT INTO w VALUES(1.0, 2.0);",
    );
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(&mut pager, "UPDATE w SET v = 5 WHERE a = 1").unwrap();
    }
    assert_eq!(
        sqlite3_stdin(&db, "SELECT typeof(a), typeof(v), a, v FROM w;").trim(),
        "real|real|1.0|5.0"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cross_engine_delete_handles_trailing_nulls() {
    if !oracle_available() {
        return;
    }
    let dir = temp_dir("trailing-nulls");
    let db = dir.join("ours.db");
    sqlite3_stdin(
        &db,
        "CREATE TABLE w(a INT PRIMARY KEY, b TEXT, c TEXT) WITHOUT ROWID;\
         INSERT INTO w VALUES(1,NULL,NULL),(2,'x',NULL),(3,'y','z');",
    );
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute(&mut pager, "DELETE FROM w WHERE a = 1").unwrap();
        executor::execute(&mut pager, "UPDATE w SET b = NULL WHERE a = 2").unwrap();
        executor::execute(&mut pager, "UPDATE w SET a = 4 WHERE a = 3").unwrap();
    }
    assert_eq!(sqlite3_stdin(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(
        sqlite3_stdin(&db, "SELECT * FROM w ORDER BY a;").trim(),
        "2||\n4|y|z"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn schema_row_shape() {
    let dir = temp_dir("schema");
    let mut pager = Pager::open_or_create(dir.join("ours.db")).unwrap();
    executor::execute(
        &mut pager,
        "CREATE TABLE t(a INT PRIMARY KEY, b TEXT UNIQUE) WITHOUT ROWID",
    )
    .unwrap();
    let ours = render(
        &executor::execute(
            &mut pager,
            "SELECT type,name,tbl_name,rootpage,sql FROM sqlite_schema",
        )
        .unwrap()
        .rows,
    );
    drop(pager);
    if oracle_available() {
        let reference = sqlite3_stdin(
            &dir.join("ref.db"),
            "CREATE TABLE t(a INT PRIMARY KEY, b TEXT UNIQUE) WITHOUT ROWID;\
             SELECT type,name,tbl_name,rootpage,sql FROM sqlite_schema;",
        );
        assert_eq!(ours.trim_end(), reference.trim_end());
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn strict_without_rowid() {
    parity(
        "strict",
        &[
            "CREATE TABLE t(a INT PRIMARY KEY, b TEXT, c ANY) WITHOUT ROWID, STRICT",
            "INSERT INTO t VALUES(1,'x',2)",
            "INSERT INTO t VALUES(2,3,4)",
            "SELECT * FROM t",
        ],
    );
    let dir = temp_dir("strict-bad");
    let mut pager = Pager::open_or_create(dir.join("ours.db")).unwrap();
    executor::execute(
        &mut pager,
        "CREATE TABLE t(a INT PRIMARY KEY, b TEXT) WITHOUT ROWID, STRICT",
    )
    .unwrap();
    let err = executor::execute(&mut pager, "INSERT INTO t VALUES('bad','y')").unwrap_err();
    assert_eq!(err.to_string(), "cannot store TEXT value in INT column t.a");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn autoincrement_is_rejected() {
    let dir = temp_dir("autoinc");
    let mut pager = Pager::open_or_create(dir.join("ours.db")).unwrap();
    let err = executor::execute(
        &mut pager,
        "CREATE TABLE t(a INTEGER PRIMARY KEY AUTOINCREMENT) WITHOUT ROWID",
    )
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("AUTOINCREMENT not allowed on WITHOUT ROWID tables"),
        "{err}"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn real_affinity_round_trip() {
    parity(
        "real",
        &[
            "CREATE TABLE w(a REAL PRIMARY KEY, v REAL) WITHOUT ROWID",
            "INSERT INTO w VALUES(1.0, 2.0)",
            "UPDATE w SET v = v + 1",
            "UPDATE w SET a = a + 1",
            "SELECT typeof(a), typeof(v), a, v FROM w",
        ],
    );
}

#[test]
fn triggers_see_without_rowid_changes() {
    parity(
        "triggers",
        &[
            "CREATE TABLE w(a INT PRIMARY KEY, v TEXT) WITHOUT ROWID",
            "CREATE TABLE log(x TEXT)",
            "CREATE TRIGGER bw BEFORE UPDATE ON w BEGIN UPDATE w SET v='b' WHERE a=NEW.a; INSERT INTO log VALUES('bu'); END",
            "CREATE TRIGGER aw AFTER UPDATE ON w BEGIN INSERT INTO log VALUES('au'); END",
            "CREATE TRIGGER bd BEFORE DELETE ON w BEGIN INSERT INTO log VALUES('bd'); END",
            "INSERT INTO w VALUES(1,'x'),(2,'y')",
            "UPDATE w SET a=3 WHERE a=1",
            "DELETE FROM w WHERE a=2",
            "SELECT * FROM w",
            "SELECT * FROM log",
        ],
    );
}

#[test]
fn no_op_update_keeps_the_row() {
    parity(
        "noop",
        &[
            "CREATE TABLE w(a INT PRIMARY KEY, v TEXT) WITHOUT ROWID",
            "INSERT INTO w VALUES(1,'x')",
            "UPDATE w SET a=a, v=v WHERE a=1",
            "UPDATE w SET v='x' WHERE a=1",
            "SELECT * FROM w",
        ],
    );
}

#[test]
fn multiple_primary_keys_are_rejected() {
    let dir = temp_dir("multi-pk");
    let mut pager = Pager::open_or_create(dir.join("ours.db")).unwrap();
    for sql in [
        "CREATE TABLE t(a INT PRIMARY KEY, b INT PRIMARY KEY) WITHOUT ROWID",
        "CREATE TABLE u(a INT PRIMARY KEY, b INT, PRIMARY KEY(b)) WITHOUT ROWID",
    ] {
        let err = executor::execute(&mut pager, sql).unwrap_err();
        assert!(
            err.to_string().contains("more than one primary key"),
            "{sql}: {err}"
        );
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn primary_key_uniqueness_deduplicates_like_the_record() {
    // A repeated key column with the same collation is one stored field, so
    // 'x' and 'x' collide but a second value cannot sneak past the check.
    parity(
        "pk-dedup-same",
        &[
            "CREATE TABLE t(a TEXT, v INT, PRIMARY KEY(a, a)) WITHOUT ROWID",
            "INSERT INTO t VALUES('x',1)",
            "SELECT * FROM t",
        ],
    );
    let dir = temp_dir("pk-dedup-dup");
    let mut pager = Pager::open_or_create(dir.join("ours.db")).unwrap();
    executor::execute(
        &mut pager,
        "CREATE TABLE t(a TEXT, v INT, PRIMARY KEY(a, a)) WITHOUT ROWID",
    )
    .unwrap();
    executor::execute(&mut pager, "INSERT INTO t VALUES('x',1)").unwrap();
    let err = executor::execute(&mut pager, "INSERT INTO t VALUES('x',2)").unwrap_err();
    assert_eq!(
        err.to_string(),
        "constraint failed: UNIQUE constraint failed: t.a"
    );
    let _ = fs::remove_dir_all(dir);

    // A repeated key column with a different collation is two fields, and
    // the error names the column twice.
    parity(
        "pk-dedup-collate",
        &[
            "CREATE TABLE u(a TEXT, v INT, PRIMARY KEY(a, a COLLATE NOCASE)) WITHOUT ROWID",
            "INSERT INTO u VALUES('x',1)",
            "INSERT INTO u VALUES('X',2)",
            "INSERT INTO u VALUES('y',3)",
            "SELECT * FROM u",
        ],
    );
    let dir = temp_dir("pk-dedup-collate-dup");
    let mut pager = Pager::open_or_create(dir.join("ours.db")).unwrap();
    executor::execute(
        &mut pager,
        "CREATE TABLE u(a TEXT, v INT, PRIMARY KEY(a, a COLLATE NOCASE)) WITHOUT ROWID",
    )
    .unwrap();
    executor::execute(&mut pager, "INSERT INTO u VALUES('y',3)").unwrap();
    let err = executor::execute(&mut pager, "INSERT INTO u VALUES('y',4)").unwrap_err();
    assert_eq!(
        err.to_string(),
        "constraint failed: UNIQUE constraint failed: u.a, u.a"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn error_precedence_matches_sqlite() {
    let dir = temp_dir("precedence");
    let schema = "CREATE TABLE w(a INT PRIMARY KEY, b TEXT UNIQUE, c TEXT UNIQUE) WITHOUT ROWID;\
                  INSERT INTO w VALUES(1,'b1','c1'),(2,'b2','c2');";
    let sql = format!("{schema}INSERT INTO w VALUES(1,'b2','c2');");
    let pager = Pager::open_or_create(dir.join("ours.db")).unwrap();
    let mut pager = pager;
    for statement in schema.split(';').filter(|sql| !sql.trim().is_empty()) {
        executor::execute(&mut pager, statement).unwrap();
    }
    let err = executor::execute(&mut pager, "INSERT INTO w VALUES(1,'b2','c2')").unwrap_err();
    assert_eq!(
        err.to_string(),
        "constraint failed: UNIQUE constraint failed: w.c"
    );
    drop(pager);
    if oracle_available() {
        let reference = sqlite3_error(&dir.join("ref.db"), &sql);
        assert!(
            reference.contains("UNIQUE constraint failed: w.c"),
            "{reference}"
        );
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn our_without_rowid_writes_pass_the_reference_integrity_check() {
    if !oracle_available() {
        return;
    }
    let dir = temp_dir("integrity");
    {
        let mut pager = Pager::open_or_create(dir.join("ours.db")).unwrap();
        executor::execute(
            &mut pager,
            "CREATE TABLE t(a INT PRIMARY KEY, b TEXT UNIQUE, c INT) WITHOUT ROWID",
        )
        .unwrap();
        executor::execute(&mut pager, "CREATE INDEX t_c ON t(c)").unwrap();
        let values: Vec<String> = (0..500)
            .map(|i| format!("({i}, 'v {i}', {})", i % 37))
            .collect();
        executor::execute(
            &mut pager,
            &format!("INSERT INTO t VALUES {}", values.join(", ")),
        )
        .unwrap();
        executor::execute(&mut pager, "UPDATE t SET a=a+1000 WHERE a<10").unwrap();
        executor::execute(&mut pager, "UPDATE OR REPLACE t SET b='dup' WHERE a=100").unwrap();
        executor::execute(&mut pager, "DELETE FROM t WHERE a>=250").unwrap();
        executor::execute(&mut pager, "DROP INDEX t_c").unwrap();
        executor::execute(&mut pager, "ALTER TABLE t ADD COLUMN d INT DEFAULT 5").unwrap();
        executor::execute(&mut pager, "ALTER TABLE t DROP COLUMN c").unwrap();
    }
    let db = dir.join("ours.db");
    assert_eq!(sqlite3_stdin(&db, "PRAGMA integrity_check;").trim(), "ok");
    let count = sqlite3_stdin(&db, "SELECT count(*) FROM t;");
    assert_eq!(count.trim(), "240");
    let _ = fs::remove_dir_all(dir);
}
