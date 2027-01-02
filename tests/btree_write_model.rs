//! Model-based tests for the b-tree write path.
//!
//! A deterministic xorshift PRNG drives random inserts, deletes and updates
//! through [`BtreeWriter`] on both table and index b-trees, mirroring every
//! operation in a [`BTreeMap`]. Between batches the cursors are drained and
//! compared cell by cell; when the reference `sqlite3` is available the file
//! is also checked with `PRAGMA integrity_check` and its rows are compared
//! with the model. The same runs cover 512-byte pages (many splits and
//! overflow chains), 4096-byte pages and the 65536-byte maximum.

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
};

use rusty_sqlite::{
    error::Error,
    exec::executor,
    storage::{
        btree::{IndexCursor, TableCursor},
        btree_write::{BtreeWriter, TreeKind},
        free,
        keyinfo::KeyInfo,
        pager::Pager,
        record::{self, Value},
        schema,
    },
};

const SQLITE3: &str = "no rust/sqlite3";
const BASE_SEED: u64 = 0x9e37_79b9_7f4a_7c15;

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
        "sqlite3 failed for {sql}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

/// Runs a long script through stdin, which avoids the platform's argument
/// length limit for bulk inserts.
fn sqlite3_stdin(db: &Path, sql: &str) -> String {
    let mut child = Command::new(SQLITE3)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to run the reference sqlite3");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(sql.as_bytes())
        .expect("failed to write SQL");
    let output = child
        .wait_with_output()
        .expect("failed to wait for sqlite3");
    assert!(
        output.status.success(),
        "sqlite3 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("sqlite3 output is not UTF-8")
}

/// Lowercase hexadecimal, for embedding a blob in SQL.
fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut out, "{byte:02x}").unwrap();
    }
    out
}

/// A small xorshift64 generator: deterministic and dependency free.
struct Rng(u64);

impl Rng {
    const fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x1234_5678_9abc_def0
        } else {
            seed
        })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next_u64() % bound
    }

    fn range(&mut self, low: i64, high: i64) -> i64 {
        let span = u64::try_from(high - low + 1).unwrap();
        low + i64::try_from(self.below(span)).unwrap()
    }
}

/// Removes its directory when dropped, including on a test failure.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        // Tests run in parallel, so even equal names must not share a path.
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let unique = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rusty-btree-write-{}-{unique}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A payload whose size is usually small but sometimes forces overflow pages.
fn random_payload(rng: &mut Rng, usable: u32, wild: bool) -> Vec<u8> {
    let usable = u64::from(usable);
    let len = if wild {
        match rng.below(100) {
            0..=59 => rng.below(101),
            60..=84 => 100 + rng.below(1401),
            85..=94 => 1500 + rng.below(4501),
            _ => 6000 + rng.below(14001),
        }
    } else {
        match rng.below(100) {
            0..=69 => rng.below(usable / 16 + 1),
            70..=89 => usable / 16 + rng.below(usable / 16 + 1),
            _ => {
                let min_local = ((usable - 12) * 32 / 255) - 23;
                let per_page = usable - 4;
                let first = (4097 - min_local).div_ceil(per_page);
                min_local + (first + rng.below(3)) * per_page
            }
        }
    };
    let mut payload = vec![0_u8; usize::try_from(len).unwrap()];
    for byte in &mut payload {
        *byte = (rng.next_u64() & 0xff) as u8;
    }
    payload
}

fn random_rowid(rng: &mut Rng, span: i64) -> i64 {
    if rng.below(10) == 0 {
        -rng.range(1, span)
    } else {
        rng.range(1, span)
    }
}

fn random_existing_key(rng: &mut Rng, model: &BTreeMap<i64, Vec<u8>>) -> i64 {
    let index = usize::try_from(rng.below(u64::try_from(model.len()).unwrap())).unwrap();
    *model.keys().nth(index).unwrap()
}

/// Root page of the schema entry named `name`.
fn schema_root(pager: &mut Pager, name: &str) -> u32 {
    schema::load(pager)
        .unwrap()
        .iter()
        .find(|entry| entry.name == name)
        .unwrap_or_else(|| panic!("{name} not found in sqlite_schema"))
        .root_page
}

