//! Virtual tables: framework, `json_each`/`json_tree`, `generate_series` and
//! the shell-only modules.

use std::{
    path::Path,
    process::{Command, Stdio},
};

use rusty_sqlite::{
    exec::executor::{self, QueryResult},
    storage::{pager::Pager, record::Value},
};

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

#[test]
fn toy_virtual_table_end_to_end() {
    let mut pager = memory();
    run(&mut pager, "CREATE VIRTUAL TABLE t USING toy(4)");
    assert_eq!(
        values(&mut pager, "SELECT value FROM t"),
        (0..4).map(Value::Integer).collect::<Vec<_>>()
    );
    assert_eq!(
        values(&mut pager, "SELECT value FROM t WHERE value = 2"),
        vec![Value::Integer(2)]
    );
    let entries = run(&mut pager, "SELECT name, rootpage FROM sqlite_schema");
    assert_eq!(
        entries.rows,
        vec![vec![Value::Text("t".to_owned()), Value::Integer(0)]]
    );
}

#[test]
fn json_each_columns_and_paths() {
    let mut pager = memory();
    let rows = run(
        &mut pager,
        "SELECT key, value, type, atom, fullkey, path FROM json_each('{\"a\":[1,2],\"b\":\"x\"}')",
    )
    .rows;
    assert_eq!(
        rows,
        vec![
            vec![
                Value::Text("a".to_owned()),
                Value::Text("[1,2]".to_owned()),
                Value::Text("array".to_owned()),
                Value::Null,
                Value::Text("$.a".to_owned()),
                Value::Text("$".to_owned()),
            ],
            vec![
                Value::Text("b".to_owned()),
                Value::Text("x".to_owned()),
                Value::Text("text".to_owned()),
                Value::Text("x".to_owned()),
                Value::Text("$.b".to_owned()),
                Value::Text("$".to_owned()),
            ],
        ]
    );
}

#[test]
fn json_tree_is_recursive() {
    let mut pager = memory();
    let rows = run(
        &mut pager,
        "SELECT fullkey, type, id, parent FROM json_tree('{\"a\":[1,2],\"b\":\"x\"}')",
    )
    .rows;
    assert_eq!(
        rows,
        vec![
            vec![
                Value::Text("$".to_owned()),
                Value::Text("object".to_owned()),
                Value::Integer(0),
                Value::Null,
            ],
            vec![
                Value::Text("$.a".to_owned()),
                Value::Text("array".to_owned()),
                Value::Integer(1),
                Value::Integer(0),
            ],
            vec![
                Value::Text("$.a[0]".to_owned()),
                Value::Text("integer".to_owned()),
                Value::Integer(4),
                Value::Integer(1),
            ],
            vec![
                Value::Text("$.a[1]".to_owned()),
                Value::Text("integer".to_owned()),
                Value::Integer(6),
                Value::Integer(1),
            ],
            vec![
                Value::Text("$.b".to_owned()),
                Value::Text("text".to_owned()),
                Value::Integer(8),
                Value::Integer(0),
            ],
        ]
    );
}

#[test]
fn json_each_root_path() {
    let mut pager = memory();
    let rows = run(
        &mut pager,
        "SELECT key, value, fullkey, path FROM json_each('[10,20]', '$.x[1]')",
    )
    .rows;
    assert_eq!(rows.len(), 0);
    let rows = run(
        &mut pager,
        "SELECT key, value, fullkey, path FROM json_each('{\"a\":[10,20]}', '$.a')",
    )
    .rows;
    assert_eq!(
        rows,
        vec![
            vec![
                Value::Integer(0),
                Value::Integer(10),
                Value::Text("$.a[0]".to_owned()),
                Value::Text("$.a".to_owned()),
            ],
            vec![
                Value::Integer(1),
                Value::Integer(20),
                Value::Text("$.a[1]".to_owned()),
                Value::Text("$.a".to_owned()),
            ],
        ]
    );
}

#[test]
fn generate_series_matches_sqlite() {
    let mut pager = memory();
    assert_eq!(
        values(&mut pager, "SELECT value FROM generate_series(1,5)"),
        (1..=5).map(Value::Integer).collect::<Vec<_>>()
    );
    assert_eq!(
        values(&mut pager, "SELECT value FROM generate_series(1,10,3)"),
        vec![
            Value::Integer(1),
            Value::Integer(4),
            Value::Integer(7),
            Value::Integer(10)
        ]
    );
    assert_eq!(
        values(&mut pager, "SELECT value FROM generate_series(5,1,-2)"),
        vec![Value::Integer(5), Value::Integer(3), Value::Integer(1)]
    );
}

