//! Differential tests against the reference SQLite CLI in `no rust/`.
//!
//! Each test creates a database with the official `sqlite3`, reads it with
//! our engine, and compares the rendered rows with SQLite's own output.

use std::{
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{
    error::Error,
    storage::{pager::Pager, record::Value, schema, table},
};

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
    let dir = std::env::temp_dir().join(format!("rusty-sqlite-{}-{name}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{name}.db"))
}

fn render(values: &[Value]) -> String {
    values
        .iter()
        .map(Value::to_cli_string)
        .collect::<Vec<_>>()
        .join("|")
}

#[test]
fn reads_rows_written_by_reference_sqlite() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("rows");
    let _ = fs::remove_file(&db);

    // A long text value forces overflow pages; 500 rows force interior pages.
    let long = "x".repeat(5000);
    sqlite3(
        &db,
        &format!(
            "CREATE TABLE t(a INTEGER, b TEXT, c REAL, d TEXT);\
             CREATE INDEX i_b ON t(b);\
             INSERT INTO t VALUES (1, 'hello', 1.5, '{long}'),\
                                (2, 'world', -2.25, NULL),\
                                (3, NULL, 2.5, 'tail');\
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 500)\
             INSERT INTO t(b) SELECT 'row ' || i FROM n;"
        ),
    );

    let mut pager = Pager::open(&db).unwrap();
    let entries = schema::load(&mut pager).unwrap();
    assert!(
        entries
            .iter()
            .any(|entry| entry.kind == "index" && entry.name == "i_b")
    );

    let entry = entries.iter().find(|entry| entry.name == "t").unwrap();
    assert_eq!(entry.kind, "table");
    assert!(entry.root_page > 1);

    let rows = table::scan(&mut pager, entry.root_page).unwrap();
    let ours = rows
        .iter()
        .map(|(_rowid, values)| render(values))
        .collect::<Vec<_>>()
        .join("\n");
    let expected = sqlite3(&db, "SELECT * FROM t ORDER BY rowid");
    assert_eq!(ours.trim_end(), expected.trim_end());

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn integer_primary_key_is_stored_as_null_in_the_record() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("rowid_alias");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "CREATE TABLE u(id INTEGER PRIMARY KEY, v TEXT);\
         INSERT INTO u(v) VALUES ('a'), ('b'), ('c');",
    );

    let mut pager = Pager::open(&db).unwrap();
    let entries = schema::load(&mut pager).unwrap();
    let entry = entries.iter().find(|entry| entry.name == "u").unwrap();
    let rows = table::scan(&mut pager, entry.root_page).unwrap();

    // The rowid carries the primary key; the column value is stored as NULL.
    assert_eq!(
        rows.iter().map(|(rowid, _)| *rowid).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert!(rows.iter().all(|(_, values)| values[0] == Value::Null));

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn integral_reals_are_stored_as_integers() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("real_affinity");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "CREATE TABLE r(x REAL); INSERT INTO r VALUES (2.0), (2.5);",
    );

    let mut pager = Pager::open(&db).unwrap();
    let entries = schema::load(&mut pager).unwrap();
    let entry = entries.iter().find(|entry| entry.name == "r").unwrap();
    let rows = table::scan(&mut pager, entry.root_page).unwrap();

    // SQLite stores 2.0 as an integer; REAL affinity is applied at query
    // time, which our engine does not model yet.
    assert_eq!(rows[0].1[0], Value::Integer(2));
    assert_eq!(rows[1].1[0], Value::Real(2.5));

    let _ = fs::remove_dir_all(db.parent().unwrap());
}

// --- schema and table-scan robustness --------------------------------------

/// Page size used by the handcrafted databases below.
const PAGE_SIZE: usize = 512;
/// Offset of the b-tree header on page 1, after the database header.
const SCHEMA_HEADER: usize = 100;

/// One value of a handcrafted `sqlite_schema` record.
#[derive(Clone, Debug)]
enum Field {
    Text(String),
    Integer(i64),
    Null,
    Real(f64),
}

fn text(value: &str) -> Field {
    Field::Text(value.to_owned())
}

/// SQLite's big-endian base-128 varint.
fn varint(mut value: u64) -> Vec<u8> {
    if value <= 0x7f {
        return vec![value as u8];
    }
    let mut groups = Vec::new();
    while value > 0 {
        groups.push((value & 0x7f) as u8);
        value >>= 7;
    }
    groups.reverse();
    let last = groups.len() - 1;
    for group in &mut groups[..last] {
        *group |= 0x80;
    }
    groups
}

