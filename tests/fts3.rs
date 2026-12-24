//! FTS3/FTS4 tests, with oracle-backed differential checks.

use std::{
    fmt::Write as _,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{
    exec::executor::{self, QueryResult},
    storage::{pager::Pager, record::Value},
};

const SQLITE3: &str = "no rust/sqlite3";

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn oracle_available() -> bool {
    root().join(SQLITE3).exists()
}

fn temp_db(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rusty-fts3-{}-{tag}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir.join("test.db")
}

fn cleanup(path: &Path) {
    if let Some(parent) = path.parent() {
        let _ = fs::remove_dir_all(parent);
    }
}

fn run(pager: &mut Pager, sql: &str) -> QueryResult {
    executor::execute(pager, sql).unwrap_or_else(|error| panic!("{sql}: {error}"))
}

fn run_all(pager: &mut Pager, script: &str) {
    for statement in script.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        run(pager, statement);
    }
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

fn ours(setup: &str, query: &str) -> String {
    let mut pager = Pager::open_memory().expect("open memory");
    run_all(&mut pager, setup);
    render(&run(&mut pager, query).rows).trim_end().to_owned()
}

fn oracle(db: &Path, sql: &str) -> String {
    let output = Command::new(root().join(SQLITE3))
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run sqlite3");
    assert!(
        output.status.success(),
        "sqlite3 failed for {sql:?}:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("sqlite3 output is not UTF-8")
        .trim_end()
        .to_owned()
}

fn check(setup: &str, query: &str) {
    if !oracle_available() {
        eprintln!("skipping oracle comparison: {SQLITE3} not found");
        return;
    }
    let expected = oracle(Path::new(":memory:"), &format!("{setup}; {query};"));
    let actual = ours(setup, query);
    assert_eq!(actual, expected, "query differs from oracle: {query}");
}

const BASIC_SETUP: &str = "CREATE VIRTUAL TABLE t USING fts4(a, b);
    INSERT INTO t VALUES('hello world', 'foo bar');
    INSERT INTO t VALUES('alpha beta', 'hello gamma');
    INSERT INTO t VALUES('delta', 'epsilon zeta')";

#[test]
fn create_insert_select_and_match() {
    check(BASIC_SETUP, "SELECT rowid, a, b FROM t");
    check(BASIC_SETUP, "SELECT rowid FROM t WHERE t MATCH 'hello'");
    check(
        BASIC_SETUP,
        "SELECT rowid FROM t WHERE t MATCH 'hello world'",
    );
    check(
        BASIC_SETUP,
        "SELECT rowid FROM t WHERE t MATCH '\"hello world\"'",
    );
    check(
        BASIC_SETUP,
        "SELECT rowid FROM t WHERE t MATCH 'hello OR alpha'",
    );
    check(
        BASIC_SETUP,
        "SELECT rowid FROM t WHERE t MATCH 'hello -alpha'",
    );
    assert_eq!(
        ours(
            BASIC_SETUP,
            "SELECT rowid FROM t WHERE t MATCH 'hello NOT alpha'"
        ),
        "1"
    );
    assert_eq!(
        ours(
            BASIC_SETUP,
            "SELECT rowid FROM t WHERE t MATCH 'hello AND world'"
        ),
        "1"
    );
    check(BASIC_SETUP, "SELECT rowid FROM t WHERE t MATCH 'hell*'");
    check(BASIC_SETUP, "SELECT rowid FROM t WHERE t MATCH 'a:hello'");
    check(BASIC_SETUP, "SELECT rowid FROM t WHERE t MATCH 'b:hello'");
    check(
        BASIC_SETUP,
        "SELECT rowid FROM t WHERE t MATCH 'hello NEAR/1 gamma'",
    );
    check(BASIC_SETUP, "SELECT rowid FROM t WHERE a MATCH 'hello'");
    check(BASIC_SETUP, "SELECT rowid FROM t WHERE b MATCH 'hello'");
}

#[test]
fn fts3_basic() {
    let setup = "CREATE VIRTUAL TABLE t USING fts3(a, b);
        INSERT INTO t VALUES('hello world', 'foo bar');
        INSERT INTO t VALUES('alpha beta', 'hello gamma')";
    check(setup, "SELECT rowid, a, b FROM t");
    check(setup, "SELECT rowid FROM t WHERE t MATCH 'hello'");
    check(setup, "SELECT rowid FROM t WHERE t MATCH 'foo'");
    check(setup, "SELECT rowid FROM t WHERE t MATCH 'a:hello'");
}

#[test]
fn update_delete_and_docid() {
    let setup = "CREATE VIRTUAL TABLE t USING fts4(a);
        INSERT INTO t(docid, a) VALUES(5, 'hello world');
        INSERT INTO t(a) VALUES('second row');
        UPDATE t SET a='replaced text' WHERE docid=5;
        DELETE FROM t WHERE rowid=6;
        INSERT INTO t(rowid, a) VALUES(9, 'last')";
    check(setup, "SELECT rowid, docid, a FROM t");
    check(setup, "SELECT rowid FROM t WHERE t MATCH 'replaced'");
    check(setup, "SELECT rowid FROM t WHERE t MATCH 'hello'");
    check(setup, "SELECT rowid FROM t WHERE t MATCH 'last'");
}

#[test]
fn tokenizers() {
    let simple = "CREATE VIRTUAL TABLE t USING fts4(a, tokenize=simple);
        INSERT INTO t VALUES('Hello, world!')";
    check(simple, "SELECT rowid FROM t WHERE t MATCH 'hello'");

    let porter = "CREATE VIRTUAL TABLE t USING fts4(a, tokenize=porter);
        INSERT INTO t VALUES('running runner runs happily')";
    check(porter, "SELECT rowid FROM t WHERE t MATCH 'run'");
    check(porter, "SELECT rowid FROM t WHERE t MATCH 'runner'");
    check(porter, "SELECT rowid FROM t WHERE t MATCH 'happily'");
    check(porter, "SELECT rowid FROM t WHERE t MATCH 'happi'");

    let unicode = "CREATE VIRTUAL TABLE t USING fts4(a, tokenize=unicode61);
        INSERT INTO t VALUES('Café naïve résumé')";
    check(unicode, "SELECT rowid FROM t WHERE t MATCH 'cafe'");
    check(unicode, "SELECT rowid FROM t WHERE t MATCH 'NAIVE'");
    check(unicode, "SELECT rowid FROM t WHERE t MATCH 'resume'");

    let no_diacritics =
        "CREATE VIRTUAL TABLE t USING fts4(a, tokenize=unicode61 \"remove_diacritics=0\");
        INSERT INTO t VALUES('Café naïve')";
    check(no_diacritics, "SELECT rowid FROM t WHERE t MATCH 'cafe'");
    check(no_diacritics, "SELECT rowid FROM t WHERE t MATCH 'café'");
}

#[test]
fn auxiliary_functions() {
    let setup = "CREATE VIRTUAL TABLE t USING fts4(a, b);
        INSERT INTO t VALUES('hello world hello', 'world');
        INSERT INTO t VALUES('alpha hello', 'beta hello')";
    check(
        setup,
        "SELECT rowid, offsets(t) FROM t WHERE t MATCH 'hello'",
    );
    check(
        setup,
        "SELECT rowid, snippet(t, '<', '>', '...', -1, 5) FROM t WHERE t MATCH 'hello'",
    );
    check(
        setup,
        "SELECT rowid, snippet(t, '<', '>', '...', -1, 2) FROM t WHERE t MATCH 'hello world'",
    );
    check(
        setup,
        "SELECT rowid, snippet(t, '<', '>', '...', -1, 5) FROM t WHERE t MATCH '\"hello world\"'",
    );
    check(
        setup,
        "SELECT rowid, hex(matchinfo(t, 'pcx')) FROM t WHERE t MATCH 'hello'",
    );
    check(
        setup,
        "SELECT rowid, hex(matchinfo(t, 'pcx')) FROM t WHERE t MATCH 'hello world'",
    );
    check(
        setup,
        "SELECT rowid, hex(matchinfo(t, 'pcnaxl')) FROM t WHERE t MATCH 'hello'",
    );
    check(
        setup,
        "SELECT rowid, hex(matchinfo(t)) FROM t WHERE t MATCH 'hello OR alpha'",
    );
}

#[test]
fn external_content_and_contentless() {
    let external = "CREATE TABLE ext(id INTEGER PRIMARY KEY, a, b);
        INSERT INTO ext VALUES(1, 'hello world', 'foo');
        INSERT INTO ext VALUES(2, 'second row', 'bar');
        CREATE VIRTUAL TABLE t USING fts4(a, b, content='ext');
        INSERT INTO t(docid, a, b) VALUES(1, 'hello world', 'foo');
        INSERT INTO t(docid, a, b) VALUES(2, 'second row', 'bar')";
    check(external, "SELECT rowid, a, b FROM t");
    check(external, "SELECT rowid, a, b FROM t WHERE t MATCH 'hello'");
    check(external, "SELECT rowid FROM t WHERE t MATCH 'second'");

    let contentless = "CREATE VIRTUAL TABLE t USING fts4(a, content='');
        INSERT INTO t(docid, a) VALUES(1, 'hello world');
        INSERT INTO t(docid, a) VALUES(2, 'alpha beta')";
    check(contentless, "SELECT rowid FROM t WHERE t MATCH 'hello'");
    check(contentless, "SELECT rowid FROM t WHERE t MATCH 'alpha'");
}

#[test]
fn special_commands() {
    let mut pager = Pager::open_memory().unwrap();
    run_all(
        &mut pager,
        "CREATE VIRTUAL TABLE t USING fts4(a);
         INSERT INTO t VALUES('hello world');
         INSERT INTO t VALUES('alpha beta');",
    );
    run(&mut pager, "INSERT INTO t(t) VALUES('optimize')");
    run(&mut pager, "INSERT INTO t(t) VALUES('integrity-check')");
    run(&mut pager, "INSERT INTO t(t) VALUES('merge=1,1')");
    assert_eq!(
        render(&run(&mut pager, "SELECT rowid FROM t WHERE t MATCH 'hello'").rows),
        "1"
    );
}

#[test]
fn oracle_reads_shadows_and_integrity_checks() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let db = temp_db("shadow");
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        run_all(
            &mut pager,
            "CREATE VIRTUAL TABLE t USING fts4(a, b);
             INSERT INTO t VALUES('hello world', 'foo bar');
             INSERT INTO t VALUES('alpha beta', 'hello gamma');",
        );
    }
    let integrity = oracle(&db, "PRAGMA integrity_check;");
    assert_eq!(integrity, "ok");
    let rows = oracle(&db, "SELECT rowid, a, b FROM t;");
    assert_eq!(rows, "1|hello world|foo bar\n2|alpha beta|hello gamma");
    let matches = oracle(&db, "SELECT rowid FROM t WHERE t MATCH 'hello';");
    assert_eq!(matches, "1\n2");
    let checked = oracle(
        &db,
        "INSERT INTO t(t) VALUES('integrity-check'); SELECT 'checked';",
    );
    assert_eq!(checked, "checked");
    let optimized = oracle(
        &db,
        "INSERT INTO t(t) VALUES('optimize'); SELECT 'optimized';",
    );
    assert_eq!(optimized, "optimized");
    // Our engine can read the shadow tables after the oracle rewrote them.
    {
        let mut pager = Pager::open(&db).unwrap();
        assert_eq!(
            render(&run(&mut pager, "SELECT rowid FROM t WHERE t MATCH 'hello'").rows),
            "1\n2"
        );
    }
    cleanup(&db);
}