#[test]
fn module_list_and_table_info() {
    let mut pager = memory();
    let names = values(&mut pager, "PRAGMA module_list");
    for name in [
        "generate_series",
        "dbstat",
        "sqlite_dbpage",
        "tables_used",
        "rtree",
        "rtree_i32",
        "geopoly",
        "sqlite_stmt",
        "bytecode",
    ] {
        assert!(
            names.contains(&Value::Text(name.to_owned())),
            "module_list misses {name}"
        );
    }
    // json_each/json_tree are eponymous-only and omitted, like SQLite.
    assert!(!names.contains(&Value::Text("json_each".to_owned())));

    let columns = run(&mut pager, "PRAGMA table_info(json_each)").rows;
    assert_eq!(columns.len(), 8);

    let hidden: Vec<Vec<Value>> = run(&mut pager, "PRAGMA table_xinfo(json_each)")
        .rows
        .into_iter()
        .filter(|row| row.get(6) == Some(&Value::Integer(1)))
        .map(|row| vec![row[1].clone(), row[6].clone()])
        .collect();
    assert_eq!(
        hidden,
        vec![
            vec![Value::Text("json".to_owned()), Value::Integer(1)],
            vec![Value::Text("root".to_owned()), Value::Integer(1)],
        ]
    );
}

#[test]
fn star_excludes_hidden_columns() {
    let mut pager = memory();
    let result = run(&mut pager, "SELECT * FROM json_each('[1]')");
    assert_eq!(result.columns.len(), 8);
    assert_eq!(result.rows[0].len(), 8);
}

mod shadow {
    use rusty_sqlite::{
        ext::{
            Column, Cursor, IndexInfo, Module, OrderBy, ShadowTable, Table, TableSchema,
            register_module,
        },
        storage::record::Value,
    };

    pub struct ShadowToy;

    pub static SHADOW_TOY: ShadowToy = ShadowToy;

    struct ShadowTableImpl {
        schema: TableSchema,
    }

    struct EmptyCursor {
        done: bool,
    }

    impl Module for ShadowToy {
        fn name(&self) -> &'static str {
            "shadow_toy"
        }

        fn connect(&self, _args: &[Value]) -> rusty_sqlite::Result<Box<dyn Table>> {
            Ok(Box::new(ShadowTableImpl {
                schema: TableSchema::new(vec![Column::new("value", "INTEGER")]),
            }))
        }

        fn shadow_tables(&self, _args: &[Value]) -> Vec<ShadowTable> {
            vec![ShadowTable {
                suffix: "data".to_owned(),
                declaration: "id INTEGER PRIMARY KEY, value TEXT".to_owned(),
            }]
        }
    }

    impl Table for ShadowTableImpl {
        fn schema(&self) -> &TableSchema {
            &self.schema
        }

        fn best_index(
            &mut self,
            _constraints: &[rusty_sqlite::ext::Constraint],
            _order_by: &[OrderBy],
        ) -> rusty_sqlite::Result<IndexInfo> {
            Ok(IndexInfo::default())
        }

        fn open(&mut self) -> rusty_sqlite::Result<Box<dyn Cursor>> {
            Ok(Box::new(EmptyCursor { done: false }))
        }
    }

    impl Cursor for EmptyCursor {
        fn filter(
            &mut self,
            _idx_num: i64,
            _idx_str: Option<&str>,
            _args: &[Value],
        ) -> rusty_sqlite::Result<()> {
            self.done = true;
            Ok(())
        }

        fn next(&mut self) -> rusty_sqlite::Result<()> {
            self.done = true;
            Ok(())
        }

        fn eof(&self) -> bool {
            self.done
        }

        fn column(&mut self, _column: usize) -> rusty_sqlite::Result<Value> {
            Ok(Value::Null)
        }

        fn rowid(&mut self) -> rusty_sqlite::Result<i64> {
            Ok(1)
        }
    }

    pub fn register() {
        register_module(&SHADOW_TOY);
    }
}

#[test]
fn shadow_tables_are_created_and_dropped() {
    shadow::register();
    let mut pager = memory();
    run(&mut pager, "CREATE VIRTUAL TABLE s USING shadow_toy");
    let names = values(&mut pager, "SELECT name FROM sqlite_schema ORDER BY name");
    assert_eq!(
        names,
        vec![
            Value::Text("s".to_owned()),
            Value::Text("s_data".to_owned()),
        ]
    );
    run(&mut pager, "DROP TABLE s");
    let names = values(&mut pager, "SELECT name FROM sqlite_schema");
    assert_eq!(names.len(), 0);
}