/// Serial type and body bytes of one field.
fn serial(field: &Field) -> (u64, Vec<u8>) {
    match field {
        Field::Null => (0, Vec::new()),
        Field::Integer(0) => (8, Vec::new()),
        Field::Integer(1) => (9, Vec::new()),
        Field::Integer(value) => (6, value.to_be_bytes().to_vec()),
        Field::Real(value) => (7, value.to_bits().to_be_bytes().to_vec()),
        Field::Text(value) => (13 + 2 * value.len() as u64, value.as_bytes().to_vec()),
    }
}

/// Encodes a record; the header length must fit in one varint byte.
fn record(fields: &[Field]) -> Vec<u8> {
    let mut header = Vec::new();
    let mut body = Vec::new();
    for field in fields {
        let (serial_type, bytes) = serial(field);
        header.extend(varint(serial_type));
        body.extend(bytes);
    }
    let header_len = 1 + header.len();
    assert!(header_len < 0x80, "record header too large for this helper");
    let mut out = vec![header_len as u8];
    out.extend(header);
    out.extend(body);
    out
}

/// A table-leaf cell for `rowid` carrying `payload`.
fn leaf_cell(rowid: i64, payload: &[u8]) -> Vec<u8> {
    let mut cell = varint(payload.len() as u64);
    cell.extend(varint(rowid as u64));
    cell.extend(payload);
    cell
}

/// Writes a database whose page 1 is a schema table leaf with one cell per
/// payload, and whose remaining pages are zeroed.
fn write_schema_file(path: &Path, payloads: &[Vec<u8>], db_pages: u32) {
    let mut page = vec![0u8; PAGE_SIZE];
    page[..16].copy_from_slice(b"SQLite format 3\0");
    page[16..18].copy_from_slice(&(PAGE_SIZE as u16).to_be_bytes());
    page[18] = 1; // write version: rollback journal
    page[19] = 1; // read version: rollback journal
    page[21] = 64; // maximum embedded payload fraction
    page[22] = 32; // minimum embedded payload fraction
    page[23] = 32; // leaf payload fraction
    page[24..28].copy_from_slice(&1u32.to_be_bytes()); // change counter
    page[28..32].copy_from_slice(&db_pages.to_be_bytes()); // database size
    page[40..44].copy_from_slice(&1u32.to_be_bytes()); // schema cookie
    page[44..48].copy_from_slice(&4u32.to_be_bytes()); // schema format
    page[56..60].copy_from_slice(&1u32.to_be_bytes()); // UTF-8
    page[92..96].copy_from_slice(&1u32.to_be_bytes()); // version-valid-for
    page[96..100].copy_from_slice(&3_055_000u32.to_be_bytes()); // SQLite version

    const HEADER: usize = SCHEMA_HEADER;
    let pointer_base = HEADER + 8;
    let mut content = PAGE_SIZE;
    let mut pointers = Vec::new();
    for (index, payload) in payloads.iter().enumerate() {
        let cell = leaf_cell(index as i64 + 1, payload);
        content -= cell.len();
        page[content..content + cell.len()].copy_from_slice(&cell);
        pointers.push(content);
    }
    assert!(
        pointer_base + pointers.len() * 2 <= content,
        "handcrafted schema does not fit on one page"
    );
    page[HEADER] = 0x0d; // table b-tree leaf
    page[HEADER + 3..HEADER + 5].copy_from_slice(&(payloads.len() as u16).to_be_bytes());
    page[HEADER + 5..HEADER + 7].copy_from_slice(&(content as u16).to_be_bytes());
    for (index, pointer) in pointers.iter().enumerate() {
        page[pointer_base + index * 2..pointer_base + index * 2 + 2]
            .copy_from_slice(&(*pointer as u16).to_be_bytes());
    }

    let mut file = vec![0u8; PAGE_SIZE * db_pages as usize];
    file[..PAGE_SIZE].copy_from_slice(&page);
    fs::write(path, file).unwrap();
}

fn schema_row(kind: Field, name: Field, table_name: Field, root: Field, sql: Field) -> Vec<Field> {
    vec![kind, name, table_name, root, sql]
}

fn table_row(name: &str, root: i64) -> Vec<Field> {
    schema_row(
        text("table"),
        text(name),
        text(name),
        Field::Integer(root),
        text(&format!("CREATE TABLE {name}(a)")),
    )
}

fn open_handcrafted(name: &str, payloads: &[Vec<u8>], db_pages: u32) -> PathBuf {
    let db = temp_db(name);
    let _ = fs::remove_file(&db);
    write_schema_file(&db, payloads, db_pages);
    db
}

