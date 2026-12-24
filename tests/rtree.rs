//! The `rtree` module: schema, updates, constraints and shadow tables.

use std::{
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use rusty_sqlite::{
    exec::executor::{self, QueryResult},
    storage::{pager::Pager, record::Value},
};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn memory() -> Pager {
    Pager::open_memory().expect("open in-memory database")
}

fn run(pager: &mut Pager, sql: &str) -> QueryResult {
    executor::execute(pager, sql).unwrap_or_else(|error| panic!("{sql}: {error}"))
}

fn rows(pager: &mut Pager, sql: &str) -> Vec<Vec<Value>> {
    run(pager, sql).rows
}

fn text(value: &str) -> Value {
    Value::Text(value.to_owned())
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

fn setup() -> Pager {
    let mut pager = memory();
    run(
        &mut pager,
        "CREATE VIRTUAL TABLE t USING rtree(id, minX, maxX, minY, maxY, +aux)",
    );
    pager
}

#[test]
fn schema_is_reported_like_sqlite() {
    let mut pager = setup();
    assert_eq!(
        rows(&mut pager, "PRAGMA table_info(t)"),
        vec![
            vec![
                Value::Integer(0),
                text("id"),
                text("INT"),
                Value::Integer(0),
                Value::Null,
                Value::Integer(0),
            ],
            vec![
                Value::Integer(1),
                text("minX"),
                text("REAL"),
                Value::Integer(0),
                Value::Null,
                Value::Integer(0),
            ],
            vec![
                Value::Integer(2),
                text("maxX"),
                text("REAL"),
                Value::Integer(0),
                Value::Null,
                Value::Integer(0),
            ],
            vec![
                Value::Integer(3),
                text("minY"),
                text("REAL"),
                Value::Integer(0),
                Value::Null,
                Value::Integer(0),
            ],
            vec![
                Value::Integer(4),
                text("maxY"),
                text("REAL"),
                Value::Integer(0),
                Value::Null,
                Value::Integer(0),
            ],
            vec![
                Value::Integer(5),
                text("aux"),
                text(""),
                Value::Integer(0),
                Value::Null,
                Value::Integer(0),
            ],
        ]
    );
}

#[test]
fn inserts_updates_and_deletes() {
    let mut pager = setup();
    run(&mut pager, "INSERT INTO t VALUES(1, 0, 10, 0, 10, 'a')");
    run(&mut pager, "INSERT INTO t(minX,maxX) VALUES(1, 2)");
    assert_eq!(
        rows(&mut pager, "SELECT id,rowid,minX,maxX,minY,maxY,aux FROM t"),
        vec![
            vec![
                Value::Integer(1),
                Value::Integer(1),
                Value::Real(0.0),
                Value::Real(10.0),
                Value::Real(0.0),
                Value::Real(10.0),
                text("a"),
            ],
            vec![
                Value::Integer(2),
                Value::Integer(2),
                Value::Real(1.0),
                Value::Real(2.0),
                Value::Real(0.0),
                Value::Real(0.0),
                Value::Null,
            ],
        ]
    );
    run(&mut pager, "UPDATE t SET id=7, aux='z' WHERE id=1");
    run(&mut pager, "DELETE FROM t WHERE id=2");
    assert_eq!(
        rows(&mut pager, "SELECT id,rowid,aux FROM t"),
        vec![vec![Value::Integer(7), Value::Integer(7), text("z")]]
    );
}

#[test]
#[allow(clippy::excessive_precision)]
fn coordinates_round_toward_the_bounding_box() {
    let mut pager = setup();
    run(
        &mut pager,
        "INSERT INTO t VALUES(8, 1.9, 2.1, 3.9, 4.1, NULL)",
    );
    assert_eq!(
        rows(&mut pager, "SELECT minX,maxX,minY,maxY FROM t"),
        vec![vec![
            Value::Real(1.899_999_976_158_142_1),
            Value::Real(2.100_000_143_051_147_5),
            Value::Real(3.899_999_856_948_852_5),
            Value::Real(4.100_000_381_469_726_6),
        ]]
    );
}

#[test]
fn constraints_are_enforced() {
    let mut pager = setup();
    run(&mut pager, "INSERT INTO t VALUES(1, 0, 10, 0, 10, NULL)");
    let error =
        executor::execute(&mut pager, "INSERT INTO t VALUES(2, 5, 1, 0, 10, NULL)").unwrap_err();
    assert!(
        error
            .to_string()
            .contains("rtree constraint failed: t.(minX<=maxX)")
    );
    let error =
        executor::execute(&mut pager, "INSERT INTO t VALUES(1, 0, 1, 0, 1, NULL)").unwrap_err();
    assert!(error.to_string().contains("UNIQUE constraint failed: t.id"));
    assert_eq!(
        rows(&mut pager, "SELECT count(*) FROM t"),
        vec![vec![Value::Integer(1)]]
    );
}

#[test]
fn null_and_text_values_become_zero() {
    let mut pager = setup();
    run(
        &mut pager,
        "INSERT INTO t VALUES('abc', NULL, NULL, 'x', 'y', NULL)",
    );
    assert_eq!(
        rows(&mut pager, "SELECT id,minX,maxX,minY,maxY FROM t"),
        vec![vec![
            Value::Integer(0),
            Value::Real(0.0),
            Value::Real(0.0),
            Value::Real(0.0),
            Value::Real(0.0),
        ]]
    );
}

#[test]
fn match_and_distance_order_nearest_first() {
    let mut pager = setup();
    for index in [10, 20, 30] {
        run(
            &mut pager,
            &format!(
                "INSERT INTO t VALUES({index}, {index}, {}, {index}, {}, NULL)",
                index + 1,
                index + 1
            ),
        );
    }
    assert_eq!(
        rows(&mut pager, "SELECT id FROM t WHERE id MATCH '20'"),
        vec![vec![Value::Integer(20)]]
    );
    assert_eq!(
        rows(
            &mut pager,
            "SELECT id FROM t WHERE minX MATCH '21,21' ORDER BY distance"
        ),
        vec![
            vec![Value::Integer(20)],
            vec![Value::Integer(30)],
            vec![Value::Integer(10)],
        ]
    );
    assert_eq!(
        rows(
            &mut pager,
            "SELECT id FROM t WHERE minX MATCH '10,11,10,11' ORDER BY id"
        ),
        vec![vec![Value::Integer(10)]]
    );
}

#[test]
fn match_without_a_module_still_errors() {
    let mut pager = memory();
    let error = executor::execute(&mut pager, "SELECT 'a' MATCH 'a'").unwrap_err();
    assert!(
        error
            .to_string()
            .contains("unable to use function MATCH in the requested context")
    );
}

fn temp_db(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("rusty-sqlite-rtree-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir.join("t.db")
}

fn oracle(db: &Path, sql: &str) -> String {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("run sqlite3");
    assert!(
        output.status.success(),
        "sqlite3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output")
}

fn oracle_script(db: &Path, script: &str) {
    let mut child = Command::new(SQLITE3)
        .arg(db)
        .stdin(Stdio::piped())
        .spawn()
        .expect("spawn sqlite3");
    {
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
    }
    let status = child.wait().expect("wait for sqlite3");
    assert!(status.success());
}

#[test]
fn oracle_validates_shadow_tables_written_here() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let db = temp_db("shadow");
    {
        let mut pager = Pager::open_or_create(&db).expect("open database");
        run(
            &mut pager,
            "CREATE VIRTUAL TABLE t USING rtree(id, minX, maxX, minY, maxY, +aux)",
        );
        for index in 1..=60 {
            run(
                &mut pager,
                &format!(
                    "INSERT INTO t VALUES({index}, {index}, {}, {index}, {}, 'a{index}')",
                    index + 5,
                    index + 5
                ),
            );
        }
        run(&mut pager, "UPDATE t SET minX=0 WHERE id=60");
        run(&mut pager, "DELETE FROM t WHERE id=3");
    }
    assert_eq!(oracle(&db, "SELECT count(*) FROM t"), "59\n");
    assert_eq!(oracle(&db, "SELECT rtreecheck('t')"), "ok\n");
    assert_eq!(oracle(&db, "SELECT count(*) FROM t_rowid"), "59\n");
    assert_eq!(
        oracle(&db, "SELECT id,aux FROM t WHERE id IN (1,60) ORDER BY id"),
        "1|a1\n60|a60\n"
    );
}

#[test]
fn reads_a_database_written_by_the_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let db = temp_db("oracle");
    let mut script =
        String::from("CREATE VIRTUAL TABLE t USING rtree(id, minX, maxX, minY, maxY, +aux);\n");
    for index in 1..=80 {
        let _ = writeln!(
            script,
            "INSERT INTO t VALUES({index}, {index}, {}, {index}, {}, 'a{index}');",
            index + 5,
            index + 5
        );
    }
    oracle_script(&db, &script);
    let mut pager = Pager::open(&db).expect("open database");
    assert_eq!(
        rows(&mut pager, "SELECT count(*),min(id),max(id) FROM t"),
        vec![vec![
            Value::Integer(80),
            Value::Integer(1),
            Value::Integer(80)
        ]]
    );
    assert_eq!(
        rows(
            &mut pager,
            "SELECT id,aux FROM t WHERE minX>=50 AND maxX<=56 ORDER BY id"
        ),
        vec![
            vec![Value::Integer(50), text("a50")],
            vec![Value::Integer(51), text("a51")],
        ]
    );
}

#[test]
fn queries_match_the_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let db = temp_db("differential");
    let oracle_db = db.with_file_name("oracle.db");
    let setup = "CREATE VIRTUAL TABLE t USING rtree(id, minX, maxX, minY, maxY, +aux);\n\
                 INSERT INTO t VALUES(1, 0, 10, 0, 10, 'a');\n\
                 INSERT INTO t VALUES(2, 5, 15, 5, 15, 'b');\n\
                 INSERT INTO t VALUES(3, -5, 5, -5, 5, NULL);\n\
                 INSERT INTO t VALUES(4, 1.5, 2.5, 3.5, 4.5, 42);\n\
                 UPDATE t SET maxY=20 WHERE id=2;\n\
                 DELETE FROM t WHERE id=3;\n";
    {
        let mut pager = Pager::open_or_create(&db).expect("open database");
        for statement in setup.split(';').filter(|sql| !sql.trim().is_empty()) {
            run(&mut pager, statement);
        }
    }
    oracle_script(&oracle_db, setup);

    let queries = [
        "SELECT id,minX,maxX,minY,maxY,aux FROM t ORDER BY id",
        "SELECT rowid,id,typeof(minX),typeof(aux) FROM t ORDER BY id",
        "SELECT id FROM t WHERE minX>=1 ORDER BY id",
        "SELECT id FROM t WHERE maxX<=10 AND minY<10 ORDER BY id",
        "SELECT count(*),sum(minX),max(maxY) FROM t",
        "SELECT id FROM t ORDER BY minX, maxY",
    ];
    for query in queries {
        let mut pager = Pager::open(&db).expect("open database");
        let ours = render(&rows(&mut pager, query));
        let theirs = oracle(&oracle_db, query);
        assert_eq!(ours, theirs.trim_end_matches('\n'), "{query}");
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn rtree_i32_and_multiple_dimensions() {
    let mut pager = memory();
    run(
        &mut pager,
        "CREATE VIRTUAL TABLE i USING rtree_i32(id, minX, maxX, minY, maxY, +extra)",
    );
    assert_eq!(
        rows(&mut pager, "PRAGMA table_info(i)"),
        vec![
            vec![
                Value::Integer(0),
                text("id"),
                text("INT"),
                Value::Integer(0),
                Value::Null,
                Value::Integer(0),
            ],
            vec![
                Value::Integer(1),
                text("minX"),
                text("INT"),
                Value::Integer(0),
                Value::Null,
                Value::Integer(0),
            ],
            vec![
                Value::Integer(2),
                text("maxX"),
                text("INT"),
                Value::Integer(0),
                Value::Null,
                Value::Integer(0),
            ],
            vec![
                Value::Integer(3),
                text("minY"),
                text("INT"),
                Value::Integer(0),
                Value::Null,
                Value::Integer(0),
            ],
            vec![
                Value::Integer(4),
                text("maxY"),
                text("INT"),
                Value::Integer(0),
                Value::Null,
                Value::Integer(0),
            ],
            vec![
                Value::Integer(5),
                text("extra"),
                text(""),
                Value::Integer(0),
                Value::Null,
                Value::Integer(0),
            ],
        ]
    );
    run(
        &mut pager,
        "INSERT INTO i VALUES(1, 1.9, 2.1, -3.9, 4.1, 'x')",
    );
    assert_eq!(
        rows(&mut pager, "SELECT id,minX,maxX,minY,maxY,extra FROM i"),
        vec![vec![
            Value::Integer(1),
            Value::Integer(1),
            Value::Integer(2),
            Value::Integer(-3),
            Value::Integer(4),
            text("x"),
        ]]
    );

    run(
        &mut pager,
        "CREATE VIRTUAL TABLE one USING rtree(id,minX,maxX)",
    );
    assert_eq!(
        rows(&mut pager, "SELECT rtreecheck('i')"),
        vec![vec![text("ok")]]
    );
    run(&mut pager, "INSERT INTO one VALUES(1, 0, 5)");
    run(&mut pager, "INSERT INTO one VALUES(2, 4, 9)");
    assert_eq!(
        rows(
            &mut pager,
            "SELECT id FROM one WHERE minX>=4 AND maxX<=10 ORDER BY id"
        ),
        vec![vec![Value::Integer(2)]]
    );

    run(
        &mut pager,
        "CREATE VIRTUAL TABLE three USING rtree(id,minX,maxX,minY,maxY,minZ,maxZ)",
    );
    run(&mut pager, "INSERT INTO three VALUES(7, 0, 1, 2, 3, 4, 5)");
    assert_eq!(
        rows(
            &mut pager,
            "SELECT id,minX,maxX,minY,maxY,minZ,maxZ FROM three"
        ),
        vec![vec![
            Value::Integer(7),
            Value::Real(0.0),
            Value::Real(1.0),
            Value::Real(2.0),
            Value::Real(3.0),
            Value::Real(4.0),
            Value::Real(5.0),
        ]]
    );
    assert_eq!(
        rows(&mut pager, "SELECT rtreecheck('three')"),
        vec![vec![text("ok")]]
    );
}

#[test]
fn table_xinfo_hides_the_internal_distance_column() {
    let mut pager = setup();
    let info = rows(&mut pager, "PRAGMA table_info(t)");
    let xinfo = rows(&mut pager, "PRAGMA table_xinfo(t)");
    assert_eq!(info.len(), 6);
    assert_eq!(xinfo.len(), 6);
    for (plain, extended) in info.iter().zip(&xinfo) {
        assert_eq!(&plain[..6], &extended[..6]);
        assert_eq!(extended[6], Value::Integer(0));
    }

    let mut geopoly = memory();
    run(&mut geopoly, "CREATE VIRTUAL TABLE g USING geopoly(name)");
    assert_eq!(rows(&mut geopoly, "PRAGMA table_xinfo(g)").len(), 2);
}

#[test]
fn create_errors_match_the_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let cases = [
        "CREATE VIRTUAL TABLE t USING rtree(id,minX)",
        "CREATE VIRTUAL TABLE t USING rtree(id,minX,maxX,minY)",
        "CREATE VIRTUAL TABLE t USING rtree(id,a,b,c,d,e,f,g,h,i,j,k)",
        "CREATE VIRTUAL TABLE t USING rtree(id,a,b,+x,c,d)",
        "CREATE VIRTUAL TABLE t USING rtree()",
        "CREATE VIRTUAL TABLE t USING geopoly(a0,a1,a2,a3,a4,a5,a6,a7,a8,a9,a10,a11,a12,a13,a14,a15,a16,a17,a18,a19,a20,a21,a22,a23,a24,a25,a26,a27,a28,a29,a30,a31,a32,a33,a34,a35,a36,a37,a38,a39,a40,a41,a42,a43,a44,a45,a46,a47,a48,a49,a50,a51,a52,a53,a54,a55,a56,a57,a58,a59,a60,a61,a62,a63,a64,a65,a66,a67,a68,a69,a70,a71,a72,a73,a74,a75,a76,a77,a78,a79,a80,a81,a82,a83,a84,a85,a86,a87,a88,a89,a90,a91,a92,a93,a94,a95,a96,a97,a98,a99,a100)",
    ];
    for (index, sql) in cases.iter().enumerate() {
        let db = temp_db(&format!("create_error_{index}"));
        let output = Command::new(SQLITE3)
            .arg(&db)
            .arg(sql)
            .output()
            .expect("run sqlite3");
        assert!(!output.status.success(), "{sql}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        let expected = stderr
            .trim()
            .split_once("argument: ")
            .map_or_else(|| stderr.trim().to_owned(), |(_, rest)| rest.to_owned());
        let mut pager = memory();
        let error = executor::execute(&mut pager, sql).unwrap_err();
        assert_eq!(error.to_string(), expected, "{sql}");
    }
}

#[test]
fn shadow_tables_match_the_oracle_after_create() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let db = temp_db("shadow_create");
    let mut pager = Pager::open_or_create(&db).expect("open database");
    run(
        &mut pager,
        "CREATE VIRTUAL TABLE t USING rtree(id,minX,maxX,minY,maxY,+aux TEXT)",
    );
    let ours = render(&rows(
        &mut pager,
        "SELECT name || '|' || sql FROM sqlite_schema ORDER BY name",
    ));
    drop(pager);
    let expected = oracle(
        &db,
        "SELECT name || '|' || sql FROM sqlite_schema ORDER BY name",
    );
    assert_eq!(ours, expected.trim_end_matches('\n'));
    assert_eq!(
        oracle(&db, "SELECT count(*), length(data) FROM t_node"),
        "1|1228\n"
    );
    assert_eq!(
        oracle(&db, "SELECT rtreedepth(data) FROM t_node WHERE nodeno=1"),
        "0\n"
    );
    assert_eq!(oracle(&db, "SELECT rtreecheck('t')"), "ok\n");
}

#[test]
fn match_queries_cover_boxes_rowids_and_neighbours() {
    let mut pager = setup();
    run(&mut pager, "INSERT INTO t VALUES(1, 0, 10, 0, 10, NULL)");
    run(&mut pager, "INSERT INTO t VALUES(2, 20, 30, 20, 30, NULL)");
    run(&mut pager, "INSERT INTO t VALUES(3, 5, 15, 5, 15, NULL)");
    assert_eq!(
        rows(
            &mut pager,
            "SELECT id FROM t WHERE minX MATCH '4,6,4,6' ORDER BY id"
        ),
        vec![vec![Value::Integer(1)], vec![Value::Integer(3)]]
    );
    assert_eq!(
        rows(&mut pager, "SELECT id FROM t WHERE id MATCH 2"),
        vec![vec![Value::Integer(2)]]
    );
    assert_eq!(
        rows(
            &mut pager,
            "SELECT id FROM t WHERE minX MATCH '19,19' ORDER BY distance"
        ),
        vec![
            vec![Value::Integer(2)],
            vec![Value::Integer(3)],
            vec![Value::Integer(1)],
        ]
    );
    assert_eq!(
        rows(
            &mut pager,
            "SELECT id FROM t WHERE minX MATCH '19,19' ORDER BY distance LIMIT 1"
        ),
        vec![vec![Value::Integer(2)]]
    );
    assert_eq!(
        rows(
            &mut pager,
            "SELECT id FROM t WHERE minX MATCH '[19, 19]' ORDER BY distance LIMIT 1"
        ),
        vec![vec![Value::Integer(2)]]
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn conflicts_rollback_and_bulk_inserts() {
    let mut pager = setup();
    run(&mut pager, "INSERT INTO t VALUES(1, 0, 1, 0, 1, 'a')");
    run(&mut pager, "INSERT INTO t VALUES(2, 2, 3, 2, 3, 'b')");
    let error =
        executor::execute(&mut pager, "INSERT INTO t VALUES(1, 4, 5, 4, 5, 'dup')").unwrap_err();
    assert!(error.to_string().contains("UNIQUE constraint failed: t.id"));
    let error = executor::execute(&mut pager, "INSERT INTO t VALUES(3, 4, 5, 4, 5)").unwrap_err();
    assert_eq!(
        error.to_string(),
        "table t has 6 columns but 5 values were supplied"
    );
    let error = executor::execute(&mut pager, "INSERT INTO t(id,minX) VALUES(3,4,5)").unwrap_err();
    assert_eq!(error.to_string(), "3 values for 2 columns");

    run(
        &mut pager,
        "INSERT OR REPLACE INTO t VALUES(1, 5, 6, 5, 6, 'r')",
    );
    assert_eq!(
        rows(&mut pager, "SELECT aux FROM t WHERE id=1"),
        vec![vec![text("r")]]
    );
    run(
        &mut pager,
        "INSERT OR IGNORE INTO t VALUES(1, 50, 60, 50, 60, 'i')",
    );
    assert_eq!(
        rows(&mut pager, "SELECT aux FROM t WHERE id=1"),
        vec![vec![text("r")]]
    );
    run(
        &mut pager,
        "INSERT OR IGNORE INTO t VALUES(9, 10, 1, 0, 0, 'bad')",
    );
    assert_eq!(
        rows(&mut pager, "SELECT count(*) FROM t"),
        vec![vec![Value::Integer(2)]]
    );

    let error = executor::execute(
        &mut pager,
        "INSERT INTO t VALUES(100, 0, 1, 0, 1, 'x'),(101, 5, 1, 0, 1, 'y')",
    )
    .unwrap_err();
    assert!(error.to_string().contains("rtree constraint failed"));
    assert_eq!(
        rows(&mut pager, "SELECT count(*) FROM t"),
        vec![vec![Value::Integer(2)]]
    );
    assert_eq!(
        rows(&mut pager, "SELECT count(*) FROM t_rowid"),
        vec![vec![Value::Integer(2)]]
    );

    run(&mut pager, "BEGIN");
    run(&mut pager, "INSERT INTO t VALUES(7, 0, 1, 0, 1, 'tx')");
    assert_eq!(
        rows(&mut pager, "SELECT count(*) FROM t"),
        vec![vec![Value::Integer(3)]]
    );
    run(&mut pager, "ROLLBACK");
    assert_eq!(
        rows(&mut pager, "SELECT count(*) FROM t"),
        vec![vec![Value::Integer(2)]]
    );
    assert_eq!(
        rows(&mut pager, "SELECT count(*) FROM t_rowid"),
        vec![vec![Value::Integer(2)]]
    );

    run(&mut pager, "SAVEPOINT s");
    run(&mut pager, "INSERT INTO t VALUES(8, 0, 1, 0, 1, 'sp')");
    assert_eq!(
        rows(&mut pager, "SELECT count(*) FROM t"),
        vec![vec![Value::Integer(3)]]
    );
    run(&mut pager, "ROLLBACK TO s");
    run(&mut pager, "RELEASE s");
    assert_eq!(
        rows(&mut pager, "SELECT count(*) FROM t"),
        vec![vec![Value::Integer(2)]]
    );

    run(
        &mut pager,
        "WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM c WHERE x<3) \
         INSERT INTO t SELECT x*10, x, x+1, x, x+1, 'c'||x FROM c",
    );
    assert_eq!(
        rows(&mut pager, "SELECT id FROM t ORDER BY id"),
        vec![
            vec![Value::Integer(1)],
            vec![Value::Integer(2)],
            vec![Value::Integer(10)],
            vec![Value::Integer(20)],
            vec![Value::Integer(30)],
        ]
    );

    run(&mut pager, "ALTER TABLE t RENAME TO t2");
    assert_eq!(
        rows(&mut pager, "SELECT name FROM sqlite_schema ORDER BY name"),
        vec![
            vec![text("t2")],
            vec![text("t2_node")],
            vec![text("t2_parent")],
            vec![text("t2_rowid")],
        ]
    );
    run(&mut pager, "INSERT INTO t2 VALUES(50, 0, 1, 0, 1, 'z')");
    assert_eq!(
        rows(&mut pager, "SELECT count(*) FROM t2"),
        vec![vec![Value::Integer(6)]]
    );
    assert_eq!(
        rows(&mut pager, "SELECT rtreecheck('t2')"),
        vec![vec![text("ok")]]
    );
}

#[test]
fn rtreecheck_and_integrity_check_report_shadow_corruption() {
    let mut pager = setup();
    run(&mut pager, "INSERT INTO t VALUES(1, 0, 1, 0, 1, NULL)");
    run(&mut pager, "INSERT INTO t VALUES(2, 2, 3, 2, 3, NULL)");
    assert_eq!(
        rows(&mut pager, "SELECT rtreecheck('t')"),
        vec![vec![text("ok")]]
    );
    assert_eq!(
        rows(&mut pager, "PRAGMA integrity_check"),
        vec![vec![text("ok")]]
    );
    run(
        &mut pager,
        "UPDATE t_node SET data=x'000000010000000000000001' WHERE nodeno=1",
    );
    let report = rows(&mut pager, "SELECT rtreecheck('t')");
    assert!(
        report[0][0]
            .to_cli_string()
            .contains("Node 1 is too small for cell count")
    );
    let integrity = rows(&mut pager, "PRAGMA integrity_check");
    assert!(
        integrity
            .iter()
            .any(|row| row[0].to_cli_string().contains("In RTree main.t:"))
    );
}

#[test]
fn deep_trees_round_trip_between_engines() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let ours_db = temp_db("deep_ours");
    {
        let mut pager = Pager::open_or_create(&ours_db).expect("open database");
        run(
            &mut pager,
            "CREATE VIRTUAL TABLE t USING rtree(id,minX,maxX,minY,maxY,+aux)",
        );
        run(
            &mut pager,
            "WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM c WHERE x<2700) \
             INSERT INTO t SELECT x, x, x+5, x, x+5, 'a'||x FROM c",
        );
        assert_eq!(
            rows(&mut pager, "SELECT count(*) FROM t"),
            vec![vec![Value::Integer(2700)]]
        );
        assert_eq!(
            rows(
                &mut pager,
                "SELECT rtreedepth(data) FROM t_node WHERE nodeno=1"
            ),
            vec![vec![Value::Integer(2)]]
        );
        assert_eq!(
            rows(&mut pager, "SELECT rtreecheck('t')"),
            vec![vec![text("ok")]]
        );
    }
    assert_eq!(
        oracle(&ours_db, "SELECT count(*),min(id),max(id) FROM t"),
        "2700|1|2700\n"
    );
    assert_eq!(oracle(&ours_db, "SELECT rtreecheck('t')"), "ok\n");
    assert_eq!(
        oracle(
            &ours_db,
            "SELECT id,aux FROM t WHERE id IN (1,137,2700) ORDER BY id"
        ),
        "1|a1\n137|a137\n2700|a2700\n"
    );

    let oracle_db = temp_db("deep_oracle");
    let mut script =
        String::from("CREATE VIRTUAL TABLE t USING rtree(id,minX,maxX,minY,maxY,+aux);\n");
    script.push_str(
        "WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM c WHERE x<2700) \
         INSERT INTO t SELECT x, x, x+5, x, x+5, 'a'||x FROM c;\n",
    );
    oracle_script(&oracle_db, &script);
    let mut pager = Pager::open_rw(&oracle_db).expect("open database");
    assert_eq!(
        rows(&mut pager, "SELECT count(*) FROM t"),
        vec![vec![Value::Integer(2700)]]
    );
    assert_eq!(
        rows(
            &mut pager,
            "SELECT id,aux FROM t WHERE id IN (1,137,2700) ORDER BY id"
        ),
        vec![
            vec![Value::Integer(1), text("a1")],
            vec![Value::Integer(137), text("a137")],
            vec![Value::Integer(2700), text("a2700")],
        ]
    );
    assert_eq!(
        rows(&mut pager, "SELECT rtreecheck('t')"),
        vec![vec![text("ok")]]
    );
    run(&mut pager, "UPDATE t SET minX=minX-1, aux='u' WHERE id=137");
    run(&mut pager, "DELETE FROM t WHERE id>2600");
    run(&mut pager, "INSERT INTO t VALUES(9999, 0, 1, 0, 1, 'new')");
    assert_eq!(
        rows(&mut pager, "SELECT count(*) FROM t"),
        vec![vec![Value::Integer(2601)]]
    );
    assert_eq!(
        rows(&mut pager, "SELECT rtreecheck('t')"),
        vec![vec![text("ok")]]
    );
    drop(pager);
    assert_eq!(oracle(&oracle_db, "SELECT count(*) FROM t"), "2601\n");
    assert_eq!(oracle(&oracle_db, "SELECT rtreecheck('t')"), "ok\n");
    assert_eq!(
        oracle(
            &oracle_db,
            "SELECT id,minX,aux FROM t WHERE id IN (1,137,9999) ORDER BY id"
        ),
        "1|1.0|a1\n137|136.0|u\n9999|0.0|new\n"
    );
}