#[test]
fn ours_reads_oracle_database() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let db = temp_db("oracle-written");
    let output = Command::new(root().join(SQLITE3))
        .arg(&db)
        .arg(
            "CREATE VIRTUAL TABLE t USING fts4(a, b);
             INSERT INTO t VALUES('hello world', 'foo bar');
             INSERT INTO t VALUES('alpha beta', 'hello gamma');",
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut pager = Pager::open(&db).unwrap();
    assert_eq!(
        render(&run(&mut pager, "SELECT rowid, a, b FROM t").rows),
        "1|hello world|foo bar\n2|alpha beta|hello gamma"
    );
    assert_eq!(
        render(&run(&mut pager, "SELECT rowid FROM t WHERE t MATCH 'hello'").rows),
        "1\n2"
    );
    cleanup(&db);
}

#[test]
fn offsets_ordering_and_phrases() {
    let setup = "CREATE VIRTUAL TABLE t USING fts4(a, b);
        INSERT INTO t VALUES('hello world', 'hello world hello');
        INSERT INTO t VALUES('hello hello', 'world')";
    check(
        setup,
        "SELECT rowid, offsets(t) FROM t WHERE t MATCH 'hello world'",
    );
    check(
        setup,
        "SELECT rowid, offsets(t) FROM t WHERE t MATCH '\"hello world\"'",
    );
    check(
        setup,
        "SELECT rowid, offsets(t) FROM t WHERE t MATCH 'hel*'",
    );
    check(
        setup,
        "SELECT rowid, offsets(t) FROM t WHERE t MATCH 'b:hello'",
    );
}