#[test]
fn an_empty_schema_loads_as_no_entries() {
    let db = open_handcrafted("empty_schema", &[], 1);
    let mut pager = Pager::open(&db).unwrap();
    assert!(schema::load(&mut pager).unwrap().is_empty());
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn a_handcrafted_schema_with_an_autoindex_loads() {
    let autoindex = schema_row(
        text("index"),
        text("sqlite_autoindex_t_1"),
        text("t"),
        Field::Integer(3),
        Field::Null,
    );
    let db = open_handcrafted(
        "handcrafted_schema",
        &[record(&table_row("t", 2)), record(&autoindex)],
        4,
    );
    let mut pager = Pager::open(&db).unwrap();
    let entries = schema::load(&mut pager).unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].kind, "table");
    assert_eq!(entries[0].root_page, 2);
    assert_eq!(entries[1].name, "sqlite_autoindex_t_1");
    assert_eq!(entries[1].sql, None);
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn hostile_schema_rows_are_rejected_with_an_error() {
    let view = |root: i64| {
        schema_row(
            text("view"),
            text("v"),
            text("v"),
            Field::Integer(root),
            text("CREATE VIEW v AS SELECT 1"),
        )
    };
    let mut no_sql = table_row("t", 2);
    no_sql[4] = Field::Null;
    let mut bad_sql = table_row("t", 2);
    bad_sql[4] = text("this is not SQL");
    let mut bad_kind = table_row("t", 2);
    bad_kind[0] = text("bogus");
    let mut null_name = table_row("t", 2);
    null_name[1] = Field::Null;
    let mut real_root = table_row("t", 2);
    real_root[3] = Field::Real(2.0);
    let mut empty_name = table_row("t", 2);
    empty_name[1] = text("");

    let cases: Vec<(&str, Vec<Vec<Field>>, u32)> = vec![
        ("root_zero", vec![table_row("t", 0)], 4),
        ("root_schema_page", vec![table_row("t", 1)], 4),
        ("root_past_end", vec![table_row("t", 9)], 4),
        ("root_negative", vec![table_row("t", -2)], 4),
        ("root_real", vec![real_root], 4),
        ("view_root", vec![view(2)], 4),
        ("bad_kind", vec![bad_kind], 4),
        ("no_sql", vec![no_sql], 4),
        ("bad_sql", vec![bad_sql], 4),
        ("null_name", vec![null_name], 4),
        ("empty_name", vec![empty_name], 4),
        ("too_few_columns", vec![vec![text("table"), text("t")]], 4),
        (
            "duplicate_name",
            vec![table_row("t", 2), table_row("T", 3)],
            4,
        ),
    ];
    for (name, rows, pages) in cases {
        let db = open_handcrafted(
            &format!("hostile_{name}"),
            &rows.iter().map(|row| record(row)).collect::<Vec<_>>(),
            pages,
        );
        let mut pager = Pager::open(&db).unwrap();
        let error = schema::load(&mut pager)
            .err()
            .unwrap_or_else(|| panic!("{name}: hostile schema was accepted"));
        assert!(
            matches!(error, Error::InvalidDatabase(_)),
            "{name}: unexpected error {error:?}"
        );
        let _ = fs::remove_dir_all(db.parent().unwrap());
    }
}