/// Opens a fresh database with a real table (and optional index) created by
/// the reference engine, returning the table and index roots.
fn create_schema_db(db: &Path, page_size: u32, with_index: bool) -> (u32, Option<u32>) {
    let index = if with_index {
        "CREATE INDEX ib ON t(b);"
    } else {
        ""
    };
    sqlite3(
        db,
        &format!("PRAGMA page_size = {page_size}; CREATE TABLE t(b BLOB); {index}"),
    );
    let mut pager = Pager::open_rw(db).unwrap();
    assert_eq!(pager.header().page_size, page_size);
    let table = schema_root(&mut pager, "t");
    let index = with_index.then(|| schema_root(&mut pager, "ib"));
    (table, index)
}

/// Opens a standalone tree when no reference engine is available.
fn create_standalone_db(db: &Path, page_size: u32, kind: TreeKind) -> u32 {
    let mut pager = Pager::open_or_create_with(db, page_size, 0).unwrap();
    let root = rusty_sqlite::storage::btree_write::create_empty_tree(&mut pager, kind).unwrap();
    pager.set_user_version(root).unwrap();
    pager.commit().unwrap();
    root
}

/// Compares the table cursor and, when possible, the reference engine's view
/// of the database with the model.
fn check_table(
    pager: &mut Pager,
    root: u32,
    model: &BTreeMap<i64, Vec<u8>>,
    db: Option<&Path>,
    seed: u64,
    step: usize,
) {
    let mut actual = Vec::new();
    {
        let mut cursor = TableCursor::new(pager, root).unwrap();
        while let Some(row) = cursor.next_row() {
            actual.push(row.unwrap());
        }
    }
    let expected: Vec<(i64, Vec<u8>)> = model
        .iter()
        .map(|(&rowid, blob)| (rowid, record::encode(&[Value::Blob(blob.clone())])))
        .collect();
    assert_eq!(
        actual, expected,
        "seed {seed:#018x} step {step}: table cursor contents differ from the model"
    );

    if let Some(db) = db {
        assert_eq!(
            sqlite3(db, "PRAGMA integrity_check;").trim(),
            "ok",
            "seed {seed:#018x} step {step}: reference integrity check failed"
        );
        let mut expected_rows = String::new();
        for (&rowid, payload) in model {
            writeln!(expected_rows, "{rowid}|{}", payload.len()).unwrap();
        }
        assert_eq!(
            sqlite3(db, "SELECT rowid, length(b) FROM t ORDER BY rowid;"),
            expected_rows,
            "seed {seed:#018x} step {step}: reference rows differ from the model"
        );
    }
}

#[test]
fn in_place_updates_search_signed_rowids_across_leaves() {
    let dir = TempDir::new("in-place-search");
    let db = dir.0.join("test.db");
    let has_oracle = oracle_available();
    let root = if has_oracle {
        create_schema_db(&db, 4096, false).0
    } else {
        create_standalone_db(&db, 4096, TreeKind::Table)
    };
    let mut pager = Pager::open_rw(&db).unwrap();
    let mut model = BTreeMap::new();
    let mut ids: Vec<i64> = (-400..=400).map(|id| id * 2).collect();
    ids.extend([i64::MIN, i64::MAX]);
    ids.sort_unstable();
    for &id in &ids {
        let blob = vec![1; 16];
        BtreeWriter::table(&mut pager, root)
            .insert_row(id, &record::encode(&[Value::Blob(blob.clone())]))
            .unwrap();
        model.insert(id, blob);
    }
    let large = vec![7; 10_000];
    BtreeWriter::table(&mut pager, root)
        .insert_row(1, &record::encode(&[Value::Blob(large.clone())]))
        .unwrap();
    model.insert(1, large);
    pager.commit().unwrap();

    // Alternate distant leaves so hints are both hit and missed.
    let mut order = Vec::new();
    for i in 0..ids.len().div_ceil(2) {
        order.push(ids[i]);
        let opposite = ids.len() - 1 - i;
        if opposite != i {
            order.push(ids[opposite]);
        }
    }
    for mode in 0..3 {
        let blob = vec![mode + 2; 16];
        let payload = record::encode(&[Value::Blob(blob.clone())]);
        let mut hint = None;
        let mut valid = false;
        let mut dirty = false;
        let mut page = Vec::new();
        let update_order = if mode == 2 { &ids } else { &order };
        for &id in update_order {
            let mut writer = BtreeWriter::table(&mut pager, root);
            let updated = match mode {
                0 => writer.update_row_in_place(id, &payload),
                1 => writer.update_row_in_place_with_hint(id, &payload, &mut hint),
                _ => writer.update_row_in_place_with_hint_buf(
                    id, &payload, &mut hint, &mut valid, &mut dirty, &mut page,
                ),
            }
            .unwrap();
            assert!(updated, "mode {mode}, rowid {id}");
            model.insert(id, blob.clone());
        }
        BtreeWriter::flush_deferred_append_hint_page(
            &mut pager, &hint, valid, &mut dirty, &page,
        )
        .unwrap();
        let mut writer = BtreeWriter::table(&mut pager, root);
        assert!(!writer.update_row_in_place(3, &payload).unwrap());
        assert!(!writer.update_row_in_place(1, &payload).unwrap());
        assert!(!writer.update_row_in_place(0, &[1, 2, 3]).unwrap());
        pager.commit().unwrap();
        check_table(
            &mut pager,
            root,
            &model,
            has_oracle.then_some(db.as_path()),
            0,
            usize::from(mode),
        );
    }
}

