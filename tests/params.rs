//! Bound parameter tests: lexing, numbering and binding.

use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
};

use rusty_sqlite::{
    Error,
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
        "rusty-sqlite-params-oracle-{}-{}.sql",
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
    // The CLI exits 1 at EOF on a non-tty stdin in some environments even
    // though every command succeeded; the rendered output is what we compare.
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

/// Expected output from the reference CLI for `sql` with `bindings` set.
fn oracle_with_bindings(sql: &str, bindings: &[(&str, i64)]) -> String {
    use std::fmt::Write as _;
    let mut script = String::from(".nullvalue NULL\n");
    for (name, value) in bindings {
        let _ = writeln!(script, ".parameter set \"{name}\" {value}");
    }
    script.push_str(sql);
    script.push('\n');
    oracle(&script)
}

/// Our engine's output for `sql` with `bindings` set, rendered like the CLI.
fn ours_with_bindings(pager: &mut Pager, sql: &str, bindings: &[(&str, i64)]) -> String {
    let mut params = Params::new();
    for (name, value) in bindings {
        params.bind(*name, Value::Integer(*value));
    }
    render(&rows(pager, sql, &params))
}

fn with_db(name: &str, test: impl FnOnce(&mut Pager)) {
    let dir =
        std::env::temp_dir().join(format!("rusty-sqlite-params-{}-{name}", std::process::id()));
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

fn single(pager: &mut Pager, sql: &str, params: &Params) -> Value {
    let mut rows = rows(pager, sql, params);
    rows.remove(0).remove(0)
}

fn text(value: &str) -> Value {
    Value::Text(value.to_owned())
}

#[test]
fn binds_positional_parameters() {
    with_db("positional", |pager| {
        let mut params = Params::new();
        params.push(Value::Integer(10));
        params.push(text("x"));
        assert_eq!(
            rows(pager, "SELECT ?, ?", &params),
            [vec![Value::Integer(10), text("x")]]
        );
        assert_eq!(
            rows(pager, "SELECT ?2, ?1", &params),
            [vec![text("x"), Value::Integer(10)]]
        );
        // `?` continues after the highest explicit index.
        let mut numbered = Params::new();
        numbered.push(Value::Integer(1));
        numbered.push(Value::Integer(2));
        numbered.push(Value::Integer(3));
        assert_eq!(
            rows(pager, "SELECT ?2, ?", &numbered),
            [vec![Value::Integer(2), Value::Integer(3)]]
        );
    });
}

#[test]
fn binds_named_parameters_case_sensitively() {
    with_db("named", |pager| {
        let mut params = Params::new();
        params.bind(":x", Value::Integer(1));
        params.bind("@x", Value::Integer(2));
        params.bind("$x", Value::Integer(3));
        params.bind(":X", Value::Integer(4));
        assert_eq!(
            rows(pager, "SELECT :x, @x, $x, :X, :y", &params),
            [vec![
                Value::Integer(1),
                Value::Integer(2),
                Value::Integer(3),
                Value::Integer(4),
                Value::Null,
            ]]
        );
    });
}

#[test]
fn dollar_suffix_forms_bind_separately() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    with_db("dollar-suffix", |pager| {
        let sql = "SELECT $abc, $abc::def, $abc(def);";
        let cases: Vec<Vec<(&str, i64)>> = vec![
            vec![("$abc", 1), ("$abc::def", 2), ("$abc(def)", 3)],
            vec![("$abc", 10)],
            vec![("$abc::def", 20)],
            vec![("$abc(def)", 30)],
        ];
        for bindings in cases {
            assert_eq!(
                ours_with_bindings(pager, sql, &bindings),
                oracle_with_bindings(sql, &bindings),
                "bindings {bindings:?}"
            );
        }

        // Repeats share a spelling, and each spelling stays independent.
        let sql = "SELECT $abc, $abc, $abc::def, $abc::def, $abc(def), $abc(def);";
        for bindings in [
            vec![("$abc", 1), ("$abc::def", 2), ("$abc(def)", 3)],
            vec![("$abc::def", 7)],
        ] {
            assert_eq!(
                ours_with_bindings(pager, sql, &bindings),
                oracle_with_bindings(sql, &bindings),
                "bindings {bindings:?}"
            );
        }
    });
}

#[test]
fn unbound_is_null_and_extra_bindings_are_ignored() {
    with_db("unbound", |pager| {
        let mut params = Params::new();
        params.push(Value::Integer(1));
        params.push(Value::Integer(2));
        params.bind(":unused", Value::Integer(3));
        assert_eq!(
            rows(pager, "SELECT ?, ?9, :missing", &params),
            [vec![Value::Integer(1), Value::Null, Value::Null]]
        );
    });
}

#[test]
fn named_repeats_and_collides_with_numbered() {
    with_db("collision", |pager| {
        let mut params = Params::new();
        params.bind(":a", Value::Integer(5));
        params.push(Value::Integer(7));
        // `:a` and `?1` share index 1, but the named binding wins for `:a`.
        assert_eq!(
            rows(pager, "SELECT :a, :a, ?1", &params),
            [vec![
                Value::Integer(5),
                Value::Integer(5),
                Value::Integer(7),
            ]]
        );
        // Without a named binding, a named parameter falls back to its index.
        let mut positional = Params::new();
        positional.push(Value::Integer(9));
        assert_eq!(single(pager, "SELECT :a", &positional), Value::Integer(9));
    });
}

#[test]
fn binds_in_dml_and_clauses() {
    with_db("dml", |pager| {
        executor::execute(pager, "CREATE TABLE t(a INTEGER, b TEXT)").unwrap();

        let mut insert = Params::new();
        insert.push(Value::Integer(1));
        insert.push(text("one"));
        insert.push(Value::Integer(2));
        insert.push(text("two"));
        executor::execute_with_params(pager, "INSERT INTO t VALUES (?, ?), (?, ?)", &insert)
            .unwrap();

        let mut update = Params::new();
        update.bind(":b", text("ONE"));
        update.bind(":a", Value::Integer(1));
        executor::execute_with_params(pager, "UPDATE t SET b = :b WHERE a = :a", &update).unwrap();
        assert_eq!(
            rows(pager, "SELECT b FROM t WHERE a = 1", &Params::new()),
            [vec![text("ONE")]]
        );

        let mut filter = Params::new();
        filter.push(Value::Integer(1));
        filter.push(Value::Integer(1));
        filter.push(Value::Integer(1));
        assert_eq!(
            rows(
                pager,
                "SELECT a FROM t WHERE a >= ? ORDER BY a LIMIT ? OFFSET ?",
                &filter
            ),
            [vec![Value::Integer(2)]]
        );

        let mut subquery = Params::new();
        subquery.push(text("x"));
        subquery.push(Value::Integer(2));
        assert_eq!(
            rows(
                pager,
                "SELECT upper(?), (SELECT a FROM t WHERE a = ?)",
                &subquery
            ),
            [vec![text("X"), Value::Integer(2)]]
        );

        let mut delete = Params::new();
        delete.bind(":a", Value::Integer(1));
        executor::execute_with_params(pager, "DELETE FROM t WHERE a = :a", &delete).unwrap();
        assert_eq!(
            single(pager, "SELECT count(*) FROM t", &Params::new()),
            Value::Integer(1)
        );
    });
}

#[test]
fn numbering_resets_between_batch_statements() {
    with_db("batch", |pager| {
        let mut params = Params::new();
        params.push(Value::Integer(1));
        params.push(Value::Integer(2));
        let results =
            executor::execute_all_with_params(pager, "SELECT ?; SELECT ?; SELECT ?2;", &params)
                .unwrap();
        assert_eq!(results[0].rows, [vec![Value::Integer(1)]]);
        assert_eq!(results[1].rows, [vec![Value::Integer(1)]]);
        assert_eq!(results[2].rows, [vec![Value::Integer(2)]]);
    });
}

#[test]
fn parameters_are_rejected_in_schema_definitions() {
    with_db("ddl", |pager| {
        let error = executor::execute(pager, "CREATE TABLE t(a DEFAULT ?1)").unwrap_err();
        assert!(matches!(error, Error::Syntax { .. }));
        let error = executor::execute(pager, "CREATE TABLE t(a CHECK(a > ?1))").unwrap_err();
        assert_eq!(
            error.to_string(),
            "parameters prohibited in CHECK constraints"
        );
    });
}

#[test]
fn gaps_and_reuse_keep_positional_numbering() {
    with_db("gaps", |pager| {
        let mut params = Params::new();
        params.push(Value::Integer(10));
        params.push(Value::Integer(20));
        params.push(Value::Integer(30));
        // A gap is simply unbound; reuse reads the same slot; `?` continues
        // after the highest index seen so far.
        assert_eq!(
            rows(pager, "SELECT ?3, ?1, ?3, ?", &params),
            [vec![
                Value::Integer(30),
                Value::Integer(10),
                Value::Integer(30),
                Value::Null,
            ]]
        );
        assert_eq!(
            rows(pager, "SELECT ?5, ?2", &params),
            [vec![Value::Null, Value::Integer(20)]]
        );

        let mut named = Params::new();
        named.bind(":a", Value::Integer(5));
        named.push(Value::Integer(8));
        named.push(Value::Integer(9));
        // `:a` takes index 1, so the bare `?` that follows is index 2.
        assert_eq!(
            rows(pager, "SELECT :a, ?", &named),
            [vec![Value::Integer(5), Value::Integer(9)]]
        );
        // `?1` is a numbered parameter, so it reads the positional slot even
        // though `:a` shares its index.
        assert_eq!(
            rows(pager, "SELECT ?1, ?2", &named),
            [vec![Value::Integer(8), Value::Integer(9)]]
        );
    });
}

#[test]
fn maximum_variable_number() {
    with_db("maximum", |pager| {
        assert_eq!(
            single(pager, "SELECT ?32766 IS NULL", &Params::new()),
            Value::Integer(1)
        );
        let mut params = Params::new();
        for value in 0..32766 {
            params.push(Value::Integer(value));
        }
        assert_eq!(
            single(pager, "SELECT ?32766", &params),
            Value::Integer(32765)
        );

        for sql in ["SELECT ?0", "SELECT ?32767"] {
            assert_eq!(
                executor::execute(pager, sql).unwrap_err().to_string(),
                "variable number must be between ?1 and ?32766",
                "{sql}"
            );
        }
        assert_eq!(
            executor::execute(pager, "SELECT ?32766, ?")
                .unwrap_err()
                .to_string(),
            "too many SQL variables"
        );
    });
}

#[test]
fn binds_row_values() {
    with_db("row-values", |pager| {
        let mut params = Params::new();
        params.bind(":a", Value::Integer(1));
        params.bind(":b", Value::Integer(2));
        params.bind(":c", Value::Integer(1));
        params.bind(":d", Value::Integer(3));
        assert_eq!(
            rows(
                pager,
                "SELECT (:a,:b) = (:c,:d), (:a,:b) < (:c,:d), (:a,:b) IS (:c,:d)",
                &params
            ),
            [vec![
                Value::Integer(0),
                Value::Integer(1),
                Value::Integer(0)
            ]]
        );
        assert_eq!(
            rows(
                pager,
                "SELECT (:a,:b) IN ((:c,:d), (1,2)), (:a,:b) BETWEEN (1,1) AND (2,2)",
                &params
            ),
            [vec![Value::Integer(1), Value::Integer(1)]]
        );
        assert_eq!(
            rows(pager, "SELECT (:a,NULL) = (1,2)", &params),
            [vec![Value::Null]]
        );
    });
}

#[test]
fn binds_in_returning_and_upsert() {
    with_db("returning", |pager| {
        executor::execute(pager, "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT)").unwrap();
        let mut params = Params::new();
        params.bind(":id", Value::Integer(1));
        params.bind(":v", text("a"));
        assert_eq!(
            rows(
                pager,
                "INSERT INTO t VALUES (:id, :v) ON CONFLICT(id) DO UPDATE SET v = :v \
                 RETURNING id, v",
                &params
            ),
            [vec![Value::Integer(1), text("a")]]
        );
        params.bind(":v", text("b"));
        assert_eq!(
            rows(
                pager,
                "INSERT INTO t VALUES (:id, :v) ON CONFLICT(id) DO UPDATE SET v = :v \
                 RETURNING id, v",
                &params
            ),
            [vec![Value::Integer(1), text("b")]]
        );
        assert_eq!(
            rows(pager, "UPDATE t SET v = :v RETURNING :id, v", &params),
            [vec![Value::Integer(1), text("b")]]
        );
        assert_eq!(
            rows(pager, "DELETE FROM t RETURNING :id, v", &params),
            [vec![Value::Integer(1), text("b")]]
        );
    });
}

#[test]
fn binds_in_ctes_windows_and_compounds() {
    with_db("query-shapes", |pager| {
        let mut params = Params::new();
        params.push(Value::Integer(1));
        params.push(Value::Integer(3));
        assert_eq!(
            rows(
                pager,
                "WITH RECURSIVE c(x) AS (SELECT ? UNION ALL SELECT x + 1 FROM c WHERE x < ?) \
                 SELECT x FROM c",
                &params
            ),
            [
                vec![Value::Integer(1)],
                vec![Value::Integer(2)],
                vec![Value::Integer(3)],
            ]
        );

        let mut compound = Params::new();
        compound.push(Value::Integer(2));
        compound.push(Value::Integer(1));
        compound.push(Value::Integer(1));
        assert_eq!(
            rows(
                pager,
                "SELECT ? UNION ALL SELECT ? ORDER BY 1 LIMIT ?",
                &compound
            ),
            [vec![Value::Integer(1)]]
        );

        let mut window = Params::new();
        window.push(Value::Integer(7));
        window.push(Value::Integer(1));
        assert_eq!(
            rows(
                pager,
                "SELECT row_number() OVER (ORDER BY ?) FROM (SELECT ?)",
                &window
            ),
            [vec![Value::Integer(1)]]
        );
    });
}

#[test]
fn binds_attach_and_vacuum_targets() {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-params-targets-{}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let attached = dir.join("attached.db");
    let vacuumed = dir.join("vacuumed.db");
    let _ = fs::remove_file(&attached);
    let _ = fs::remove_file(&vacuumed);
    {
        let mut aux = Pager::open_or_create(&attached).unwrap();
        executor::execute(&mut aux, "CREATE TABLE aux_t(x)").unwrap();
    }
    let mut pager = Pager::open_or_create(dir.join("main.db")).unwrap();

    let mut attach = Params::new();
    attach.push(Value::Text(attached.to_string_lossy().into_owned()));
    executor::execute_with_params(&mut pager, "ATTACH ? AS aux", &attach).unwrap();
    assert_eq!(
        rows(&mut pager, "SELECT count(*) FROM aux.aux_t", &Params::new()),
        [vec![Value::Integer(0)]]
    );
    executor::execute(&mut pager, "DETACH aux").unwrap();

    let mut vacuum = Params::new();
    vacuum.push(Value::Text(vacuumed.to_string_lossy().into_owned()));
    executor::execute_with_params(&mut pager, "VACUUM INTO ?", &vacuum).unwrap();
    assert!(vacuumed.exists(), "VACUUM INTO did not write the target");
    drop(pager);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn pragma_values_reject_parameters() {
    with_db("pragma", |pager| {
        // SQLite's pragma grammar does not accept parameters either.
        assert!(executor::execute(pager, "PRAGMA user_version = ?1").is_err());
        assert!(executor::execute(pager, "PRAGMA table_info(?)").is_err());
    });
}

#[test]
fn parameters_are_not_identifiers() {
    with_db("identifiers", |pager| {
        assert!(executor::execute(pager, "SELECT * FROM ?1").is_err());
        assert!(executor::execute(pager, "SELECT ?1 AS ?2").is_err());
    });
}
