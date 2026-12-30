//! Differential test: PRAGMA `foreign_key_check` reports violations in row
//! order, and within a row by foreign key id (oracle parity).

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

fn sqlite3(db: &Path, sql: &str) -> String {
    let output = Command::new(SQLITE3)
        .arg(db)
        .arg(sql)
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(
        output.status.success(),
        "sqlite3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-fk-check-order-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{name}.db"))
}

fn exec(pager: &mut Pager, sql: &str) {
    executor::execute(pager, sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
}

fn render_rows(rows: &[Vec<rusty_sqlite::storage::record::Value>]) -> String {
    rows.iter()
        .map(|row| {
            row.iter()
                .map(rusty_sqlite::storage::record::Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn foreign_key_check_reports_row_order_then_fkid() {
    if !oracle_available() {
        eprintln!("skipping differential test: {SQLITE3} not found");
        return;
    }
    let db = temp_db("order");
    let _ = fs::remove_file(&db);

    let sql = r"
PRAGMA foreign_keys=OFF;
CREATE TABLE p(a UNIQUE, b UNIQUE);
CREATE TABLE c(x, y, FOREIGN KEY(x) REFERENCES p(a), FOREIGN KEY(y) REFERENCES p(b));
INSERT INTO c VALUES(1,2);
INSERT INTO c VALUES(3,4);
PRAGMA foreign_key_check;
";

    let oracle = sqlite3(&db, sql);

    let db2 = temp_db("order_ours");
    let _ = fs::remove_file(&db2);
    let mut pager = Pager::open_or_create(&db2).unwrap();
    exec(&mut pager, "PRAGMA foreign_keys=OFF;");
    exec(&mut pager, "CREATE TABLE p(a UNIQUE, b UNIQUE);");
    exec(
        &mut pager,
        "CREATE TABLE c(x, y, FOREIGN KEY(x) REFERENCES p(a), FOREIGN KEY(y) REFERENCES p(b));",
    );
    exec(&mut pager, "INSERT INTO c VALUES(1,2);");
    exec(&mut pager, "INSERT INTO c VALUES(3,4);");
    let result = executor::execute(&mut pager, "PRAGMA foreign_key_check;").unwrap();
    let ours = render_rows(&result.rows) + if result.rows.is_empty() { "" } else { "\n" };

    assert_eq!(ours, oracle);
    drop(pager);
    let _ = fs::remove_dir_all(db.parent().unwrap());
    let _ = fs::remove_dir_all(db2.parent().unwrap());
}