#[test]
fn snippet_defaults_and_columns() {
    let setup = "CREATE VIRTUAL TABLE t USING fts4(a, b);
        INSERT INTO t VALUES('zero one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen', 'hello');
        INSERT INTO t VALUES('no hit here', 'zero one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen')";
    check(
        setup,
        "SELECT rowid, snippet(t) FROM t WHERE t MATCH 'five OR hello'",
    );
    check(
        setup,
        "SELECT rowid, snippet(t, '[', ']', '...', 0, 3) FROM t WHERE t MATCH 'hello'",
    );
    check(
        setup,
        "SELECT rowid, snippet(t, '[', ']', '...', 1, 3) FROM t WHERE t MATCH 'hello OR five'",
    );
    check(
        setup,
        "SELECT rowid, snippet(t, '[', ']') FROM t WHERE t MATCH 'five'",
    );
    check(
        setup,
        "SELECT rowid, snippet(t, '[', ']', '...', 0, 15) FROM t WHERE t MATCH 'five'",
    );
}

#[test]
fn rowid_docid_updates_and_deletes() {
    let setup = "CREATE VIRTUAL TABLE t USING fts4(a);
        INSERT INTO t(rowid, a) VALUES(4, 'alpha beta');
        INSERT INTO t(docid, a) VALUES(8, 'gamma delta');
        UPDATE t SET docid=12 WHERE docid=4;
        DELETE FROM t WHERE docid=8;
        INSERT INTO t(a) VALUES('epsilon')";
    check(setup, "SELECT rowid, docid, a FROM t");
    check(setup, "SELECT rowid FROM t WHERE t MATCH 'alpha'");
    check(setup, "SELECT rowid FROM t WHERE t MATCH 'gamma'");
    check(setup, "SELECT rowid FROM t WHERE t MATCH 'epsilon'");
}

