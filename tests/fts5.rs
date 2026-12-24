//! FTS5: shadow schema, writes, MATCH, tokenizers, ranking, auxiliary
//! functions, content modes, commands and `fts5vocab`.
//!
//! Most behaviour is checked differentially against the reference `sqlite3`
//! in `no rust/`; structural checks run against the engine alone.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{
    exec::executor::{self, QueryResult},
    storage::{pager::Pager, record::Value},
};

const SQLITE3: &str = "no rust/sqlite3";

fn memory() -> Pager {
    Pager::open_memory().expect("open in-memory database")
}

fn run(pager: &mut Pager, sql: &str) -> QueryResult {
    executor::execute(pager, sql).unwrap_or_else(|error| panic!("{sql}: {error}"))
}

fn values(pager: &mut Pager, sql: &str) -> Vec<Value> {
    run(pager, sql)
        .rows
        .into_iter()
        .map(|row| row.into_iter().next().unwrap_or(Value::Null))
        .collect()
}

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rusty-sqlite-fts5-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn render(results: &[QueryResult]) -> String {
    results
        .iter()
        .flat_map(|result| result.rows.iter())
        .map(|row| {
            row.iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn our_script(db: &Path, sql: &str) -> String {
    let mut pager = Pager::open_or_create(db).expect("open database");
    let results = executor::execute_all(&mut pager, sql).expect("script failed");
    render(&results)
}

fn oracle_script(db: &Path, sql: &str) -> String {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("run reference sqlite3");
    assert!(
        output.status.success(),
        "reference sqlite3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("oracle output is UTF-8")
}

/// Runs `sql` in both engines and compares the SELECT output.
fn assert_script(name: &str, sql: &str) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir(name);
    let expected = oracle_script(&dir.join("ref.db"), sql);
    let actual = our_script(&dir.join("ours.db"), sql);
    assert_eq!(actual.trim_end(), expected.trim_end(), "script {name}");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn creates_shadow_schema() {
    let mut pager = memory();
    run(&mut pager, "CREATE VIRTUAL TABLE t USING fts5(a, b)");
    let names = values(
        &mut pager,
        "SELECT name FROM sqlite_schema WHERE name LIKE 't_%' ORDER BY name",
    );
    assert_eq!(
        names,
        ["t_config", "t_content", "t_data", "t_docsize", "t_idx"]
            .map(|name| Value::Text(name.to_owned()))
    );
    assert_eq!(
        run(&mut pager, "SELECT k, v FROM t_config").rows,
        [vec![Value::Text("version".to_owned()), Value::Integer(4)]]
    );
    // Hidden columns: the table's command column and rank.
    let columns = run(&mut pager, "PRAGMA table_xinfo(t)").rows;
    assert_eq!(columns.len(), 4);
    assert_eq!(columns[2][1], Value::Text("t".to_owned()));
    assert_eq!(columns[2][6], Value::Integer(1));
    assert_eq!(columns[3][1], Value::Text("rank".to_owned()));
    assert_eq!(columns[3][6], Value::Integer(1));
    assert_eq!(
        run(&mut pager, "PRAGMA table_info(t)").rows.len(),
        2,
        "hidden columns are omitted from table_info"
    );
    // The complete schema (including shadow table SQL) matches the oracle.
    assert_script(
        "schema",
        "CREATE VIRTUAL TABLE t USING fts5(a, b);
         SELECT name, sql FROM sqlite_schema ORDER BY name;
         SELECT * FROM t_config;
         PRAGMA table_xinfo(t);",
    );
}

#[test]
fn insert_update_delete_round_trip() {
    let mut pager = memory();
    run(&mut pager, "CREATE VIRTUAL TABLE t USING fts5(a, b)");
    run(
        &mut pager,
        "INSERT INTO t(rowid, a, b) VALUES(5, 'hello world', 'foo')",
    );
    run(&mut pager, "INSERT INTO t VALUES('goodbye', 'bar')");
    assert_eq!(
        values(&mut pager, "SELECT rowid FROM t ORDER BY rowid"),
        [Value::Integer(5), Value::Integer(6)]
    );
    run(&mut pager, "UPDATE t SET a = 'hello there' WHERE rowid = 6");
    assert_eq!(
        values(
            &mut pager,
            "SELECT rowid FROM t WHERE t MATCH 'hello' ORDER BY rowid"
        ),
        [Value::Integer(5), Value::Integer(6)]
    );
    run(&mut pager, "DELETE FROM t WHERE rowid = 5");
    assert_eq!(
        values(&mut pager, "SELECT rowid FROM t WHERE t MATCH 'hello'"),
        [Value::Integer(6)]
    );
    // The same sequence, compared against the reference engine.
    assert_script(
        "round_trip",
        "CREATE VIRTUAL TABLE t USING fts5(a, b);
         INSERT INTO t(rowid, a, b) VALUES(5, 'hello world', 'foo');
         INSERT INTO t VALUES('goodbye', 'bar');
         SELECT rowid, a, b FROM t ORDER BY rowid;
         UPDATE t SET a = 'hello there' WHERE rowid = 6;
         SELECT rowid FROM t WHERE t MATCH 'hello' ORDER BY rowid;
         DELETE FROM t WHERE rowid = 5;
         SELECT rowid, a, b FROM t ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'hello' ORDER BY rowid;",
    );
}

#[test]
fn duplicate_documents() {
    assert_script(
        "duplicate_documents",
        "CREATE VIRTUAL TABLE t USING fts5(a, b);
         INSERT INTO t VALUES('same text', 'same too');
         INSERT INTO t VALUES('same text', 'same too');
         INSERT INTO t VALUES('same text', 'same too');
         SELECT rowid FROM t WHERE t MATCH 'same' ORDER BY rowid;
         SELECT rowid, highlight(t, 0, '[', ']') FROM t WHERE t MATCH 'same' ORDER BY rowid;
         DELETE FROM t WHERE rowid = 2;
         SELECT rowid FROM t WHERE t MATCH 'same' ORDER BY rowid;
         UPDATE t SET a = 'other' WHERE rowid = 1;
         SELECT rowid FROM t WHERE t MATCH 'same' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'other' ORDER BY rowid;
         INSERT INTO t(t) VALUES('integrity-check');",
    );
}

#[test]
fn match_language() {
    assert_script(
        "match_language",
        "CREATE VIRTUAL TABLE t USING fts5(a, b);
         INSERT INTO t VALUES('one two three', 'four five');
         INSERT INTO t VALUES('two three four', 'five six');
         INSERT INTO t VALUES('three four five', 'six seven');
         SELECT rowid FROM t WHERE t MATCH 'two' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH '\"two three\"' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'a:\"two three\"' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'two*' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH '\"two th\"*' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'one OR six' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'one AND two' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'two NOT six' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH '(two OR seven) AND three' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH '^one' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH '^two' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'NEAR(two four, 1)' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'b:five' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH '{a b}:five' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH '-b:five' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'one + two' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'a:(one OR three)' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'one two OR six seven' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'one or two' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'two NOT (six OR seven)' ORDER BY rowid;
         SELECT rowid FROM t WHERE a MATCH 'one' ORDER BY rowid;
         SELECT rowid FROM t WHERE b MATCH 'five' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'one' AND a = 'one two three' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'one' OR t MATCH 'seven' ORDER BY rowid;",
    );
    // Quoting and prefix option.
    assert_script(
        "match_prefix_option",
        "CREATE VIRTUAL TABLE t USING fts5(a, prefix='2 3');
         INSERT INTO t VALUES('hello world');
         INSERT INTO t VALUES('helping hand');
         INSERT INTO t VALUES('heroic');
         SELECT rowid FROM t WHERE t MATCH 'hel*' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'he*' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'h*' ORDER BY rowid;",
    );
}

#[test]
fn tokenizers_match_reference() {
    for tokenizer in [
        "unicode61",
        "unicode61 remove_diacritics 0",
        "unicode61 remove_diacritics 2",
        "ascii",
        "porter",
        "porter unicode61",
        "porter ascii",
    ] {
        assert_script(
            &format!("tokenizer_{}", tokenizer.replace(' ', "_")),
            &format!(
                "CREATE VIRTUAL TABLE t USING fts5(x, tokenize='{tokenizer}');
                 INSERT INTO t VALUES('Running runs runner easily cats ponies relational
                                       conditional hopefulness café naïve Straße İstanbul
                                       Hello_world foo-bar 123abc');
                 CREATE VIRTUAL TABLE v USING fts5vocab(t, 'row');
                 SELECT term FROM v ORDER BY term;",
            ),
        );
    }
    // Token offsets within columns, including an empty column.
    assert_script(
        "tokenizer_offsets",
        "CREATE VIRTUAL TABLE t USING fts5(a, b, tokenize='porter');
         INSERT INTO t VALUES('hello hello world', '');
         INSERT INTO t VALUES('', 'running runs');
         CREATE VIRTUAL TABLE vi USING fts5vocab(t, 'instance');
         SELECT * FROM vi ORDER BY term, doc, col, \"offset\";",
    );
}

#[test]
fn ranking_and_auxiliary_functions() {
    assert_script(
        "ranking",
        "CREATE VIRTUAL TABLE t USING fts5(a, b);
         INSERT INTO t VALUES('one two', 'alpha beta gamma delta');
         INSERT INTO t VALUES('xx one yy two zz', 'one');
         INSERT INTO t VALUES('two two two', 'delta');
         SELECT rowid, rank FROM t ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'one OR two' ORDER BY rank;
         SELECT rowid, round(bm25(t), 6) FROM t WHERE t MATCH 'one OR two' ORDER BY rowid;
         SELECT rowid, round(bm25(t, 2.0, 0.5), 6) FROM t WHERE t MATCH 'one OR two' ORDER BY rowid;
         SELECT rowid, round(bm25(t), 6) FROM t WHERE t MATCH '\"one two\"' ORDER BY rowid;
         SELECT rowid, round(bm25(t), 6) FROM t WHERE t MATCH 'a:one OR b:delta' ORDER BY rowid;
         SELECT rowid, bm25(t) FROM t ORDER BY rowid;
         SELECT rowid, highlight(t, 0, '[', ']') FROM t WHERE t MATCH 'one two' ORDER BY rowid;
         SELECT rowid, highlight(t, 1, '[', ']') FROM t WHERE t MATCH 'one two' ORDER BY rowid;
         SELECT rowid, highlight(t, -1, '[', ']') FROM t WHERE t MATCH 'one two' ORDER BY rowid;
         SELECT rowid, highlight(t, 9, '[', ']') FROM t WHERE t MATCH 'one two' ORDER BY rowid;
         SELECT rowid, highlight(t, 0, '[', ']') FROM t WHERE t MATCH 'one OR two' ORDER BY rowid;
         SELECT rowid, highlight(t, 0, '[', ']') FROM t WHERE t MATCH '\"two three\" OR \"three four\"' ORDER BY rowid;
         SELECT rowid, highlight(t, 0, '[', ']') FROM t ORDER BY rowid;
         SELECT rowid, snippet(t, 0, '[', ']', '...', 3) FROM t WHERE t MATCH 'one two' ORDER BY rowid;
         SELECT rowid, snippet(t, 0, '[', ']', '...', 5) FROM t WHERE t MATCH 'one two' ORDER BY rowid;
         SELECT rowid, snippet(t, -1, '[', ']', '...', 3) FROM t WHERE t MATCH 'one two' ORDER BY rowid;
         SELECT rowid, snippet(t, 0, '[', ']', '...', 1) FROM t WHERE t MATCH 'one' ORDER BY rowid;",
    );
}

#[test]
fn external_content_and_rebuild() {
    assert_script(
        "external_content",
        "CREATE TABLE e(id INTEGER PRIMARY KEY, x, y);
         INSERT INTO e VALUES(5, 'hello', 'world'), (8, 'goodbye', 'moon');
         CREATE VIRTUAL TABLE t USING fts5(x, y, content=e, content_rowid=id);
         SELECT rowid, x, y FROM t ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'hello' ORDER BY rowid;
         INSERT INTO t(t) VALUES('rebuild');
         SELECT rowid, x, y FROM t ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'hello' ORDER BY rowid;
         INSERT INTO e VALUES(9, 'hello again', 'sun');
         SELECT rowid, x, y FROM t ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'hello' ORDER BY rowid;
         INSERT INTO t(t) VALUES('rebuild');
         SELECT rowid FROM t WHERE t MATCH 'hello' ORDER BY rowid;
         UPDATE e SET x = 'changed' WHERE id = 5;
         SELECT rowid, x, y FROM t ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'changed' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'hello' ORDER BY rowid;",
    );
    assert_script(
        "external_content_writes",
        "CREATE TABLE e(id INTEGER PRIMARY KEY, x, y);
         INSERT INTO e VALUES(5, 'hello', 'world'), (8, 'goodbye', 'moon');
         CREATE VIRTUAL TABLE t USING fts5(x, y, content=e, content_rowid=id);
         INSERT INTO t(t) VALUES('rebuild');
         INSERT INTO t(x, y) VALUES('inserted text', 'more');
         SELECT rowid, x, y FROM t ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'inserted' ORDER BY rowid;
         SELECT rowid, x, y FROM t WHERE t MATCH 'hello' ORDER BY rowid;
         DELETE FROM t WHERE rowid = 5;
         SELECT rowid FROM t WHERE t MATCH 'hello' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'inserted' ORDER BY rowid;",
    );
}

#[test]
fn contentless_tables() {
    let mut pager = memory();
    run(
        &mut pager,
        "CREATE VIRTUAL TABLE t USING fts5(x, content='')",
    );
    run(&mut pager, "INSERT INTO t VALUES('hello world')");
    run(&mut pager, "INSERT INTO t VALUES('goodbye')");
    assert_eq!(
        values(&mut pager, "SELECT rowid FROM t WHERE t MATCH 'hello'"),
        [Value::Integer(1)]
    );
    // Contentless tables return NULL for content columns.
    assert_eq!(
        values(&mut pager, "SELECT x FROM t WHERE rowid = 1"),
        [Value::Null]
    );
    let error = executor::execute(&mut pager, "DELETE FROM t WHERE rowid = 1").unwrap_err();
    assert!(error.to_string().contains("contentless"), "{error}");
    // Without original column values the delete command removes no index
    // terms (the reference engine behaves the same way).
    run(&mut pager, "INSERT INTO t(t, rowid) VALUES('delete', 1)");
    assert_eq!(
        values(&mut pager, "SELECT rowid FROM t WHERE t MATCH 'hello'"),
        [Value::Integer(1)]
    );
    // Supplying the original values removes the terms.
    run(
        &mut pager,
        "INSERT INTO t(t, rowid, x) VALUES('delete', 1, 'hello world')",
    );
    assert_eq!(
        values(&mut pager, "SELECT rowid FROM t WHERE t MATCH 'hello'"),
        Vec::<Value>::new()
    );
    assert_eq!(
        values(&mut pager, "SELECT rowid FROM t ORDER BY rowid"),
        [Value::Integer(2)]
    );
    // Contentless tables with contentless_delete=1 support DELETE/UPDATE.
    assert_script(
        "contentless_delete",
        "CREATE VIRTUAL TABLE t USING fts5(x, content='', contentless_delete=1);
         INSERT INTO t VALUES('hello world');
         INSERT INTO t VALUES('goodbye moon');
         SELECT rowid, x FROM t ORDER BY rowid;
         DELETE FROM t WHERE rowid = 1;
         SELECT rowid FROM t WHERE t MATCH 'hello' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'goodbye' ORDER BY rowid;
         UPDATE t SET x = 'new' WHERE rowid = 2;
         SELECT rowid FROM t WHERE t MATCH 'goodbye' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'new' ORDER BY rowid;
         SELECT rowid, x FROM t ORDER BY rowid;",
    );
    // A contentless table cannot be rebuilt.
    let mut pager = memory();
    run(
        &mut pager,
        "CREATE VIRTUAL TABLE t USING fts5(x, content='')",
    );
    let error = executor::execute(&mut pager, "INSERT INTO t(t) VALUES('rebuild')").unwrap_err();
    assert!(error.to_string().contains("contentless"), "{error}");
}

#[test]
fn vocabulary_modes() {
    assert_script(
        "vocab",
        "CREATE VIRTUAL TABLE t USING fts5(a, b);
         INSERT INTO t VALUES('hello world', 'hello');
         INSERT INTO t VALUES('hello', 'world peace');
         CREATE VIRTUAL TABLE vr USING fts5vocab(t, 'row');
         CREATE VIRTUAL TABLE vc USING fts5vocab(t, 'col');
         CREATE VIRTUAL TABLE vi USING fts5vocab(t, 'instance');
         SELECT * FROM vr ORDER BY term, doc, cnt;
         SELECT * FROM vc ORDER BY term, col, doc, cnt;
         SELECT * FROM vi ORDER BY term, doc, col, \"offset\";
         INSERT INTO t VALUES('hello again', 'peace');
         SELECT * FROM vr ORDER BY term, doc, cnt;
         DELETE FROM t WHERE rowid = 1;
         SELECT * FROM vr ORDER BY term, doc, cnt;
         SELECT * FROM vc ORDER BY term, col, doc, cnt;
         SELECT * FROM vi ORDER BY term, doc, col, \"offset\";",
    );
}

#[test]
fn commands() {
    let mut pager = memory();
    run(&mut pager, "CREATE VIRTUAL TABLE t USING fts5(a)");
    run(&mut pager, "INSERT INTO t VALUES('hello')");
    run(&mut pager, "INSERT INTO t(t) VALUES('integrity-check')");
    run(&mut pager, "INSERT INTO t(t) VALUES('optimize')");
    run(&mut pager, "INSERT INTO t(t, rank) VALUES('merge', 4)");
    run(&mut pager, "INSERT INTO t(t) VALUES('rebuild')");
    assert_eq!(
        values(&mut pager, "SELECT rowid FROM t WHERE t MATCH 'hello'"),
        [Value::Integer(1)]
    );
    let error = executor::execute(&mut pager, "INSERT INTO t(t) VALUES('nonsense')").unwrap_err();
    assert!(error.to_string().contains("SQL logic error"), "{error}");
    let error = executor::execute(&mut pager, "INSERT INTO t(t) VALUES('merge=0')").unwrap_err();
    assert!(error.to_string().contains("SQL logic error"), "{error}");
    assert_script(
        "commands_script",
        "CREATE VIRTUAL TABLE t USING fts5(a);
         INSERT INTO t VALUES('hello world');
         INSERT INTO t VALUES('hello again');
         INSERT INTO t(t) VALUES('integrity-check');
         INSERT INTO t(t) VALUES('optimize');
         INSERT INTO t(t, rank) VALUES('merge', 4);
         INSERT INTO t(t) VALUES('rebuild');
         SELECT rowid, a FROM t WHERE t MATCH 'hello' ORDER BY rowid;",
    );
}

#[test]
fn shadow_integrity_checked_by_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = temp_dir("shadow_integrity");
    let db = dir.join("ours.db");
    let created = our_script(
        &db,
        "CREATE VIRTUAL TABLE t USING fts5(a, b);
         CREATE VIRTUAL TABLE p USING fts5(x, prefix='2 3');
         INSERT INTO t VALUES('hello world', 'one two');
         INSERT INTO t VALUES('goodbye moon', 'three four');
         CREATE VIRTUAL TABLE v USING fts5vocab(t, 'row');
         INSERT INTO p VALUES('helping hand');
         INSERT INTO p VALUES('heroic');",
    );
    assert_eq!(created, "");
    // The reference implementation reads our index, matches and accepts the
    // shadow-table integrity check.
    let checked = oracle_script(
        &db,
        "INSERT INTO t(t) VALUES('integrity-check');
         INSERT INTO p(p) VALUES('integrity-check');
         SELECT rowid FROM t WHERE t MATCH 'hello' ORDER BY rowid;
         SELECT rowid FROM p WHERE p MATCH 'hel*' ORDER BY rowid;
         SELECT * FROM v ORDER BY term;
         PRAGMA integrity_check;",
    );
    assert_eq!(
        checked.trim_end(),
        "1\n1\nfour|1|1\ngoodbye|1|1\nhello|1|1\nmoon|1|1\none|1|1\nthree|1|1\ntwo|1|1\nworld|1|1\nok"
    );
    // Reverse direction: a database created by the reference implementation
    // is readable by this engine.
    let oracle_db = dir.join("oracle.db");
    oracle_script(
        &oracle_db,
        "CREATE VIRTUAL TABLE t USING fts5(a, b);
         INSERT INTO t VALUES('hello world', 'foo bar');
         INSERT INTO t VALUES('second hello', 'baz');",
    );
    let ours = our_script(
        &oracle_db,
        "SELECT rowid, a FROM t WHERE t MATCH 'hello' ORDER BY rowid;
         SELECT highlight(t, 0, '[', ']') FROM t WHERE t MATCH 'hello' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'hello OR baz' ORDER BY rank;",
    );
    let reference = oracle_script(
        &oracle_db,
        "SELECT rowid, a FROM t WHERE t MATCH 'hello' ORDER BY rowid;
         SELECT highlight(t, 0, '[', ']') FROM t WHERE t MATCH 'hello' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'hello OR baz' ORDER BY rank;",
    );
    assert_eq!(ours.trim_end(), reference.trim_end());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn conflict_actions() {
    assert_script(
        "conflicts",
        "CREATE VIRTUAL TABLE t USING fts5(a);
         INSERT INTO t VALUES('one');
         INSERT OR IGNORE INTO t(rowid, a) VALUES(1, 'two');
         SELECT rowid, a FROM t ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'one' ORDER BY rowid;
         INSERT OR REPLACE INTO t(rowid, a) VALUES(1, 'three');
         SELECT rowid, a FROM t ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'one' ORDER BY rowid;
         SELECT rowid FROM t WHERE t MATCH 'three' ORDER BY rowid;",
    );
}

#[test]
fn integrity_check_detects_corruption() {
    let mut pager = memory();
    run(&mut pager, "CREATE VIRTUAL TABLE t USING fts5(a)");
    run(&mut pager, "INSERT INTO t VALUES('hello world')");
    run(&mut pager, "INSERT INTO t(t) VALUES('integrity-check')");
    // Content that no longer tokenizes to the indexed terms.
    run(&mut pager, "UPDATE t_content SET c0 = 'changed'");
    let error =
        executor::execute(&mut pager, "INSERT INTO t(t) VALUES('integrity-check')").unwrap_err();
    assert!(error.to_string().contains("malformed"), "{error}");
    run(&mut pager, "UPDATE t_content SET c0 = 'hello world'");
    // Missing standard segment structure record.
    run(&mut pager, "DELETE FROM t_data WHERE id = 10");
    let error =
        executor::execute(&mut pager, "INSERT INTO t(t) VALUES('integrity-check')").unwrap_err();
    assert!(error.to_string().contains("malformed"), "{error}");
}

#[test]
fn error_cases() {
    let mut pager = memory();
    let error = executor::execute(
        &mut pager,
        "CREATE VIRTUAL TABLE t USING fts5(a, tokenize='bogus')",
    )
    .unwrap_err();
    assert!(error.to_string().contains("no such tokenizer"), "{error}");
    let error = executor::execute(
        &mut pager,
        "CREATE VIRTUAL TABLE t USING fts5(a, prefix='0')",
    )
    .unwrap_err();
    assert!(error.to_string().contains("prefix"), "{error}");
    let error =
        executor::execute(&mut pager, "CREATE VIRTUAL TABLE t USING fts5(a, bogus=1)").unwrap_err();
    assert!(error.to_string().contains("unrecognized option"), "{error}");
    run(&mut pager, "CREATE VIRTUAL TABLE t USING fts5(a, b)");
    let error = executor::execute(&mut pager, "INSERT INTO t VALUES('only one')").unwrap_err();
    assert!(error.to_string().contains("columns"), "{error}");
    run(&mut pager, "INSERT INTO t VALUES('hello', 'world')");
    let error = executor::execute(
        &mut pager,
        "SELECT rowid FROM t WHERE t MATCH 'missing:hello'",
    )
    .unwrap_err();
    assert!(error.to_string().contains("no such column"), "{error}");
    let error =
        executor::execute(&mut pager, "SELECT rowid FROM t WHERE t MATCH 'a:'").unwrap_err();
    assert!(error.to_string().contains("syntax error"), "{error}");
    let error = executor::execute(&mut pager, "SELECT rowid FROM t WHERE t MATCH ''").unwrap_err();
    assert!(error.to_string().contains("syntax error"), "{error}");
    let error = executor::execute(
        &mut pager,
        "CREATE VIRTUAL TABLE v USING fts5vocab(t, 'bogus')",
    )
    .unwrap_err();
    assert!(error.to_string().contains("unknown table type"), "{error}");
    let error = executor::execute(
        &mut pager,
        "CREATE VIRTUAL TABLE v USING fts5vocab(t, 'row', 'extra')",
    )
    .unwrap_err();
    assert!(error.to_string().contains("wrong number"), "{error}");
    let error = executor::execute(
        &mut pager,
        "CREATE VIRTUAL TABLE v USING fts5vocab(missing, 'row')",
    )
    .unwrap_err();
    assert!(error.to_string().contains("no such fts5 table"), "{error}");
}
