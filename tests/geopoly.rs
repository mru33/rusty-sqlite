//! The `geopoly` module and its scalar functions, checked against SQLite.

use std::{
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

const SQUARE: &str = "[[0,0],[10,0],[10,10],[0,10],[0,0]]";

#[test]
fn json_blob_and_area_round_trip() {
    let mut pager = memory();
    let row = rows(
        &mut pager,
        "SELECT geopoly_json('[[0,0],[10,0],[10,10],[0,10],[0,0]]'), \
                geopoly_area('[[0,0],[10,0],[10,10],[0,10],[0,0]]'), \
                geopoly_json(geopoly_blob('[[0,0],[10,0],[10,10],[0,10],[0,0]]')), \
                hex(geopoly_blob('[[0,0],[1,0],[1,1],[0,1],[0,0]]'))",
    );
    assert_eq!(
        row,
        vec![vec![
            text("[[0.0,0.0],[10.0,0.0],[10.0,10.0],[0.0,10.0],[0.0,0.0]]"),
            Value::Real(100.0),
            text("[[0.0,0.0],[10.0,0.0],[10.0,10.0],[0.0,10.0],[0.0,0.0]]"),
            text("0100000400000000000000000000803F000000000000803F0000803F000000000000803F"),
        ]]
    );
}

#[test]
fn invalid_polygons_are_null() {
    let mut pager = memory();
    assert_eq!(
        rows(
            &mut pager,
            "SELECT geopoly_json('[]'), geopoly_json('[[0,0],[1,0],[1,1]]'), \
                    geopoly_json('[[0,0],[1,0],[1,1],[0,1]]'), \
                    geopoly_area(NULL), geopoly_blob(42), geopoly_bbox(x'0102')",
        ),
        vec![vec![
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
        ]]
    );
}

#[test]
fn overlap_and_within_classify_polygons() {
    let mut pager = memory();
    let row = rows(
        &mut pager,
        "SELECT geopoly_overlap('[[0,0],[10,0],[10,10],[0,10],[0,0]]','[[1,1],[3,1],[3,3],[1,3],[1,1]]'), \
                geopoly_overlap('[[1,1],[3,1],[3,3],[1,3],[1,1]]','[[0,0],[10,0],[10,10],[0,10],[0,0]]'), \
                geopoly_overlap('[[0,0],[10,0],[10,10],[0,10],[0,0]]','[[0,0],[10,0],[10,10],[0,10],[0,0]]'), \
                geopoly_overlap('[[0,0],[1,0],[1,1],[0,1],[0,0]]','[[5,5],[6,5],[6,6],[5,6],[5,5]]'), \
                geopoly_within('[[1,1],[3,1],[3,3],[1,3],[1,1]]','[[0,0],[10,0],[10,10],[0,10],[0,0]]'), \
                geopoly_within('[[0,0],[10,0],[10,10],[0,10],[0,0]]','[[1,1],[3,1],[3,3],[1,3],[1,1]]'), \
                geopoly_within('[[0,0],[10,0],[10,10],[0,10],[0,0]]','[[0,0],[10,0],[10,10],[0,10],[0,0]]')",
    );
    assert_eq!(
        row,
        vec![vec![
            Value::Integer(3),
            Value::Integer(2),
            Value::Integer(4),
            Value::Integer(0),
            Value::Integer(1),
            Value::Integer(0),
            Value::Integer(2),
        ]]
    );
}

#[test]
fn contains_point_bbox_and_xform() {
    let mut pager = memory();
    let row = rows(
        &mut pager,
        "SELECT geopoly_contains_point('[[0,0],[10,0],[10,10],[0,10],[0,0]]',5,5), \
                geopoly_contains_point('[[0,0],[10,0],[10,10],[0,10],[0,0]]',0,5), \
                geopoly_contains_point('[[0,0],[10,0],[10,10],[0,10],[0,0]]',15,5), \
                geopoly_json(geopoly_bbox('[[2,3],[9,3],[9,11],[2,11],[2,3]]')), \
                geopoly_json(geopoly_xform('[[0,0],[1,0],[1,1],[0,1],[0,0]]',2,0,0,3,5,7)), \
                geopoly_json(geopoly_ccw('[[0,0],[0,10],[10,10],[10,0],[0,0]]'))",
    );
    assert_eq!(
        row,
        vec![vec![
            Value::Integer(2),
            Value::Integer(1),
            Value::Integer(0),
            text("[[2.0,3.0],[9.0,3.0],[9.0,11.0],[2.0,11.0],[2.0,3.0]]"),
            text("[[5.0,7.0],[7.0,7.0],[7.0,10.0],[5.0,10.0],[5.0,7.0]]"),
            text("[[0.0,0.0],[10.0,0.0],[10.0,10.0],[0.0,10.0],[0.0,0.0]]"),
        ]]
    );
}

#[test]
fn virtual_table_round_trip() {
    let mut pager = memory();
    run(&mut pager, "CREATE VIRTUAL TABLE g USING geopoly(name)");
    run(
        &mut pager,
        "INSERT INTO g(_shape,name) VALUES('[[0,0],[10,0],[10,10],[0,10],[0,0]]','sq')",
    );
    run(
        &mut pager,
        "INSERT INTO g(_shape,name) VALUES('[[2,2],[8,2],[8,8],[2,8],[2,2]]','inner')",
    );
    assert_eq!(
        rows(
            &mut pager,
            "SELECT rowid, name, geopoly_area(_shape) FROM g"
        ),
        vec![
            vec![Value::Integer(1), text("sq"), Value::Real(100.0)],
            vec![Value::Integer(2), text("inner"), Value::Real(36.0)],
        ]
    );
    assert_eq!(
        rows(
            &mut pager,
            "SELECT rowid FROM g WHERE geopoly_overlap(_shape,'[[1,1],[9,1],[9,9],[1,9],[1,1]]')",
        ),
        vec![vec![Value::Integer(1)], vec![Value::Integer(2)]]
    );
    run(&mut pager, "UPDATE g SET name='renamed' WHERE rowid=1");
    run(&mut pager, "DELETE FROM g WHERE rowid=2");
    assert_eq!(
        rows(&mut pager, "SELECT rowid, name FROM g"),
        vec![vec![Value::Integer(1), text("renamed")]]
    );
}

#[test]
fn invalid_shape_is_rejected() {
    let mut pager = memory();
    run(&mut pager, "CREATE VIRTUAL TABLE g USING geopoly(name)");
    let error = executor::execute(
        &mut pager,
        "INSERT INTO g(_shape,name) VALUES('not a polygon','x')",
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("_shape does not contain a valid polygon")
    );
    assert_eq!(
        rows(&mut pager, "SELECT count(*) FROM g")[0][0],
        Value::Integer(0)
    );
}

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-geopoly-{}-{name}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir.join("g.db")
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

#[test]
fn oracle_reads_shadow_tables_written_here() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let db = temp_db("shadow");
    {
        let mut pager = Pager::open_or_create(&db).expect("open database");
        run(&mut pager, "CREATE VIRTUAL TABLE g USING geopoly(name)");
        run(
            &mut pager,
            "INSERT INTO g(_shape,name) VALUES('[[0,0],[10,0],[10,10],[0,10],[0,0]]','sq')",
        );
        run(
            &mut pager,
            "INSERT INTO g(_shape,name) VALUES('[[2,2],[8,2],[8,8],[2,8],[2,2]]','inner')",
        );
    }
    assert_eq!(
        oracle(
            &db,
            "SELECT rowid,name,geopoly_json(_shape) FROM g ORDER BY rowid"
        ),
        "1|sq|[[0.0,0.0],[10.0,0.0],[10.0,10.0],[0.0,10.0],[0.0,0.0]]\n\
         2|inner|[[2.0,2.0],[8.0,2.0],[8.0,8.0],[2.0,8.0],[2.0,2.0]]\n"
    );
    assert_eq!(
        oracle(
            &db,
            "SELECT rowid FROM g WHERE geopoly_overlap(_shape,'[[1,1],[9,1],[9,9],[1,9],[1,1]]') ORDER BY rowid"
        ),
        "1\n2\n"
    );
    assert_eq!(oracle(&db, "SELECT count(*) FROM g_rowid"), "2\n");
}