#[test]
fn options_languageid_prefix_notindexed() {
    let setup =
        "CREATE VIRTUAL TABLE t USING fts4(a, b, prefix='2,3', notindexed=b, languageid='lid');
        INSERT INTO t(docid, a, b, lid) VALUES(1, 'hello world', 'alpha beta', 7);
        INSERT INTO t(docid, a, b) VALUES(2, 'second row', 'hello again');";
    check(setup, "SELECT rowid, a, b, lid FROM t");
    check(setup, "SELECT rowid FROM t WHERE t MATCH 'hello'");
    check(setup, "SELECT rowid FROM t WHERE t MATCH 'alpha'");
    check(setup, "SELECT rowid FROM t WHERE t MATCH 'he*'");
    check(setup, "SELECT rowid FROM t WHERE t MATCH 'b:hello'");
    check(
        setup,
        "SELECT rowid, snippet(t, '[', ']', '...', -1, 5) FROM t WHERE t MATCH 'hello'",
    );
}

#[test]
fn special_commands_rebuild_and_integrity() {
    let mut pager = Pager::open_memory().unwrap();
    run_all(
        &mut pager,
        "CREATE VIRTUAL TABLE t USING fts4(a);
         INSERT INTO t VALUES('hello world');
         INSERT INTO t VALUES('alpha beta');",
    );
    run(&mut pager, "INSERT INTO t(t) VALUES('rebuild')");
    run(&mut pager, "INSERT INTO t(t) VALUES('integrity-check')");
    assert_eq!(
        render(&run(&mut pager, "SELECT rowid FROM t WHERE t MATCH 'hello'").rows),
        "1"
    );
    run(&mut pager, "UPDATE t SET a='changed text' WHERE rowid=1");
    run(&mut pager, "INSERT INTO t(t) VALUES('integrity-check')");
    assert_eq!(
        render(&run(&mut pager, "SELECT rowid FROM t WHERE t MATCH 'changed'").rows),
        "1"
    );
    assert_eq!(
        render(&run(&mut pager, "SELECT rowid FROM t WHERE t MATCH 'hello'").rows),
        ""
    );
}