#[test]
fn hinted_bulk_deletes_match_model_with_overflow_and_splits() {
    for page_size in [512, 4096] {
        let dir = TempDir::new("hinted-delete");
        let db = dir.0.join("test.db");
        let has_oracle = oracle_available();
        let root = if has_oracle {
            create_schema_db(&db, page_size, false).0
        } else {
            create_standalone_db(&db, page_size, TreeKind::Table)
        };
        let mut pager = Pager::open_rw(&db).unwrap();
        let mut model = BTreeMap::new();
        let mut ids: Vec<i64> = (-100..=100).map(|id| id * 2).collect();
        ids.extend([i64::MIN, i64::MAX]);
        ids.sort_unstable();
        for &id in &ids {
            let len = if id % 19 == 0 {
                1800
            } else {
                (id.unsigned_abs() % 41 + 1) as usize
            };
            let blob = vec![id as u8; len];
            BtreeWriter::table(&mut pager, root)
                .insert_row(id, &record::encode(&[Value::Blob(blob.clone())]))
                .unwrap();
            model.insert(id, blob);
        }
        pager.commit().unwrap();
        for pass in 0..2 {
            let mut hint = None;
            let mut valid = false;
            let mut dirty = false;
            let mut page = Vec::new();
            for (index, &id) in ids.iter().enumerate() {
                if index % 2 != pass {
                    continue;
                }
                assert!(
                    BtreeWriter::table(&mut pager, root)
                        .delete_row_with_hint_buf(
                            id, &mut hint, &mut valid, &mut dirty, &mut page,
                        )
                        .unwrap(),
                    "page size {page_size}, rowid {id}"
                );
                model.remove(&id);
            }
            BtreeWriter::flush_deferred_append_hint_page(
                &mut pager, &hint, valid, &mut dirty, &page,
            )
            .unwrap();
            pager.commit().unwrap();
            check_table(
                &mut pager, root, &model, has_oracle.then_some(db.as_path()), 0, pass,
            );
        }
    }
}

/// Sorted model entries of an index over `(b, rowid)`, in BINARY order.
fn sorted_index_entries(model: &BTreeMap<i64, Vec<u8>>) -> Vec<Vec<Value>> {
    let mut entries: Vec<Vec<Value>> = model
        .iter()
        .map(|(&rowid, payload)| vec![Value::Blob(payload.clone()), Value::Integer(rowid)])
        .collect();
    let key_info = KeyInfo::empty();
    entries.sort_by(|left, right| key_info.compare_values(left, right));
    entries
}

