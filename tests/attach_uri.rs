//! URI filenames and access modes for ATTACH.
//!
//! Successful scripts are compared with the reference `sqlite3`; the
//! same-file refusal is this engine's documented policy and is checked on its
//! own.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn oracle(db: &Path, sql: &str) -> Result<String, String> {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    if output.status.success() {
        Ok(String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8"))
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

fn oracle_ok(db: &Path, sql: &str) -> String {
    oracle(db, sql).unwrap_or_else(|err| panic!("reference sqlite3 failed: {err}\n{sql}"))
}

fn oracle_error(db: &Path, sql: &str) -> String {
    let stderr = oracle(db, sql).expect_err("the reference engine unexpectedly succeeded");
    let line = stderr
        .lines()
        .find(|line| line.starts_with("Error") || line.starts_with("Parse error"))
        .unwrap_or(&stderr)
        .trim();
    line.find(": ").map_or_else(
        || line.to_owned(),
        |colon| line[colon + 2..].trim().to_owned(),
    )
}

fn render(results: &[executor::QueryResult]) -> String {
    let mut lines = Vec::new();
    for result in results {
        for row in &result.rows {
            lines.push(
                row.iter()
                    .map(rusty_sqlite::storage::record::Value::to_cli_string)
                    .collect::<Vec<_>>()
                    .join("|"),
            );
        }
    }
    let mut rendered = lines.join("\n");
    if !rendered.is_empty() {
        rendered.push('\n');
    }
    rendered
}

fn run(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open_rw(db).expect("failed to open the database");
    executor::execute_all(&mut pager, sql)
        .map(|results| render(&results))
        .map_err(|err| err.to_string())
}

struct Fixtures {
    dir: PathBuf,
    main: PathBuf,
    aux: PathBuf,
}

impl Drop for Fixtures {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn fixtures(tag: &str) -> Fixtures {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-attach-uri-{}-{tag}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let main = dir.join("main.db");
    let aux = dir.join("aux.db");
    oracle_ok(&main, "CREATE TABLE t(a); INSERT INTO t VALUES (1);");
    oracle_ok(&aux, "CREATE TABLE u(b); INSERT INTO u VALUES (10), (20);");
    Fixtures { dir, main, aux }
}

fn assert_matches_oracle(tag: &str, script: impl Fn(&Fixtures) -> String) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let reference = fixtures(&format!("{tag}-reference"));
    let ours = fixtures(&format!("{tag}-ours"));
    let expected = oracle_ok(&reference.main, &script(&reference));
    let ours_script = script(&ours);
    let actual = run(&ours.main, &ours_script)
        .unwrap_or_else(|err| panic!("our engine failed: {err}\nscript:\n{ours_script}"));
    let expected = expected.replace(&reference.dir.display().to_string(), "<dir>");
    let actual = actual.replace(&ours.dir.display().to_string(), "<dir>");
    assert_eq!(actual, expected, "script:\n{ours_script}");
}

fn assert_error_matches_oracle(tag: &str, script: impl Fn(&Fixtures) -> String) {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let reference = fixtures(&format!("{tag}-reference"));
    let ours = fixtures(&format!("{tag}-ours"));
    let expected = oracle_error(&reference.main, &script(&reference))
        .replace(&reference.dir.display().to_string(), "<dir>");
    let actual = run(&ours.main, &script(&ours))
        .expect_err("our engine unexpectedly succeeded")
        .replace(&ours.dir.display().to_string(), "<dir>");
    assert!(
        actual.contains(&expected),
        "expected an error containing {expected:?}, got {actual:?}"
    );
}

#[test]
fn uri_modes() {
    assert_matches_oracle("modes", |f| {
        format!(
            "ATTACH 'file:{}?mode=ro' AS aux; \
             SELECT * FROM aux.u ORDER BY 1; \
             PRAGMA database_list; \
             DETACH aux; \
             ATTACH 'file:{}?mode=rw' AS aux; \
             INSERT INTO aux.u VALUES (30); \
             SELECT * FROM aux.u ORDER BY 1;",
            f.aux.display(),
            f.aux.display()
        )
    });
}

#[test]
fn uri_creates_and_decodes() {
    assert_matches_oracle("create", |f| {
        format!(
            "ATTACH 'file:{}?mode=rwc' AS aux; \
             CREATE TABLE aux.fresh(x); \
             INSERT INTO aux.fresh VALUES (5); \
             SELECT * FROM aux.fresh; \
             ATTACH 'file:{}?foo=bar' AS other; \
             SELECT * FROM other.u ORDER BY 1;",
            f.dir.join("with space.db").display(),
            f.aux.display()
        )
    });
}

#[test]
fn uri_memory_database() {
    assert_matches_oracle("memory", |f| {
        let _ = f;
        "ATTACH 'file:memdb1?mode=memory' AS mem; \
         CREATE TABLE mem.x(y); \
         INSERT INTO mem.x VALUES (7); \
         SELECT * FROM mem.x;"
            .to_owned()
    });
}

#[test]
fn uri_read_only_write_is_refused() {
    assert_error_matches_oracle("readonly", |f| {
        format!(
            "ATTACH 'file:{}?mode=ro' AS aux; INSERT INTO aux.u VALUES (1);",
            f.aux.display()
        )
    });
}

#[test]
fn uri_rw_requires_an_existing_file() {
    assert_error_matches_oracle("missing", |f| {
        format!(
            "ATTACH 'file:{}?mode=rw' AS aux;",
            f.dir.join("missing.db").display()
        )
    });
}

#[test]
fn uri_unknown_vfs_is_refused() {
    assert_error_matches_oracle("vfs", |f| {
        format!("ATTACH 'file:{}?vfs=nope' AS aux;", f.aux.display())
    });
}

#[test]
fn uri_unknown_mode_is_refused() {
    assert_error_matches_oracle("mode", |f| {
        format!("ATTACH 'file:{}?mode=zz' AS aux;", f.aux.display())
    });
}

#[test]
fn attaching_the_same_file_twice_is_refused() {
    let fixtures = fixtures("same-file");
    let sql = format!(
        "ATTACH '{}' AS aux; ATTACH '{}' AS aux2;",
        fixtures.aux.display(),
        fixtures.aux.display()
    );
    let err = run(&fixtures.main, &sql).expect_err("the second attach should be refused");
    assert!(
        err.contains("already attached"),
        "expected an already-attached error, got {err:?}"
    );
    let sql = format!(
        "ATTACH '{}' AS aux; ATTACH 'file:{}?mode=ro' AS aux2;",
        fixtures.aux.display(),
        fixtures.aux.display()
    );
    let err =
        run(&fixtures.main, &sql).expect_err("the URI attach of the same file should be refused");
    assert!(
        err.contains("already attached"),
        "expected an already-attached error, got {err:?}"
    );
}

#[test]
fn uri_empty_path_is_an_in_memory_database() {
    assert_matches_oracle("empty-path", |f| {
        let _ = f;
        "ATTACH 'file:?mode=ro' AS m; \
         ATTACH 'file:' AS m2; \
         CREATE TABLE m2.x(a); INSERT INTO m2.x VALUES (7); \
         SELECT * FROM m2.x; \
         SELECT seq, name, file FROM pragma_database_list ORDER BY seq;"
            .to_owned()
    });
}

#[test]
fn uri_cache_parameters_and_authority() {
    assert_matches_oracle("cache-private", |f| {
        format!(
            "ATTACH 'file:{}?mode=ro&cache=private' AS aux; \
             SELECT * FROM aux.u ORDER BY 1;",
            f.aux.display()
        )
    });
    assert_matches_oracle("cache-shared", |f| {
        format!(
            "ATTACH 'file:{}?mode=rwc&cache=shared' AS aux; \
             CREATE TABLE aux.x(a); INSERT INTO aux.x VALUES (3); \
             SELECT * FROM aux.x;",
            f.dir.join("shared.db").display()
        )
    });
    assert_error_matches_oracle("cache-invalid", |f| {
        format!("ATTACH 'file:{}?cache=bogus' AS aux;", f.aux.display())
    });
    assert_error_matches_oracle("authority-invalid", |f| {
        format!("ATTACH 'file://otherhost{}' AS aux;", f.aux.display())
    });
}

#[test]
fn uri_immutable_opens_read_only() {
    assert_matches_oracle("immutable-read", |f| {
        format!(
            "ATTACH 'file:{}?immutable=1' AS aux; SELECT * FROM aux.u ORDER BY 1;",
            f.aux.display()
        )
    });
    assert_error_matches_oracle("immutable-write", |f| {
        format!(
            "ATTACH 'file:{}?immutable=1' AS aux; INSERT INTO aux.u VALUES (20);",
            f.aux.display()
        )
    });
}

#[test]
fn uri_percent_decoding_matches_sqlite() {
    assert_matches_oracle("percent-space", |f| {
        format!(
            "ATTACH 'file:{}/with%20space.db?mode=rwc' AS aux; \
             CREATE TABLE aux.x(a); INSERT INTO aux.x VALUES (1); \
             SELECT * FROM aux.x;",
            f.dir.display()
        )
    });
    assert_matches_oracle("percent-malformed", |f| {
        format!(
            "ATTACH 'file:{}/bad%ZZ.db?mode=rwc' AS aux; \
             CREATE TABLE aux.x(a); INSERT INTO aux.x VALUES (2); \
             SELECT * FROM aux.x;",
            f.dir.display()
        )
    });
}

#[test]
fn main_database_uri_open_modes() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let fixtures = fixtures("main-uri");
    let ro_uri = format!("file:{}?mode=ro", fixtures.main.display());
    let mut pager = Pager::open_or_create(&ro_uri).expect("read-only main URI should open");
    assert!(!pager.is_writable());
    let results = executor::execute_all(&mut pager, "SELECT a FROM t;").unwrap();
    assert_eq!(render(&results), "1\n");
    let err = executor::execute(&mut pager, "INSERT INTO t VALUES (2);")
        .expect_err("a read-only main database must refuse writes");
    assert!(err.to_string().contains("readonly database"));
    drop(pager);

    let shared_uri = format!("file:{}?mode=rw&cache=shared", fixtures.main.display());
    let mut pager = Pager::open_or_create(&shared_uri).expect("rw main URI should open");
    executor::execute(&mut pager, "INSERT INTO t VALUES (2);").unwrap();
    drop(pager);
    assert_eq!(
        oracle_ok(&fixtures.main, "SELECT a FROM t ORDER BY 1;"),
        "1\n2\n"
    );

    let created = fixtures.dir.join("created.db");
    let create_uri = format!("file:{}?mode=rwc", created.display());
    let mut pager = Pager::open_or_create(&create_uri).expect("rwc main URI should create");
    executor::execute_all(&mut pager, "CREATE TABLE n(x); INSERT INTO n VALUES (7);").unwrap();
    drop(pager);
    assert!(created.exists());
    assert_eq!(oracle_ok(&created, "SELECT x FROM n;"), "7\n");

    for (uri, expected) in [
        (
            format!("file:{}?cache=bogus", fixtures.main.display()),
            "no such cache mode: bogus",
        ),
        (
            format!("file://otherhost{}", fixtures.main.display()),
            "invalid uri authority: otherhost",
        ),
    ] {
        let error = match Pager::open_or_create(&uri) {
            Ok(_) => panic!("expected {uri} to fail"),
            Err(err) => err.to_string(),
        };
        assert!(
            error.contains(expected),
            "expected {expected:?} in {error:?}"
        );
    }
}