#[test]
fn oracle_integrity_across_modes() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let cases: Vec<(&str, &str, &str)> = vec![
        (
            "fts3",
            "CREATE VIRTUAL TABLE t USING fts3(a, b);
             INSERT INTO t VALUES('hello world', 'foo bar');
             INSERT INTO t VALUES('alpha beta', 'hello gamma');",
            "SELECT rowid, a, b FROM t;",
        ),
        (
            "prefix-notindexed",
            "CREATE VIRTUAL TABLE t USING fts4(a, b, prefix='2,3', notindexed=b);
             INSERT INTO t VALUES('hello world', 'alpha beta');
             INSERT INTO t VALUES('second row', 'hello again');",
            "SELECT rowid, a, b FROM t;",
        ),
        (
            "languageid",
            "CREATE VIRTUAL TABLE t USING fts4(a, languageid='lid');
             INSERT INTO t(a, lid) VALUES('hello world', 5);
             INSERT INTO t(a) VALUES('second row');",
            "SELECT rowid, a, lid FROM t;",
        ),
        (
            "external",
            "CREATE TABLE ext(id INTEGER PRIMARY KEY, a, b);
             INSERT INTO ext VALUES(1, 'hello world', 'foo');
             INSERT INTO ext VALUES(2, 'second row', 'bar');
             CREATE VIRTUAL TABLE t USING fts4(a, b, content='ext');
             INSERT INTO t(docid, a, b) VALUES(1, 'hello world', 'foo');
             INSERT INTO t(docid, a, b) VALUES(2, 'second row', 'bar');",
            "SELECT rowid, a, b FROM t;",
        ),
        (
            "contentless",
            "CREATE VIRTUAL TABLE t USING fts4(a, content='');
             INSERT INTO t(docid, a) VALUES(1, 'hello world');
             INSERT INTO t(docid, a) VALUES(2, 'alpha beta');",
            "SELECT rowid FROM t WHERE t MATCH 'hello';",
        ),
    ];
    for (tag, setup, query) in cases {
        let db = temp_db(tag);
        {
            let mut pager = Pager::open_or_create(&db).unwrap();
            run_all(&mut pager, setup);
        }
        assert_eq!(
            oracle(&db, "PRAGMA integrity_check;"),
            "ok",
            "integrity_check failed for {tag}"
        );
        let expected = oracle(&db, query);
        {
            let mut pager = Pager::open(&db).unwrap();
            assert_eq!(render(&run(&mut pager, query).rows), expected, "{tag}");
        }
        let checked = oracle(
            &db,
            "INSERT INTO t(t) VALUES('integrity-check'); SELECT 'checked';",
        );
        assert_eq!(
            checked, "checked",
            "oracle integrity-check failed for {tag}"
        );
        cleanup(&db);
    }
}

#[test]
fn query_syntax_edges() {
    let setup = "CREATE VIRTUAL TABLE t USING fts4(a, b);
        INSERT INTO t VALUES('hello world', 'foo bar');
        INSERT INTO t VALUES('alpha beta', 'hello gamma');
        INSERT INTO t VALUES('delta epsilon', 'zeta eta')";
    assert_eq!(
        ours(setup, "SELECT rowid FROM t WHERE t MATCH '{a b}:hello'"),
        "1\n2"
    );
    assert_eq!(
        ours(
            setup,
            "SELECT rowid FROM t WHERE t MATCH 'a:\"hello world\"'"
        ),
        "1"
    );
    check(
        setup,
        "SELECT rowid FROM t WHERE t MATCH '(hello OR alpha) world'",
    );
    check(
        setup,
        "SELECT rowid FROM t WHERE t MATCH 'a:(hello OR alpha)'",
    );
    check(
        setup,
        "SELECT rowid FROM t WHERE t MATCH 'hello NEAR gamma'",
    );
    check(
        setup,
        "SELECT rowid FROM t WHERE t MATCH 'hello NEAR/1 gamma'",
    );
    check(
        setup,
        "SELECT rowid FROM t WHERE t MATCH 'hello NEAR/0 gamma'",
    );
    check(
        setup,
        "SELECT rowid FROM t WHERE t MATCH 'a:hello OR b:gamma'",
    );
    check(setup, "SELECT rowid FROM t WHERE t MATCH 'hell* OR gam*'");
    check(setup, "SELECT rowid FROM t WHERE t MATCH 'a:hel*'");
    check(setup, "SELECT rowid FROM t WHERE t MATCH 'hello -world'");
    check(setup, "SELECT rowid FROM t WHERE t MATCH 'zzz'");
    assert_eq!(
        ours(setup, "SELECT rowid FROM t WHERE t MATCH 'hello AND beta'"),
        "2"
    );
    assert_eq!(
        ours(setup, "SELECT rowid FROM t WHERE t MATCH 'hello NOT world'"),
        "2"
    );
    assert_eq!(
        ours(
            setup,
            "SELECT rowid FROM t WHERE t MATCH 'hello OR beta NOT gamma'"
        ),
        "1"
    );
}

