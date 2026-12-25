//! REINDEX routing parity: schema-qualified temp objects.
//!
//! Oracle (SQLite 3.55.0) accepts REINDEX on TEMP-qualified table/index names:
//!   CREATE TEMPORARY TABLE t(a); CREATE INDEX i ON t(a);
//!   REINDEX \"temp\".i; REINDEX \"temp\".t;  -- both succeed
//!   REINDEX \"temp\".nope;               -- "unable to identify the object to be reindexed"

use std::{fs, path::PathBuf};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-reindex-{name}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn cleanup(dir: &PathBuf) {
    let _ = fs::remove_dir_all(dir);
}

fn run(pager: &mut Pager, sql: &str) -> Result<(), String> {
    executor::execute(pager, sql)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[test]
fn reindex_temp_object_is_routed_to_temp_schema() {
    let dir = temp_dir("temp-object");
    let main = dir.join("main.db");
    let mut pager = Pager::open_or_create(&main).unwrap();
    run(&mut pager, "CREATE TEMPORARY TABLE t(a)").unwrap();
    run(&mut pager, "CREATE INDEX i ON t(a)").unwrap();

    // Oracle accepts schema-qualified REINDEX for temp objects.
    assert_eq!(run(&mut pager, "REINDEX \"temp\".i"), Ok(()));
    assert_eq!(run(&mut pager, "REINDEX \"temp\".t"), Ok(()));

    // Missing temp object: same error as oracle.
    let err = run(&mut pager, "REINDEX \"temp\".nope").unwrap_err();
    assert!(
        err.contains("unable to identify the object to be reindexed"),
        "err: {err}"
    );

    cleanup(&dir);
}

#[test]
fn reindex_attached_object_succeeds() {
    let dir = temp_dir("attached-object");
    let aux_path = dir.join("aux.db");
    let main_path = dir.join("main.db");

    // Build an aux DB with a table/index.
    {
        let mut aux = Pager::open_or_create(&aux_path).unwrap();
        run(&mut aux, "CREATE TABLE t(a)").unwrap();
        run(&mut aux, "CREATE INDEX i ON t(a)").unwrap();
    }

    let mut main = Pager::open_or_create(&main_path).unwrap();
    run(&mut main, &format!("ATTACH '{}' AS aux", aux_path.display())).unwrap();
    // Oracle accepts REINDEX on attached schema objects.
    assert_eq!(run(&mut main, "REINDEX aux.i"), Ok(()));
    assert_eq!(run(&mut main, "REINDEX aux.t"), Ok(()));

    let err = run(&mut main, "REINDEX aux.nope").unwrap_err();
    assert!(
        err.contains("unable to identify the object to be reindexed"),
        "err: {err}"
    );

    cleanup(&dir);
}