#[test]
fn toy_virtual_table_writes() {
    let mut pager = memory();
    run(&mut pager, "CREATE VIRTUAL TABLE t USING toy(3)");
    run(&mut pager, "INSERT INTO t(value) VALUES (10)");
    assert_eq!(
        values(&mut pager, "SELECT value FROM t"),
        vec![
            Value::Integer(0),
            Value::Integer(1),
            Value::Integer(2),
            Value::Integer(10)
        ]
    );
    run(&mut pager, "UPDATE t SET value = 99 WHERE value = 1");
    assert_eq!(
        values(&mut pager, "SELECT value FROM t"),
        vec![
            Value::Integer(0),
            Value::Integer(99),
            Value::Integer(2),
            Value::Integer(10)
        ]
    );
    run(&mut pager, "DELETE FROM t WHERE value = 2");
    assert_eq!(
        values(&mut pager, "SELECT value FROM t"),
        vec![Value::Integer(0), Value::Integer(99), Value::Integer(10)]
    );
}

#[test]
fn dbstat_reports_btree_pages() {
    let mut pager = memory();
    run(&mut pager, "CREATE TABLE t(a)");
    run(&mut pager, "INSERT INTO t VALUES(1)");
    let rows = run(
        &mut pager,
        "SELECT name, pageno, pagetype, ncell, payload, unused, mx_payload, pgoffset, pgsize FROM dbstat ORDER BY pageno",
    )
    .rows;
    assert_eq!(
        rows,
        vec![
            vec![
                Value::Text("sqlite_schema".to_owned()),
                Value::Integer(1),
                Value::Text("leaf".to_owned()),
                Value::Integer(1),
                Value::Integer(31),
                Value::Integer(3953),
                Value::Integer(31),
                Value::Integer(0),
                Value::Integer(4096),
            ],
            vec![
                Value::Text("t".to_owned()),
                Value::Integer(2),
                Value::Text("leaf".to_owned()),
                Value::Integer(1),
                Value::Integer(2),
                Value::Integer(4082),
                Value::Integer(2),
                Value::Integer(4096),
                Value::Integer(4096),
            ],
        ]
    );
}

#[test]
fn sqlite_dbpage_exposes_pages() {
    let mut pager = memory();
    run(&mut pager, "CREATE TABLE t(a)");
    run(&mut pager, "INSERT INTO t VALUES(1)");
    let rows = run(
        &mut pager,
        "SELECT pgno, length(data), schema FROM sqlite_dbpage ORDER BY pgno",
    )
    .rows;
    assert_eq!(
        rows,
        vec![
            vec![
                Value::Integer(1),
                Value::Integer(4096),
                Value::Text("main".to_owned()),
            ],
            vec![
                Value::Integer(2),
                Value::Integer(4096),
                Value::Text("main".to_owned()),
            ],
        ]
    );
    let one = run(&mut pager, "SELECT pgno FROM sqlite_dbpage WHERE pgno = 2").rows;
    assert_eq!(one, vec![vec![Value::Integer(2)]]);
}

#[test]
fn tables_used_reports_statement_tables() {
    let mut pager = memory();
    run(&mut pager, "CREATE TABLE a(x)");
    run(&mut pager, "CREATE TABLE b(y)");
    let rows = run(
        &mut pager,
        "SELECT type, schema, name, wr FROM tables_used('SELECT * FROM a JOIN b')",
    )
    .rows;
    assert_eq!(
        rows,
        vec![
            vec![
                Value::Text("table".to_owned()),
                Value::Text("main".to_owned()),
                Value::Text("a".to_owned()),
                Value::Integer(0),
            ],
            vec![
                Value::Text("table".to_owned()),
                Value::Text("main".to_owned()),
                Value::Text("b".to_owned()),
                Value::Integer(0),
            ],
        ]
    );
    let rows = run(
        &mut pager,
        "SELECT name, wr FROM tables_used('INSERT INTO a VALUES(1)')",
    )
    .rows;
    assert_eq!(
        rows,
        vec![vec![Value::Text("a".to_owned()), Value::Integer(1)]]
    );
}