#[test]
fn reads_a_database_written_by_the_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let db = temp_db("oracle");
    let output = Command::new(SQLITE3)
        .arg(&db)
        .stdin(Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            child
                .stdin
                .take()
                .unwrap()
                .write_all(
                    b"CREATE VIRTUAL TABLE g USING geopoly(name);\
                      INSERT INTO g(_shape,name) VALUES('[[0,0],[10,0],[10,10],[0,10],[0,0]]','sq');\
                      INSERT INTO g(_shape,name) VALUES('[[2,2],[8,2],[8,8],[2,8],[2,2]]','inner');",
                )?;
            child.wait()
        })
        .expect("run sqlite3");
    assert!(output.success());
    let mut pager = Pager::open(&db).expect("open database");
    assert_eq!(
        rows(&mut pager, "SELECT rowid,name,geopoly_area(_shape) FROM g"),
        vec![
            vec![Value::Integer(1), text("sq"), Value::Real(100.0)],
            vec![Value::Integer(2), text("inner"), Value::Real(36.0)],
        ]
    );
}

#[test]
fn functions_match_the_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let script = format!(
        "SELECT geopoly_json('{SQUARE}');\
         SELECT geopoly_json('[[0,0],[10,0],[10,10],[0,10]]');\
         SELECT geopoly_area('{SQUARE}');\
         SELECT geopoly_area('[[0,0],[0,10],[10,10],[10,0],[0,0]]');\
         SELECT geopoly_json(geopoly_bbox('[[2,3],[9,3],[9,11],[2,11],[2,3]]'));\
         SELECT geopoly_json(geopoly_ccw('[[0,0],[0,10],[10,10],[10,0],[0,0]]'));\
         SELECT geopoly_json(geopoly_xform('[[0,0],[1,0],[1,1],[0,1],[0,0]]',2,0,0,3,5,7));\
         SELECT geopoly_overlap('{SQUARE}','[[5,5],[15,5],[15,15],[5,15],[5,5]]');\
         SELECT geopoly_within('{SQUARE}','[[-1,-1],[11,-1],[11,11],[-1,11],[-1,-1]]');\
         SELECT geopoly_contains_point('{SQUARE}',5,5);\
         SELECT geopoly_contains_point('{SQUARE}',0,5);\
         SELECT geopoly_svg('[[0,0],[1,0],[1,1],[0,1],[0,0]]','fill=\"red\"');\
         SELECT geopoly_json(geopoly_regular(0,0,10,4));\
         SELECT hex(geopoly_blob('[[0,0],[1,0],[1,1],[0,1],[0,0]]'));"
    );
    let commands: Vec<&str> = script
        .split(';')
        .filter(|sql| !sql.trim().is_empty())
        .collect();
    let mut pager = memory();
    let mut ours = Vec::new();
    for sql in &commands {
        ours.push(render(&rows(&mut pager, sql)));
    }
    let output = Command::new(SQLITE3)
        .arg(":memory:")
        .arg(&script)
        .output()
        .expect("run sqlite3");
    assert!(output.status.success());
    let expected = String::from_utf8(output.stdout).unwrap();
    assert_eq!(ours.join("\n"), expected.trim_end_matches('\n'));
}