fn check_index(
    pager: &mut Pager,
    root: u32,
    model: &BTreeMap<i64, Vec<u8>>,
    db: Option<&Path>,
    seed: u64,
    step: usize,
) {
    let expected = sorted_index_entries(model);
    let mut actual = Vec::new();
    {
        let mut cursor =
            IndexCursor::seek_with_key_info(pager, root, &[], &KeyInfo::empty()).unwrap();
        while let Some(row) = cursor.next_row() {
            actual.push(record::parse(&row.unwrap()).unwrap());
        }
    }
    assert_eq!(
        actual, expected,
        "seed {seed:#018x} step {step}: index cursor contents differ from the model"
    );

    if let Some(db) = db {
        assert_eq!(
            sqlite3(db, "PRAGMA integrity_check;").trim(),
            "ok",
            "seed {seed:#018x} step {step}: reference integrity check failed for the index"
        );
        let mut expected_rows = String::new();
        for (&rowid, payload) in model {
            writeln!(expected_rows, "{rowid}|{}", payload.len()).unwrap();
        }
        assert_eq!(
            sqlite3(db, "SELECT rowid, length(b) FROM t ORDER BY rowid;"),
            expected_rows,
            "seed {seed:#018x} step {step}: reference rows differ from the model"
        );
    }
}

/// Applies one random operation to a table b-tree and its model.
#[allow(clippy::too_many_arguments)]
fn table_operation(
    pager: &mut Pager,
    root: u32,
    model: &mut BTreeMap<i64, Vec<u8>>,
    rng: &mut Rng,
    span: i64,
    usable: u32,
    wild: bool,
    seed: u64,
    step: usize,
) {
    let op = rng.below(100);
    let mut writer = BtreeWriter::table(pager, root);
    match op {
        0..=39 => {
            let rowid = random_rowid(rng, span);
            let blob = random_payload(rng, usable, wild);
            let payload = record::encode(&[Value::Blob(blob.clone())]);
            match writer.insert_row(rowid, &payload) {
                Ok(()) => {
                    assert!(
                        model.insert(rowid, blob).is_none(),
                        "seed {seed:#018x} step {step}: insert of {rowid} succeeded twice"
                    );
                }
                Err(Error::Constraint(_)) => {
                    assert!(model.contains_key(&rowid));
                }
                Err(err) => panic!("seed {seed:#018x} step {step}: insert failed: {err:?}"),
            }
        }
        40..=59 => {
            let rowid = if model.is_empty() || rng.below(2) == 0 {
                random_rowid(rng, span)
            } else {
                random_existing_key(rng, model)
            };
            let existed = writer.delete_row(rowid).unwrap();
            assert_eq!(existed, model.remove(&rowid).is_some());
        }
        60..=79 => {
            if model.is_empty() {
                let rowid = random_rowid(rng, span);
                let blob = random_payload(rng, usable, wild);
                let payload = record::encode(&[Value::Blob(blob.clone())]);
                writer.insert_row(rowid, &payload).unwrap();
                model.insert(rowid, blob);
            } else {
                let rowid = random_existing_key(rng, model);
                let blob = random_payload(rng, usable, wild);
                let payload = record::encode(&[Value::Blob(blob.clone())]);
                assert!(writer.delete_row(rowid).unwrap());
                model.remove(&rowid);
                writer.insert_row(rowid, &payload).unwrap();
                model.insert(rowid, blob);
            }
        }
        80..=94 => {
            if let Some(&rowid) = model.keys().next() {
                let blob = random_payload(rng, usable, wild);
                let payload = record::encode(&[Value::Blob(blob)]);
                let result = writer.insert_row(rowid, &payload);
                assert!(matches!(result, Err(Error::Constraint(_))));
            }
        }
        _ => {
            let rowid = random_rowid(rng, span);
            let blob = random_payload(rng, usable, wild);
            let payload = record::encode(&[Value::Blob(blob.clone())]);
            match writer.insert_row(rowid, &payload) {
                Ok(()) => {
                    model.insert(rowid, blob);
                }
                Err(Error::Constraint(_)) => {
                    assert!(model.contains_key(&rowid));
                }
                Err(err) => panic!("seed {seed:#018x} step {step}: large insert failed: {err:?}"),
            }
        }
    }
}