#[test]
fn json_each_hidden_column_pushdown() {
    let mut pager = memory();
    assert_eq!(
        values(
            &mut pager,
            "SELECT value FROM json_each WHERE json = '[1,2]'"
        ),
        vec![Value::Integer(1), Value::Integer(2)]
    );
    assert_eq!(
        values(
            &mut pager,
            "SELECT value FROM json_each WHERE json = '{\"a\":[7,8]}' AND root = '$.a'"
        ),
        vec![Value::Integer(7), Value::Integer(8)]
    );
}

#[test]
fn virtual_tables_can_be_renamed() {
    let mut pager = memory();
    run(&mut pager, "CREATE VIRTUAL TABLE t USING toy(3)");
    run(&mut pager, "INSERT INTO t(value) VALUES (10)");
    run(&mut pager, "ALTER TABLE t RENAME TO u");
    assert_eq!(
        values(&mut pager, "SELECT value FROM u"),
        vec![
            Value::Integer(0),
            Value::Integer(1),
            Value::Integer(2),
            Value::Integer(10)
        ]
    );
    let names = values(&mut pager, "SELECT name FROM sqlite_schema");
    assert_eq!(names, vec![Value::Text("u".to_owned())]);
}

#[test]
fn renaming_a_virtual_table_renames_its_shadows() {
    shadow::register();
    let mut pager = memory();
    run(&mut pager, "CREATE VIRTUAL TABLE s USING shadow_toy");
    run(&mut pager, "ALTER TABLE s RENAME TO s2");
    let names = values(&mut pager, "SELECT name FROM sqlite_schema ORDER BY name");
    assert_eq!(
        names,
        vec![
            Value::Text("s2".to_owned()),
            Value::Text("s2_data".to_owned()),
        ]
    );
}

#[test]
fn named_virtual_table_column_metadata() {
    let mut pager = memory();
    run(&mut pager, "CREATE VIRTUAL TABLE t USING toy(2)");
    let visible = run(&mut pager, "PRAGMA table_info(t)").rows;
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0][1], Value::Text("value".to_owned()));
    let all = run(&mut pager, "PRAGMA table_xinfo(t)").rows;
    assert_eq!(all.len(), 2);
    assert_eq!(all[1][1], Value::Text("arg".to_owned()));
    assert_eq!(all[1][6], Value::Integer(1));
}

fn run_program(program: &str, args: &[&str]) -> (bool, String, String) {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|error| panic!("failed to run {program}: {error}"));
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn run_cli(db: &Path, sql: &str) -> (bool, String, String) {
    let db_text = db.to_string_lossy().into_owned();
    run_program(env!("CARGO_BIN_EXE_rusty-sqlite"), &[&db_text, sql])
}

fn run_oracle(db: &Path, sql: &str) -> (bool, String, String) {
    let db_text = db.to_string_lossy().into_owned();
    run_program("no rust/sqlite3", &[&db_text, sql])
}

fn assert_same_as_oracle(db: &Path, sql: &str) {
    let (ours_ok, ours_out, ours_err) = run_cli(db, sql);
    let (oracle_ok, oracle_out, oracle_err) = run_oracle(db, sql);
    assert!(ours_ok, "{sql}: {ours_err}");
    assert!(oracle_ok, "{sql}: {oracle_err}");
    assert_eq!(ours_out, oracle_out, "{sql}");
}

fn assert_error_same_as_oracle(sql: &str, expected: &str) {
    let (ours_ok, _, ours_err) = run_cli(Path::new(":memory:"), sql);
    let (oracle_ok, _, oracle_err) = run_oracle(Path::new(":memory:"), sql);
    assert!(!ours_ok, "{sql} must fail");
    assert!(!oracle_ok, "{sql} must fail in the oracle");
    assert!(ours_err.contains(expected), "{sql}: {ours_err}");
    assert!(oracle_err.contains(expected), "{sql}: {oracle_err}");
    assert_eq!(
        ours_err.trim().rsplit(": ").next().unwrap_or_default(),
        oracle_err.trim().rsplit(": ").next().unwrap_or_default(),
        "{sql}"
    );
}

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("rusty-sqlite-vtab-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn shell_only_modules_are_registered_in_the_cli() {
    let (ours_ok, ours_out, ours_err) = run_cli(Path::new(":memory:"), "PRAGMA module_list;");
    assert!(ours_ok, "{ours_err}");
    let (oracle_ok, oracle_out, oracle_err) =
        run_oracle(Path::new(":memory:"), "PRAGMA module_list;");
    assert!(oracle_ok, "{oracle_err}");
    let ours: Vec<&str> = ours_out.lines().collect();
    let oracle: Vec<&str> = oracle_out.lines().collect();
    for module in [
        "sqlite_stmt",
        "bytecode",
        "fsdir",
        "zipfile",
        "completion",
        "rtree",
        "rtree_i32",
        "geopoly",
    ] {
        assert!(ours.contains(&module), "our module_list misses {module}");
        assert!(
            oracle.contains(&module),
            "oracle module_list misses {module}"
        );
    }
}