fn oracle_script(script: &str) -> String {
    let output = Command::new(SQLITE3)
        .arg(":memory:")
        .arg(script)
        .output()
        .expect("run sqlite3");
    assert!(
        output.status.success(),
        "sqlite3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output")
}

fn script_output(pager: &mut Pager, queries: &[String]) -> String {
    queries
        .iter()
        .map(|sql| render(&rows(pager, sql)))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn function_matrix_matches_the_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let shapes = [
        "[[0,0],[10,0],[10,10],[0,10],[0,0]]",
        "[[0,0],[0,10],[10,10],[10,0],[0,0]]",
        "[[0,0],[10,0],[10,10],[10,10],[0,10],[0,0]]",
        "[[0,0],[4,0],[4,4],[8,4],[8,8],[0,8],[0,0]]",
        "[[0,0],[4,0],[4,8],[8,8],[8,4],[0,4],[0,0]]",
        "[[1,1],[3,1],[3,3],[1,3],[1,1]]",
        "[[2,2],[8,2],[8,8],[2,8],[2,2]]",
        "[[10,0],[20,0],[20,10],[10,10],[10,0]]",
        "[[0,0],[10,5],[0,10],[0,0]]",
        "[[0.123456789,1e20],[1,0],[1,1],[0,1],[0,0]]",
    ];
    let mut queries = Vec::new();
    for shape in shapes {
        let s = format!("'{shape}'");
        queries.push(format!(
            "SELECT geopoly_json({s}), geopoly_area({s}), hex(geopoly_bbox({s})), hex(geopoly_ccw({s})), hex(geopoly_blob({s}))"
        ));
        queries.push(format!(
            "SELECT geopoly_contains_point({s},0,0), geopoly_contains_point({s},5,5), geopoly_contains_point({s},10,5), geopoly_contains_point({s},20,20)"
        ));
        queries.push(format!(
            "SELECT geopoly_svg({s}), geopoly_svg({s},'fill=\"red\"',42,1.5,NULL,'')"
        ));
        queries.push(format!(
            "SELECT hex(geopoly_xform({s},1,0,0,1,10,20)), hex(geopoly_xform({s},0.5,'2x',0,1,0,0))"
        ));
    }
    for left in shapes {
        for right in shapes {
            queries.push(format!(
                "SELECT geopoly_overlap('{left}','{right}'), geopoly_within('{left}','{right}')"
            ));
        }
    }
    for invalid in [
        "[]",
        "[[0,0],[1,0],[1,1]]",
        "[[0,0],[1,0],[1,1],[0,1]]",
        "[[1.,0],[2,0],[2,1],[0,0],[1.,0]]",
        "[[01,0],[2,0],[2,1],[0,0],[01,0]]",
        "[[0,0],[1,0],[1,1],[0,1],[0,0],]",
        "[[0,0],[1,0],[1,1],[0,1],[0,0]]x",
        "[[0,0],[1,0],[1,1],[0,1],[0,0],[99,99]]",
        "[[0,0],[1,0],[1,1],[0,1],[0,0]]",
    ] {
        let s = format!("'{invalid}'");
        queries.push(format!(
            "SELECT geopoly_json({s}), geopoly_area({s}), hex(geopoly_bbox({s})), hex(geopoly_blob({s})), geopoly_overlap({s},{s})"
        ));
    }
    queries.push(
        "SELECT geopoly_json(42), geopoly_area(x'0102'), geopoly_bbox(NULL), geopoly_blob(42)"
            .to_owned(),
    );
    queries.push(
        "SELECT hex(geopoly_regular(1,2,3,3)), hex(geopoly_regular(1,2,3,7)), hex(geopoly_regular(1,2,0,5)), hex(geopoly_regular(1,2,3,2))"
            .to_owned(),
    );
    queries.push(
        "SELECT geopoly_svg('[[0,0],[1,0],[1,1],[0,1],[0,0]]',x'4142',1e20,1.23456789012345)"
            .to_owned(),
    );
    queries.push(
        "SELECT hex(geopoly_group_bbox('[[0,0],[1,0],[1,1],[0,1],[0,0]]')), geopoly_json(geopoly_group_bbox(NULL))"
            .to_owned(),
    );
    let mut pager = memory();
    let ours = script_output(&mut pager, &queries);
    let script = queries
        .iter()
        .map(|sql| format!("{sql};"))
        .collect::<Vec<_>>()
        .join("\n");
    let expected = oracle_script(&script);
    assert_eq!(ours, expected.trim_end_matches('\n'));
}