/// Applies one random operation to a table and its index, mirroring it in the
/// model.
#[allow(clippy::too_many_arguments)]
fn index_operation(
    pager: &mut Pager,
    table_root: u32,
    index_root: u32,
    model: &mut BTreeMap<i64, Vec<u8>>,
    rng: &mut Rng,
    span: i64,
    usable: u32,
    wild: bool,
) {
    let op = rng.below(100);
    if op < 45 || model.is_empty() {
        let rowid = random_rowid(rng, span);
        if model.contains_key(&rowid) {
            return;
        }
        let payload = random_payload(rng, usable, wild);
        let table_payload = record::encode(&[Value::Blob(payload.clone())]);
        let index_payload = record::encode(&[Value::Blob(payload.clone()), Value::Integer(rowid)]);
        BtreeWriter::table(pager, table_root)
            .insert_row(rowid, &table_payload)
            .unwrap();
        BtreeWriter::index(pager, index_root)
            .insert_entry(&index_payload)
            .unwrap();
        model.insert(rowid, payload);
    } else if op < 80 {
        let rowid = random_existing_key(rng, model);
        let payload = model.remove(&rowid).unwrap();
        let index_payload = record::encode(&[Value::Blob(payload), Value::Integer(rowid)]);
        assert!(
            BtreeWriter::table(pager, table_root)
                .delete_row(rowid)
                .unwrap()
        );
        assert!(
            BtreeWriter::index(pager, index_root)
                .delete_entry(&index_payload)
                .unwrap()
        );
    } else {
        let rowid = random_existing_key(rng, model);
        let old = model.remove(&rowid).unwrap();
        let old_index = record::encode(&[Value::Blob(old), Value::Integer(rowid)]);
        assert!(
            BtreeWriter::table(pager, table_root)
                .delete_row(rowid)
                .unwrap()
        );
        assert!(
            BtreeWriter::index(pager, index_root)
                .delete_entry(&old_index)
                .unwrap()
        );
        let payload = random_payload(rng, usable, wild);
        let table_payload = record::encode(&[Value::Blob(payload.clone())]);
        let index_payload = record::encode(&[Value::Blob(payload.clone()), Value::Integer(rowid)]);
        BtreeWriter::table(pager, table_root)
            .insert_row(rowid, &table_payload)
            .unwrap();
        BtreeWriter::index(pager, index_root)
            .insert_entry(&index_payload)
            .unwrap();
        model.insert(rowid, payload);
    }
}

fn run_table_model(page_size: u32, seed: u64, operations: usize, batch: usize, wild: bool) {
    let dir = TempDir::new(&format!("table-{page_size}-{seed:x}"));
    let db = dir.0.join("model.db");
    let oracle = oracle_available();
    let root = if oracle {
        create_schema_db(&db, page_size, false).0
    } else {
        create_standalone_db(&db, page_size, TreeKind::Table)
    };

    let mut rng = Rng::new(seed);
    let mut model = BTreeMap::new();
    let mut pager = Pager::open_rw(&db).unwrap();
    for step in 0..operations {
        table_operation(
            &mut pager, root, &mut model, &mut rng, 250, page_size, wild, seed, step,
        );
        if (step + 1) % batch == 0 {
            pager.commit().unwrap();
            check_table(
                &mut pager,
                root,
                &model,
                oracle.then_some(db.as_path()),
                seed,
                step,
            );
        }
    }
    pager.commit().unwrap();
    check_table(
        &mut pager,
        root,
        &model,
        oracle.then_some(db.as_path()),
        seed,
        operations,
    );
}

fn run_index_model(page_size: u32, seed: u64, operations: usize, batch: usize, wild: bool) {
    let dir = TempDir::new(&format!("index-{page_size}-{seed:x}"));
    let db = dir.0.join("model.db");
    let oracle = oracle_available();
    let (table_root, index_root) = if oracle {
        let (table, index) = create_schema_db(&db, page_size, true);
        (table, index.unwrap())
    } else {
        (
            create_standalone_db(&db, page_size, TreeKind::Table),
            create_standalone_db(&db, page_size, TreeKind::Index),
        )
    };

    let mut rng = Rng::new(seed);
    let mut model = BTreeMap::new();
    let mut pager = Pager::open_rw(&db).unwrap();
    for step in 0..operations {
        index_operation(
            &mut pager, table_root, index_root, &mut model, &mut rng, 250, page_size, wild,
        );
        if (step + 1) % batch == 0 {
            pager.commit().unwrap();
            check_table(
                &mut pager,
                table_root,
                &model,
                oracle.then_some(db.as_path()),
                seed,
                step,
            );
            check_index(
                &mut pager,
                index_root,
                &model,
                oracle.then_some(db.as_path()),
                seed,
                step,
            );
        }
    }
    pager.commit().unwrap();
    check_table(
        &mut pager,
        table_root,
        &model,
        oracle.then_some(db.as_path()),
        seed,
        operations,
    );
    check_index(
        &mut pager,
        index_root,
        &model,
        oracle.then_some(db.as_path()),
        seed,
        operations,
    );
}