#[test]
fn auxiliary_edge_cases() {
    let setup = "CREATE VIRTUAL TABLE t USING fts4(a, b);
        INSERT INTO t VALUES('hello world', 'foo bar');
        INSERT INTO t VALUES('alpha beta', 'hello gamma')";
    check(
        setup,
        "SELECT rowid, offsets(t) FROM t WHERE t MATCH 'a:hello'",
    );
    check(
        setup,
        "SELECT rowid, offsets(t) FROM t WHERE t MATCH 'hello NEAR world'",
    );
    check(
        setup,
        "SELECT rowid, hex(matchinfo(t, 'pcx')) FROM t WHERE t MATCH 'a:hello'",
    );
    check(
        setup,
        "SELECT rowid, snippet(t, '[', ']', '...', -1, 5) FROM t WHERE t MATCH 'hello OR foo'",
    );
    check(
        setup,
        "SELECT rowid, snippet(t, '[', ']', '...', 0, 5) FROM t WHERE t MATCH 'hello'",
    );
    check(
        setup,
        "SELECT rowid, snippet(t, '[', ']', '...', 1, 5) FROM t WHERE t MATCH 'hello'",
    );
    check(
        setup,
        "SELECT rowid, quote(snippet(t, '[', ']', '...', 0, 5)) FROM t WHERE t MATCH 'foo'",
    );
    assert_eq!(
        ours(
            setup,
            "SELECT quote(offsets(t)), quote(snippet(t)) FROM t WHERE t MATCH 'zzz'"
        ),
        ""
    );
    assert_eq!(
        ours(
            setup,
            "SELECT quote(matchinfo(t)) FROM t WHERE t MATCH 'zzz'"
        ),
        ""
    );
    check(
        setup,
        "SELECT rowid, quote(matchinfo(t)) FROM t WHERE t MATCH 'hello' ORDER BY rowid",
    );
}

#[test]
fn tokenizer_more_unicode_and_porter() {
    let simple = "CREATE VIRTUAL TABLE t USING fts4(a, tokenize=simple);
        INSERT INTO t VALUES('Ünïcödé 東京 123');";
    check(simple, "SELECT rowid FROM t WHERE t MATCH 'Ünïcödé'");
    check(simple, "SELECT rowid FROM t WHERE t MATCH '東京'");
    let porter = "CREATE VIRTUAL TABLE t USING fts4(a, tokenize=porter);
        INSERT INTO t VALUES('caresses ponies ties caress cats feed agreed disabled matting mating meeting milling messing meetings');
        INSERT INTO t VALUES('troubled troubling singed singing plaster happiness relational conditional hopping hopped');";
    for term in [
        "caress", "poni", "ti", "cat", "feed", "agre", "disabl", "mat", "mate", "meet", "mill",
        "mess", "troubl", "sing", "plaster", "happi", "relat", "condit", "hop",
    ] {
        check(
            porter,
            &format!("SELECT rowid FROM t WHERE t MATCH '{term}'"),
        );
    }
}

#[test]
fn ours_reads_oracle_optimized_multilevel_database() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let db = temp_db("oracle-optimized");
    let mut script = String::from("CREATE VIRTUAL TABLE t USING fts4(x);\n");
    for i in 0..1000 {
        let _ = writeln!(script, "INSERT INTO t(x) VALUES('word{i} common');");
    }
    script.push_str("INSERT INTO t(t) VALUES('optimize');\n");
    let mut child = Command::new(root().join(SQLITE3))
        .arg(&db)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
    let expected = oracle(
        &db,
        "SELECT group_concat(rowid, ',') FROM (SELECT rowid FROM t WHERE t MATCH 'word500' ORDER BY rowid);",
    );
    let mut pager = Pager::open(&db).unwrap();
    assert_eq!(
        render(&run(&mut pager, "SELECT rowid FROM t WHERE t MATCH 'word500'").rows),
        expected
    );
    assert_eq!(
        render(&run(&mut pager, "SELECT count(*) FROM t").rows),
        "1000"
    );
    cleanup(&db);
}

#[test]
fn our_shadow_tables_are_readable() {
    let mut pager = Pager::open_memory().unwrap();
    run_all(
        &mut pager,
        "CREATE VIRTUAL TABLE t USING fts4(a, b);
         INSERT INTO t VALUES('hello world', 'foo bar');",
    );
    assert_eq!(
        render(&run(&mut pager, "SELECT docid, c0a, c1b FROM t_content").rows),
        "1|hello world|foo bar"
    );
    assert_eq!(
        render(&run(&mut pager, "SELECT docid, hex(size) FROM t_docsize").rows),
        "1|0202"
    );
    assert_eq!(
        render(&run(&mut pager, "SELECT id, hex(value) FROM t_stat").rows),
        "0|01020212"
    );
    assert_ne!(
        run(&mut pager, "SELECT level, idx FROM t_segdir").rows,
        Vec::<Vec<Value>>::new()
    );
}