#[test]
fn virtual_table_metadata_and_shadow_tables_match_the_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let db = temp_db("metadata");
    let mut pager = Pager::open_or_create(&db).expect("open database");
    run(
        &mut pager,
        "CREATE VIRTUAL TABLE g USING geopoly(name TEXT, score REAL)",
    );
    assert_eq!(
        rows(&mut pager, "PRAGMA table_info(g)"),
        vec![
            vec![
                Value::Integer(0),
                text("_shape"),
                text(""),
                Value::Integer(0),
                Value::Null,
                Value::Integer(0),
            ],
            vec![
                Value::Integer(1),
                text("name"),
                text("TEXT"),
                Value::Integer(0),
                Value::Null,
                Value::Integer(0),
            ],
            vec![
                Value::Integer(2),
                text("score"),
                text("REAL"),
                Value::Integer(0),
                Value::Null,
                Value::Integer(0),
            ],
        ]
    );
    assert_eq!(rows(&mut pager, "PRAGMA table_xinfo(g)").len(), 3);
    assert_eq!(
        rows(&mut pager, "SELECT rtreecheck('g')"),
        vec![vec![text("ok")]]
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
        oracle(&db, "SELECT count(*), length(data) FROM g_node"),
        "1|1228\n"
    );
}

#[test]
fn virtual_table_writes_and_constraints_match_the_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let ours_db = temp_db("writes_ours");
    let oracle_db = temp_db("writes_oracle");
    let statements = [
        "CREATE VIRTUAL TABLE g USING geopoly(name TEXT, score REAL)",
        "INSERT INTO g(_shape,name,score) VALUES('[[0,0],[10,0],[10,10],[0,10],[0,0]]','sq',1)",
        "INSERT INTO g(_shape,name,score) VALUES('[[2,2],[8,2],[8,8],[2,8],[2,2]]','inner',2)",
        "INSERT INTO g(_shape,name,score) VALUES('[[20,20],[25,20],[25,25],[20,25],[20,20]]','far',3)",
        "UPDATE g SET score=score+10 WHERE name='inner'",
        "UPDATE g SET _shape='[[1,1],[9,1],[9,9],[1,9],[1,1]]' WHERE name='inner'",
        "UPDATE g SET rowid=7 WHERE name='far'",
        "INSERT OR REPLACE INTO g(rowid,_shape,name,score) VALUES(7,'[[0,0],[2,0],[2,2],[0,2],[0,0]]','rep',4)",
    ];
    {
        let mut pager = Pager::open_or_create(&ours_db).expect("open database");
        for sql in statements {
            run(&mut pager, sql);
        }
        let error = executor::execute(
            &mut pager,
            "INSERT INTO g(_shape,name) VALUES('not a polygon','bad')",
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("_shape does not contain a valid polygon")
        );
    }
    let script = format!("{};\n", statements.join(";\n"));
    let mut child = Command::new(SQLITE3)
        .arg(&oracle_db)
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
    assert!(child.wait().expect("wait for sqlite3").success());

    let queries = [
        "SELECT rowid,name,score,geopoly_area(_shape) FROM g ORDER BY rowid",
        "SELECT rowid,name FROM g WHERE geopoly_overlap(_shape,'[[1,1],[9,1],[9,9],[1,9],[1,1]]') ORDER BY rowid",
        "SELECT rowid,name FROM g WHERE geopoly_within(_shape,'[[-1,-1],[11,-1],[11,11],[-1,11],[-1,-1]]') ORDER BY rowid",
        "SELECT rowid,hex(_shape),name,score FROM g ORDER BY rowid",
        "SELECT geopoly_json(geopoly_group_bbox(_shape)) FROM g",
    ];
    for query in queries {
        let mut pager = Pager::open(&ours_db).expect("open database");
        let ours = render(&rows(&mut pager, query));
        let theirs = oracle(&oracle_db, query);
        assert_eq!(ours, theirs.trim_end_matches('\n'), "{query}");
    }
    assert_eq!(
        oracle(
            &ours_db,
            "SELECT rowid,name,geopoly_json(_shape) FROM g ORDER BY rowid"
        ),
        "1|sq|[[0.0,0.0],[10.0,0.0],[10.0,10.0],[0.0,10.0],[0.0,0.0]]\n\
         2|inner|[[1.0,1.0],[9.0,1.0],[9.0,9.0],[1.0,9.0],[1.0,1.0]]\n\
         7|rep|[[0.0,0.0],[2.0,0.0],[2.0,2.0],[0.0,2.0],[0.0,0.0]]\n"
    );
    let mut pager = Pager::open(&ours_db).expect("open database");
    assert_eq!(
        rows(&mut pager, "SELECT rtreecheck('g')"),
        vec![vec![text("ok")]]
    );
}