#[test]
fn table_writes_match_btreemap_across_page_sizes() {
    for page_size in [512, 4096, 65536] {
        for index in 0..3_u64 {
            let seed = BASE_SEED ^ index.wrapping_mul(0xdead_beef_1234_5678);
            run_table_model(page_size, seed, 260, 26, true);
        }
    }
}

#[test]
fn table_writes_match_btreemap_without_wild_payloads() {
    for page_size in [512, 4096] {
        for index in 0..3_u64 {
            let seed = BASE_SEED ^ index.wrapping_mul(0xa5a5_5a5a_1234_9876);
            run_table_model(page_size, seed, 300, 30, false);
        }
    }
}

#[test]
fn index_writes_match_sorted_model_across_page_sizes() {
    for page_size in [512, 4096, 65536] {
        for index in 0..3_u64 {
            let seed = BASE_SEED ^ index.wrapping_mul(0x1234_9876_dead_beef);
            run_index_model(page_size, seed, 220, 22, true);
        }
    }
}

#[test]
fn index_writes_match_sorted_model_without_wild_payloads() {
    for page_size in [512, 4096] {
        for index in 0..2_u64 {
            let seed = BASE_SEED ^ index.wrapping_mul(0x5555_aaaa_1111_2222);
            run_index_model(page_size, seed, 260, 26, false);
        }
    }
}

/// Reports how our page count compares with the reference engine for the same
/// random insert workload. The bound is intentionally loose: it catches a
/// split strategy that stops packing pages at all.
#[test]
fn random_inserts_do_not_waste_pages() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    for page_size in [512, 4096] {
        let dir = TempDir::new(&format!("pages-{page_size}"));
        let our_db = dir.0.join("ours.db");
        let reference_db = dir.0.join("reference.db");
        let root = create_schema_db(&our_db, page_size, false).0;

        let mut rng = Rng::new(BASE_SEED ^ u64::from(page_size));
        let mut rows = Vec::new();
        let mut model = BTreeMap::new();
        for _ in 0..1200 {
            let rowid = random_rowid(&mut rng, 20_000);
            if model.contains_key(&rowid) {
                continue;
            }
            let payload = random_payload(&mut rng, page_size, false);
            rows.push((rowid, payload.clone()));
            model.insert(rowid, payload);
        }
        {
            let mut pager = Pager::open_rw(&our_db).unwrap();
            for (rowid, payload) in &rows {
                let encoded = record::encode(&[Value::Blob(payload.clone())]);
                BtreeWriter::table(&mut pager, root)
                    .insert_row(*rowid, &encoded)
                    .unwrap();
            }
            pager.commit().unwrap();
        }
        let values: Vec<String> = rows
            .iter()
            .map(|(rowid, payload)| {
                let encoded = record::encode(&[Value::Blob(payload.clone())]);
                format!("({rowid}, x'{}')", hex(&encoded))
            })
            .collect();
        sqlite3_stdin(
            &reference_db,
            &format!(
                "PRAGMA page_size = {page_size};\
                 CREATE TABLE t(b BLOB);\
                 INSERT INTO t(rowid, b) VALUES {};",
                values.join(",")
            ),
        );

        let reference_pages: u64 = sqlite3(&reference_db, "PRAGMA page_count;")
            .trim()
            .parse()
            .unwrap();
        let our_pages: u64 = sqlite3(&our_db, "PRAGMA page_count;")
            .trim()
            .parse()
            .unwrap();
        eprintln!("page size {page_size}: sqlite {reference_pages} pages, ours {our_pages} pages");
        assert_eq!(sqlite3(&our_db, "PRAGMA integrity_check;").trim(), "ok");
        assert_eq!(
            sqlite3(&our_db, "SELECT count(*) FROM t;").trim(),
            model.len().to_string()
        );
        assert!(
            our_pages <= reference_pages * 2,
            "page size {page_size}: ours {our_pages} pages vs sqlite {reference_pages}"
        );
    }
}