#[test]
fn languageid_match_and_filters() {
    let setup = "CREATE VIRTUAL TABLE t USING fts4(a, languageid='lid');
        INSERT INTO t(docid, a, lid) VALUES(1, 'hello world', 7);
        INSERT INTO t(docid, a, lid) VALUES(2, 'hello again', 0);
        INSERT INTO t(docid, a) VALUES(3, 'second row');";
    check(setup, "SELECT rowid, a, lid FROM t");
    check(setup, "SELECT rowid FROM t WHERE t MATCH 'hello'");
    check(setup, "SELECT rowid FROM t WHERE t MATCH 'hello' AND lid=7");
    check(setup, "SELECT rowid FROM t WHERE lid=7 AND t MATCH 'hello'");
    check(setup, "SELECT rowid FROM t WHERE lid=7");
    check(setup, "SELECT rowid FROM t WHERE t MATCH 'second'");
    check(
        setup,
        "SELECT rowid, snippet(t,'[',']','...',-1,5) FROM t WHERE t MATCH 'hello' AND lid=7",
    );
}

#[test]
fn transaction_rollback_and_savepoints() {
    let mut pager = Pager::open_memory().unwrap();
    run(&mut pager, "CREATE VIRTUAL TABLE t USING fts4(a)");
    run(&mut pager, "BEGIN");
    run(&mut pager, "INSERT INTO t VALUES('rolled back')");
    run(&mut pager, "ROLLBACK");
    assert_eq!(render(&run(&mut pager, "SELECT rowid, a FROM t").rows), "");
    run(&mut pager, "BEGIN");
    run(&mut pager, "INSERT INTO t VALUES('kept')");
    run(&mut pager, "COMMIT");
    assert_eq!(
        render(&run(&mut pager, "SELECT rowid FROM t WHERE t MATCH 'kept'").rows),
        "1"
    );
    run(&mut pager, "SAVEPOINT s");
    run(&mut pager, "INSERT INTO t VALUES('inner')");
    run(&mut pager, "ROLLBACK TO s");
    run(&mut pager, "RELEASE s");
    assert_eq!(
        render(&run(&mut pager, "SELECT rowid, a FROM t").rows),
        "1|kept"
    );
    assert_eq!(
        render(&run(&mut pager, "SELECT rowid FROM t WHERE t MATCH 'inner'").rows),
        ""
    );
}

#[test]
fn table_xinfo_hidden_columns() {
    let mut pager = Pager::open_memory().unwrap();
    run(
        &mut pager,
        "CREATE VIRTUAL TABLE t USING fts4(a, b, languageid='lid')",
    );
    let xinfo = run(&mut pager, "PRAGMA table_xinfo(t)").rows;
    let names: Vec<String> = xinfo
        .iter()
        .map(|row| match row.get(1) {
            Some(Value::Text(text)) => text.clone(),
            _ => String::new(),
        })
        .collect();
    assert_eq!(names, vec!["a", "b", "t", "docid", "lid"]);
    let hidden: Vec<i64> = xinfo
        .iter()
        .map(|row| match row.get(6) {
            Some(Value::Integer(value)) => *value,
            _ => -1,
        })
        .collect();
    assert_eq!(hidden, vec![0, 0, 1, 1, 1]);
    let info = run(&mut pager, "PRAGMA table_info(t)").rows;
    assert_eq!(info.len(), 2);
}

#[test]
fn rowid_alias_insert_and_multirow() {
    let setup = "CREATE VIRTUAL TABLE t USING fts4(a);
        INSERT INTO t VALUES('one'), ('two');
        INSERT INTO t(_rowid_, a) VALUES(7, 'seven');
        UPDATE t SET a='one updated' WHERE rowid=1;
        DELETE FROM t WHERE rowid=2;";
    check(setup, "SELECT rowid, a FROM t");
    check(setup, "SELECT rowid FROM t WHERE t MATCH 'updated'");
    check(setup, "SELECT rowid FROM t WHERE t MATCH 'seven'");
    check(setup, "SELECT rowid FROM t WHERE t MATCH 'two'");
}