#[test]
fn module_table_info_matches_oracle() {
    for module in ["sqlite_stmt", "bytecode", "fsdir", "zipfile", "completion"] {
        for pragma in ["table_info", "table_xinfo"] {
            let query = format!("PRAGMA {pragma}({module});");
            assert_same_as_oracle(Path::new(":memory:"), &query);
        }
    }
}

#[test]
fn fsdir_matches_oracle() {
    let dir = temp_dir("fsdir");
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    std::fs::write(dir.join("a.txt"), b"hello").unwrap();
    std::fs::write(dir.join("empty"), b"").unwrap();
    std::fs::write(dir.join("sub/b.txt"), b"x").unwrap();
    let path = dir.to_string_lossy().into_owned();
    let query =
        format!("SELECT name, mode, mtime, quote(data), level FROM fsdir('{path}') ORDER BY name;");
    assert_same_as_oracle(Path::new(":memory:"), &query);
    let relative = format!(
        "SELECT name, level, quote(path), quote(dir) FROM fsdir('sub', '{path}') ORDER BY name;"
    );
    assert_same_as_oracle(Path::new(":memory:"), &relative);
    let level = format!("SELECT name, level FROM fsdir('{path}') WHERE level <= 2 ORDER BY name;");
    assert_same_as_oracle(Path::new(":memory:"), &level);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fsdir_error_messages_match_oracle() {
    assert_error_same_as_oracle(
        "SELECT * FROM fsdir(NULL);",
        "table function fsdir requires a non-NULL argument",
    );
    assert_error_same_as_oracle(
        "SELECT * FROM fsdir('/no/such/fsdir/path');",
        "cannot stat file: /no/such/fsdir/path",
    );
}

#[test]
fn completion_matches_oracle() {
    for query in [
        "SELECT candidate, prefix, quote(wholeline), phase FROM completion('sel');",
        "SELECT candidate, prefix, quote(wholeline), phase FROM completion('');",
        "SELECT candidate, prefix, quote(wholeline), phase FROM completion(NULL, 'SELECT * FROM at');",
        "SELECT count(*) FROM completion;",
        "SELECT phase, count(*) FROM completion GROUP BY phase ORDER BY phase;",
    ] {
        assert_same_as_oracle(Path::new(":memory:"), query);
    }

    let dir = temp_dir("completion");
    let db = dir.join("test.db");
    let setup = "CREATE TABLE atable(xyz INTEGER, second TEXT); \
                 CREATE VIEW v AS SELECT xyz FROM atable; \
                 CREATE INDEX idx_a ON atable(xyz);";
    let (ok, _, err) = run_cli(&db, setup);
    assert!(ok, "{err}");
    for query in [
        "SELECT candidate, phase FROM completion('at');",
        "SELECT candidate, phase FROM completion('xyz');",
        "SELECT candidate, phase FROM completion('');",
        "SELECT phase, count(*) FROM completion GROUP BY phase ORDER BY phase;",
    ] {
        assert_same_as_oracle(&db, query);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn push_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

/// Builds a small ZIP archive with a stored file, a directory and a deflated
/// file (`"hello world"` compressed raw DEFLATE is `cb 48 cd c9 c9 07 00`).
fn build_zip() -> Vec<u8> {
    struct Entry<'a> {
        name: &'a str,
        size: u32,
        compressed: &'a [u8],
        method: u16,
        mode: u32,
    }
    let deflated: [u8; 7] = [0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x07, 0x00];
    let entries = [
        Entry {
            name: "hello.txt",
            size: 11,
            compressed: b"hello world",
            method: 0,
            mode: 0o100_644,
        },
        Entry {
            name: "dir/",
            size: 0,
            compressed: b"",
            method: 0,
            mode: 0o040_755,
        },
        Entry {
            name: "dir/data.txt",
            size: 11,
            compressed: &deflated,
            method: 8,
            mode: 0o100_644,
        },
    ];
    let dos_time: u16 = (3 << 11) | (4 << 5) | (6 / 2);
    let dos_date: u16 = ((2020 - 1980) << 9) | (1 << 5) | 2;
    let mut out = Vec::new();
    let mut central = Vec::new();
    for entry in &entries {
        let offset = out.len() as u32;
        push_u32(&mut out, 0x0403_4b50);
        push_u16(&mut out, 20);
        push_u16(&mut out, 0);
        push_u16(&mut out, entry.method);
        push_u16(&mut out, dos_time);
        push_u16(&mut out, dos_date);
        push_u32(&mut out, 0);
        push_u32(&mut out, entry.compressed.len() as u32);
        push_u32(&mut out, entry.size);
        push_u16(&mut out, entry.name.len() as u16);
        push_u16(&mut out, 0);
        out.extend_from_slice(entry.name.as_bytes());
        out.extend_from_slice(entry.compressed);

        push_u32(&mut central, 0x0201_4b50);
        push_u16(&mut central, 0x031e);
        push_u16(&mut central, 20);
        push_u16(&mut central, 0);
        push_u16(&mut central, entry.method);
        push_u16(&mut central, dos_time);
        push_u16(&mut central, dos_date);
        push_u32(&mut central, 0);
        push_u32(&mut central, entry.compressed.len() as u32);
        push_u32(&mut central, entry.size);
        push_u16(&mut central, entry.name.len() as u16);
        push_u16(&mut central, 0);
        push_u16(&mut central, 0);
        push_u16(&mut central, 0);
        push_u16(&mut central, 0);
        push_u32(&mut central, entry.mode << 16);
        push_u32(&mut central, offset);
        central.extend_from_slice(entry.name.as_bytes());
    }
    let cd_offset = out.len() as u32;
    let cd_size = central.len() as u32;
    out.extend_from_slice(&central);
    push_u32(&mut out, 0x0605_4b50);
    push_u16(&mut out, 0);
    push_u16(&mut out, 0);
    push_u16(&mut out, entries.len() as u16);
    push_u16(&mut out, entries.len() as u16);
    push_u32(&mut out, cd_size);
    push_u32(&mut out, cd_offset);
    push_u16(&mut out, 0);
    out
}

#[test]
fn zipfile_matches_oracle() {
    let dir = temp_dir("zipfile");
    let zip = dir.join("test.zip");
    std::fs::write(&zip, build_zip()).unwrap();
    let zip_path = zip.to_string_lossy().into_owned();
    for query in [
        format!(
            "SELECT name, mode, mtime, sz, method, quote(rawdata), quote(data) \
             FROM zipfile('{zip_path}') ORDER BY name;"
        ),
        format!("SELECT name, length(data), method, z FROM zipfile('{zip_path}') ORDER BY name;"),
        format!(
            "SELECT typeof(name), typeof(mode), typeof(mtime), typeof(sz), \
                    typeof(rawdata), typeof(data), typeof(method), typeof(z) \
             FROM zipfile('{zip_path}') ORDER BY name;"
        ),
    ] {
        assert_same_as_oracle(Path::new(":memory:"), &query);
    }

    let create = format!(
        "CREATE VIRTUAL TABLE z USING zipfile('{zip_path}'); \
         SELECT name, sz FROM z ORDER BY name;"
    );
    let ours_db = dir.join("ours.db");
    let oracle_db = dir.join("oracle.db");
    let (ours_ok, ours_out, ours_err) = run_cli(&ours_db, &create);
    let (oracle_ok, oracle_out, oracle_err) = run_oracle(&oracle_db, &create);
    assert!(ours_ok, "{ours_err}");
    assert!(oracle_ok, "{oracle_err}");
    assert_eq!(ours_out, oracle_out);
    assert_same_as_oracle(&ours_db, "SELECT name, sz FROM z ORDER BY name;");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn zipfile_error_messages_match_oracle() {
    assert_error_same_as_oracle(
        "SELECT * FROM zipfile('/no/such/zipfile.zip');",
        "cannot open file: /no/such/zipfile.zip",
    );
    assert_error_same_as_oracle("SELECT * FROM zipfile(NULL);", "cannot open file:");
    assert_error_same_as_oracle(
        "SELECT * FROM zipfile(x'');",
        "cannot find end of central directory record",
    );
    assert_error_same_as_oracle(
        "SELECT * FROM zipfile;",
        "zipfile() function requires an argument",
    );
}