/// Walks the freelist and asserts that no page appears twice and that the
/// header count matches the entries found.
fn assert_freelist_has_no_duplicates(pager: &mut Pager) {
    let mut seen = std::collections::HashSet::new();
    let mut trunk = pager.header().freelist_trunk;
    let mut total = 0;
    while trunk != 0 {
        assert!(seen.insert(trunk), "freelist trunk {trunk} appears twice");
        total += 1;
        let page = pager.read_page(trunk).unwrap();
        let next = u32::from_be_bytes([page[0], page[1], page[2], page[3]]);
        let count = u32::from_be_bytes([page[4], page[5], page[6], page[7]]);
        for index in 0..count as usize {
            let at = 8 + index * 4;
            let leaf = u32::from_be_bytes([page[at], page[at + 1], page[at + 2], page[at + 3]]);
            assert!(seen.insert(leaf), "freelist page {leaf} appears twice");
            total += 1;
        }
        trunk = next;
    }
    assert_eq!(total, pager.header().freelist_pages);
}

/// Regression test for a double free after deletes.
///
/// Rows with overflow payloads are inserted into a table and its index, half
/// of them are deleted, and the remaining trees are then freed as a `DROP`
/// would. Every page must be released exactly once: the duplicate guard in
/// `free` (and the pager's own freelist) turns a second release into an error.
#[test]
fn deletes_and_drops_release_each_page_once() {
    for page_size in [512, 4096] {
        let dir = TempDir::new(&format!("free-once-{page_size}"));
        let db = dir.0.join("model.db");
        let oracle = oracle_available();
        let (table_root, index_root) = if oracle {
            let (table, index) = create_schema_db(&db, page_size, true);
            (table, index.unwrap())
        } else {
            (
                create_standalone_db(&db, page_size, TreeKind::Table),
                create_standalone_db(&db, page_size, TreeKind::Index),
            )
        };

        let mut rng = Rng::new(BASE_SEED ^ u64::from(page_size));
        let mut model = BTreeMap::new();
        let mut pager = Pager::open_rw(&db).unwrap();
        for rowid in 1..=240_i64 {
            let len = match rng.below(6) {
                0 => 4000 + rng.below(2000) as usize,
                1 => 600 + rng.below(600) as usize,
                _ => rng.below(80) as usize,
            };
            let mut blob = vec![0_u8; len];
            for byte in &mut blob {
                *byte = (rng.next_u64() & 0xff) as u8;
            }
            let table_payload = record::encode(&[Value::Blob(blob.clone())]);
            BtreeWriter::table(&mut pager, table_root)
                .insert_row(rowid, &table_payload)
                .unwrap();
            if oracle {
                let index_payload =
                    record::encode(&[Value::Blob(blob.clone()), Value::Integer(rowid)]);
                BtreeWriter::index(&mut pager, index_root)
                    .insert_entry(&index_payload)
                    .unwrap();
            }
            model.insert(rowid, blob);
        }
        pager.commit().unwrap();

        // Delete every other row in a scattered order: leaves empty and
        // interior pages collapse, which is where a page can be freed twice.
        let mut order: Vec<i64> = model.keys().copied().collect();
        for index in (1..order.len()).rev() {
            let swap = usize::try_from(rng.below(index as u64 + 1)).unwrap();
            order.swap(index, swap);
        }
        for rowid in &order {
            if rowid % 2 != 0 {
                continue;
            }
            let blob = model.remove(rowid).unwrap();
            assert!(
                BtreeWriter::table(&mut pager, table_root)
                    .delete_row(*rowid)
                    .unwrap()
            );
            if oracle {
                let index_payload = record::encode(&[Value::Blob(blob), Value::Integer(*rowid)]);
                assert!(
                    BtreeWriter::index(&mut pager, index_root)
                        .delete_entry(&index_payload)
                        .unwrap()
                );
            }
        }
        pager.commit().unwrap();
        assert_freelist_has_no_duplicates(&mut pager);

        // Dropping the remaining trees must not find any of their pages on
        // the freelist, which is what a double free would have put there.
        free::free_tree(&mut pager, table_root).unwrap();
        if oracle {
            free::free_tree(&mut pager, index_root).unwrap();
        }
        pager.commit().unwrap();
    }
}