#[test]
fn external_content_rebuild() {
    let mut pager = Pager::open_memory().unwrap();
    run_all(
        &mut pager,
        "CREATE TABLE ext(id INTEGER PRIMARY KEY, a);
         INSERT INTO ext VALUES(1, 'first text');
         INSERT INTO ext VALUES(2, 'second text');
         CREATE VIRTUAL TABLE t USING fts4(a, content='ext');
         INSERT INTO t(docid, a) VALUES(1, 'first text');",
    );
    assert_eq!(
        render(&run(&mut pager, "SELECT rowid FROM t WHERE t MATCH 'second'").rows),
        ""
    );
    run(&mut pager, "INSERT INTO t(t) VALUES('rebuild')");
    assert_eq!(
        render(&run(&mut pager, "SELECT rowid FROM t WHERE t MATCH 'second'").rows),
        "2"
    );
    assert_eq!(
        render(&run(&mut pager, "SELECT rowid, a FROM t WHERE t MATCH 'first'").rows),
        "1|first text"
    );
}

#[test]
fn oracle_accepts_large_docids_and_positions() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found");
        return;
    }
    let db = temp_db("large-positions");
    {
        let mut pager = Pager::open_or_create(&db).unwrap();
        let mut text = String::new();
        for i in 0..140 {
            if i > 0 {
                text.push(' ');
            }
            let _ = write!(text, "word{i}");
        }
        run_all(
            &mut pager,
            &format!(
                "CREATE VIRTUAL TABLE t USING fts4(a); INSERT INTO t(docid, a) VALUES(300, '{text}');"
            ),
        );
    }
    assert_eq!(oracle(&db, "PRAGMA integrity_check;"), "ok");
    assert_eq!(
        oracle(&db, "SELECT rowid FROM t WHERE t MATCH 'word139';"),
        "300"
    );
    let checked = oracle(
        &db,
        "INSERT INTO t(t) VALUES('integrity-check'); SELECT 'ok';",
    );
    assert_eq!(checked, "ok");
    cleanup(&db);
}

#[test]
fn external_and_contentless_updates_and_deletes() {
    let mut pager = Pager::open_memory().unwrap();
    run_all(
        &mut pager,
        "CREATE TABLE ext(id INTEGER PRIMARY KEY, a);
         INSERT INTO ext VALUES(1, 'hello world');
         INSERT INTO ext VALUES(2, 'alpha beta');
         CREATE VIRTUAL TABLE t USING fts4(a, content='ext');
         INSERT INTO t(docid, a) VALUES(1, 'hello world');
         INSERT INTO t(docid, a) VALUES(2, 'alpha beta');",
    );
    run(&mut pager, "UPDATE ext SET a='changed text' WHERE id=1");
    run(&mut pager, "UPDATE t SET a='changed text' WHERE docid=1");
    run(&mut pager, "DELETE FROM t WHERE docid=2");
    assert_eq!(
        render(&run(&mut pager, "SELECT rowid, a FROM t WHERE t MATCH 'changed'").rows),
        "1|changed text"
    );
    assert_eq!(
        render(&run(&mut pager, "SELECT rowid FROM t WHERE t MATCH 'alpha'").rows),
        ""
    );
    run_all(
        &mut pager,
        "CREATE VIRTUAL TABLE c USING fts4(a, content='');
         INSERT INTO c(docid, a) VALUES(1, 'hello world');
         INSERT INTO c(docid, a) VALUES(2, 'alpha beta');
         UPDATE c SET a='changed text' WHERE docid=1;
         DELETE FROM c WHERE docid=2;",
    );
    assert_eq!(
        render(&run(&mut pager, "SELECT rowid FROM c WHERE c MATCH 'changed'").rows),
        "1"
    );
    assert_eq!(
        render(&run(&mut pager, "SELECT rowid FROM c WHERE c MATCH 'alpha'").rows),
        ""
    );
    assert_eq!(
        render(&run(&mut pager, "SELECT rowid FROM c WHERE c MATCH 'hello'").rows),
        ""
    );
    run_all(
        &mut pager,
        "CREATE VIRTUAL TABLE d USING fts4(a);
         INSERT INTO d VALUES('hello world');
         INSERT INTO d VALUES('alpha beta');
         DELETE FROM d WHERE d MATCH 'hello';",
    );
    assert_eq!(
        render(&run(&mut pager, "SELECT rowid, a FROM d").rows),
        "2|alpha beta"
    );
}