#[test]
fn a_trigger_may_share_a_table_name() {
    let trigger = schema_row(
        text("trigger"),
        text("t"),
        text("t"),
        Field::Integer(0),
        text("CREATE TRIGGER t AFTER INSERT ON t BEGIN SELECT 1; END"),
    );
    let db = open_handcrafted(
        "trigger_namespace",
        &[record(&table_row("t", 2)), record(&trigger)],
        4,
    );
    let mut pager = Pager::open(&db).unwrap();
    assert_eq!(schema::load(&mut pager).unwrap().len(), 2);
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn malformed_schema_records_are_rejected() {
    // A record header that claims more bytes than the payload has.
    let db = open_handcrafted("malformed_schema", &[vec![0x05]], 1);
    let mut pager = Pager::open(&db).unwrap();
    assert!(schema::load(&mut pager).is_err());
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn table_reads_reject_invalid_root_pages() {
    let db = open_handcrafted("table_roots", &[], 2);
    let mut pager = Pager::open(&db).unwrap();
    for root in [0u32, 3, u32::MAX] {
        assert!(table::scan(&mut pager, root).is_err(), "scan root {root}");
        assert!(
            table::scan_range(&mut pager, root, None, None).is_err(),
            "range root {root}"
        );
        assert!(
            table::lookup(&mut pager, root, 1).is_err(),
            "lookup root {root}"
        );
    }
    // Page 2 is inside the database but is not a b-tree page.
    assert!(table::scan(&mut pager, 2).is_err());
    // Page 1 is the schema b-tree, which is a readable empty table here.
    assert_eq!(table::scan(&mut pager, 1).unwrap(), Vec::new());
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn a_large_schema_matches_the_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("large_schema");
    let _ = fs::remove_file(&db);

    // Small pages, long names and long SQL force interior pages and
    // overflow pages in the schema b-tree.
    let mut script = String::from("PRAGMA page_size=512;");
    for i in 0..60 {
        let _ = write!(
            script,
            "CREATE TABLE table_with_a_long_name_{i:03} (id INTEGER, value TEXT DEFAULT 'default value {i}');\
             CREATE INDEX index_with_a_long_name_{i:03} ON table_with_a_long_name_{i:03} (value);\
             CREATE VIEW view_with_a_long_name_{i:03} AS SELECT id, value FROM table_with_a_long_name_{i:03};\
             CREATE TRIGGER trigger_with_a_long_name_{i:03} AFTER INSERT ON table_with_a_long_name_{i:03} BEGIN UPDATE table_with_a_long_name_{i:03} SET value = new.value WHERE id = new.id; END;\
             INSERT INTO table_with_a_long_name_{i:03} VALUES ({i}, 'value {i}');"
        );
    }
    sqlite3(&db, &script);

    let mut pager = Pager::open(&db).unwrap();
    let entries = schema::load(&mut pager).unwrap();
    let mut ours = entries
        .iter()
        .map(|entry| format!("{}|{}|{}", entry.kind, entry.name, entry.table_name))
        .collect::<Vec<_>>();
    ours.sort();
    let mut expected = sqlite3(&db, "SELECT type, name, tbl_name FROM sqlite_schema;")
        .lines()
        .map(ToOwned::to_owned)
        .collect::<Vec<_>>();
    expected.sort();
    assert_eq!(ours, expected, "schema entries differ from the oracle");

    for entry in entries.iter() {
        match entry.kind.as_str() {
            "table" | "index" => assert!(entry.root_page >= 2, "{entry:?}"),
            _ => assert_eq!(entry.root_page, 0, "{entry:?}"),
        }
    }

    let entry = entries
        .iter()
        .find(|entry| entry.name == "table_with_a_long_name_007")
        .unwrap();
    let rows = table::scan(&mut pager, entry.root_page).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1[0], Value::Integer(7));
    assert_eq!(rows[0].1[1], Value::Text("value 7".to_owned()));
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn table_scan_range_and_lookup_match_the_oracle() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let db = temp_db("table_ops");
    let _ = fs::remove_file(&db);
    sqlite3(
        &db,
        "PRAGMA page_size=512;\
         CREATE TABLE t(a INTEGER, b TEXT);\
         WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT x + 1 FROM c WHERE x < 400)\
           INSERT INTO t SELECT x, CASE WHEN x % 23 = 0 THEN hex(randomblob(600)) ELSE 'row ' || x END FROM c;\
         CREATE INDEX t_b ON t(b);",
    );

    let mut pager = Pager::open(&db).unwrap();
    let entries = schema::load(&mut pager).unwrap();
    let entry = entries.iter().find(|entry| entry.name == "t").unwrap();
    let root = entry.root_page;

    let render = |rows: &[(i64, Vec<Value>)]| {
        rows.iter()
            .map(|(rowid, values)| format!("{rowid}|{}", render(values)))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let oracle_rows = |sql: &str| {
        sqlite3(&db, sql)
            .lines()
            .map(|line| {
                // Prefix each oracle row with its rowid.
                let (rowid, rest) = line.split_once('|').unwrap();
                format!("{rowid}|{rest}")
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    let all = table::scan(&mut pager, root).unwrap();
    assert_eq!(
        render(&all).trim_end(),
        oracle_rows("SELECT rowid, a, b FROM t ORDER BY rowid")
    );

    let range = table::scan_range(&mut pager, root, Some(100), Some(200)).unwrap();
    assert_eq!(
        render(&range).trim_end(),
        oracle_rows("SELECT rowid, a, b FROM t WHERE rowid BETWEEN 100 AND 200 ORDER BY rowid")
    );

    let open_ended = table::scan_range(&mut pager, root, Some(390), None).unwrap();
    assert_eq!(
        render(&open_ended).trim_end(),
        oracle_rows("SELECT rowid, a, b FROM t WHERE rowid >= 390 ORDER BY rowid")
    );

    // An inverted range is empty without touching the tree.
    assert_eq!(
        table::scan_range(&mut pager, root, Some(200), Some(100)).unwrap(),
        Vec::new()
    );

    let found = table::lookup(&mut pager, root, 150).unwrap().unwrap();
    assert_eq!(found, all[149].1);
    assert!(table::lookup(&mut pager, root, 401).unwrap().is_none());

    // A table scan over an index b-tree is rejected, not misread.
    let index = entries.iter().find(|entry| entry.name == "t_b").unwrap();
    assert!(table::scan(&mut pager, index.root_page).is_err());
    let _ = fs::remove_dir_all(db.parent().unwrap());
}