#[test]
fn virtual_table_transactions_and_rename() {
    let mut pager = memory();
    run(&mut pager, "CREATE VIRTUAL TABLE g USING geopoly(name)");
    run(
        &mut pager,
        "INSERT INTO g(_shape,name) VALUES('[[0,0],[10,0],[10,10],[0,10],[0,0]]','sq')",
    );
    run(&mut pager, "BEGIN");
    run(
        &mut pager,
        "INSERT INTO g(_shape,name) VALUES('[[1,1],[2,1],[2,2],[1,2],[1,1]]','tx')",
    );
    assert_eq!(
        rows(&mut pager, "SELECT count(*) FROM g"),
        vec![vec![Value::Integer(2)]]
    );
    run(&mut pager, "ROLLBACK");
    assert_eq!(
        rows(&mut pager, "SELECT count(*) FROM g"),
        vec![vec![Value::Integer(1)]]
    );
    run(&mut pager, "ALTER TABLE g RENAME TO shapes");
    assert_eq!(
        rows(&mut pager, "SELECT name FROM sqlite_schema ORDER BY name"),
        vec![
            vec![text("shapes")],
            vec![text("shapes_node")],
            vec![text("shapes_parent")],
            vec![text("shapes_rowid")],
        ]
    );
    run(
        &mut pager,
        "INSERT INTO shapes(_shape,name) VALUES('[[3,3],[4,3],[4,4],[3,4],[3,3]]','in')",
    );
    assert_eq!(
        rows(&mut pager, "SELECT rowid,name FROM shapes ORDER BY rowid"),
        vec![
            vec![Value::Integer(1), text("sq")],
            vec![Value::Integer(2), text("in")],
        ]
    );
    assert_eq!(
        rows(&mut pager, "SELECT rtreecheck('shapes')"),
        vec![vec![text("ok")]]
    );
}