/// Deleting every row one by one empties leaves and collapses interiors
/// repeatedly; each page must still be released exactly once.
#[test]
fn deleting_every_row_releases_each_page_once() {
    for page_size in [512, 4096] {
        let dir = TempDir::new(&format!("delete-all-{page_size}"));
        let db = dir.0.join("model.db");
        let oracle = oracle_available();
        let (table_root, index_root) = if oracle {
            let (table, index) = create_schema_db(&db, page_size, true);
            (table, index.unwrap())
        } else {
            (
                create_standalone_db(&db, page_size, TreeKind::Table),
                create_standalone_db(&db, page_size, TreeKind::Index),
            )
        };

        let mut rng = Rng::new(BASE_SEED ^ u64::from(page_size));
        let mut model = BTreeMap::new();
        let mut pager = Pager::open_rw(&db).unwrap();
        for rowid in 1..=200_i64 {
            let len = match rng.below(6) {
                0 => 3000 + rng.below(3000) as usize,
                1 => 300 + rng.below(300) as usize,
                _ => rng.below(60) as usize,
            };
            let mut blob = vec![0_u8; len];
            for byte in &mut blob {
                *byte = (rng.next_u64() & 0xff) as u8;
            }
            let table_payload = record::encode(&[Value::Blob(blob.clone())]);
            BtreeWriter::table(&mut pager, table_root)
                .insert_row(rowid, &table_payload)
                .unwrap();
            if oracle {
                let index_payload =
                    record::encode(&[Value::Blob(blob.clone()), Value::Integer(rowid)]);
                BtreeWriter::index(&mut pager, index_root)
                    .insert_entry(&index_payload)
                    .unwrap();
            }
            model.insert(rowid, blob);
        }
        pager.commit().unwrap();

        let mut order: Vec<i64> = model.keys().copied().collect();
        for index in (1..order.len()).rev() {
            let swap = usize::try_from(rng.below(index as u64 + 1)).unwrap();
            order.swap(index, swap);
        }
        for rowid in order {
            let blob = model.remove(&rowid).unwrap();
            assert!(
                BtreeWriter::table(&mut pager, table_root)
                    .delete_row(rowid)
                    .unwrap()
            );
            if oracle {
                let index_payload = record::encode(&[Value::Blob(blob), Value::Integer(rowid)]);
                assert!(
                    BtreeWriter::index(&mut pager, index_root)
                        .delete_entry(&index_payload)
                        .unwrap()
                );
            }
        }
        pager.commit().unwrap();
        assert_freelist_has_no_duplicates(&mut pager);

        let mut cursor = TableCursor::new(&mut pager, table_root).unwrap();
        assert!(cursor.next_row().is_none(), "the table should be empty");
        if oracle {
            let mut cursor = IndexCursor::seek(&mut pager, index_root, &[]).unwrap();
            assert!(cursor.next_row().is_none(), "the index should be empty");
        }
    }
}

/// A plain `DELETE` through the executor must keep the freelist consistent.
#[test]
fn a_plain_delete_keeps_the_freelist_consistent() {
    if !oracle_available() {
        eprintln!("skipping: reference sqlite3 not found at {SQLITE3}");
        return;
    }
    let dir = TempDir::new("plain-delete");
    let db = dir.0.join("model.db");
    sqlite3(
        &db,
        "PRAGMA page_size = 512;\
         CREATE TABLE t(id INTEGER PRIMARY KEY, b BLOB);\
         CREATE INDEX ib ON t(b);\
         WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT x + 1 FROM c WHERE x < 400)\
         INSERT INTO t SELECT x, zeroblob((x * 37) % 3000) FROM c;",
    );

    {
        let mut pager = Pager::open_rw(&db).unwrap();
        executor::execute(&mut pager, "DELETE FROM t WHERE id % 3 = 0").unwrap();
        executor::execute(&mut pager, "DELETE FROM t WHERE id % 2 = 0").unwrap();
        pager.commit().unwrap();
    }

    assert_eq!(sqlite3(&db, "PRAGMA integrity_check;").trim(), "ok");
    assert_eq!(sqlite3(&db, "SELECT count(*) FROM t;").trim(), "133");
}
