//! Virtual tables: framework, `json_each`/`json_tree` and `generate_series`.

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
    assert!(names.contains(&Value::Text("generate_series".to_owned())));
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
