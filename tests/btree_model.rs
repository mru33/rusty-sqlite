//! Model-based tests for the b-tree storage layer.
//!
//! A deterministic xorshift PRNG drives random inserts, deletes, updates and
//! duplicate inserts against both a real table b-tree and a
//! [`BTreeMap`]. After every batch the cursor is drained and compared cell by
//! cell, which localizes a storage bug to a single operation and seed.

use std::{
    cmp::Ordering,
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use rusty_sqlite::{
    error::Error,
    storage::{
        btree::{IndexCursor, TableCursor, max_rowid},
        btree_write::{BtreeWriter, TreeKind, create_empty_tree},
        keyinfo::{KeyField, KeyInfo},
        pager::Pager,
        record::{self, Collation, Value},
    },
};

/// Base seed; each run derives its own so a failure prints a reproducible one.
const BASE_SEED: u64 = 0x9e37_79b9_7f4a_7c15;

/// A small xorshift64 generator: deterministic and dependency free.
struct Rng(u64);

impl Rng {
    const fn new(seed: u64) -> Self {
        // xorshift64 is stuck at zero, so never seed it with zero.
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

    /// Uniform value in `0..bound` (`bound` must be positive).
    fn below(&mut self, bound: u64) -> u64 {
        self.next_u64() % bound
    }

    /// Uniform value in `low..=high`.
    fn range(&mut self, low: i64, high: i64) -> i64 {
        let span = u64::try_from(high - low + 1).unwrap();
        low + i64::try_from(self.below(span)).unwrap()
    }
}

/// Removes its directory when dropped, including on a test failure.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("rusty-btree-model-{}-{name}", std::process::id()));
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
///
/// With `wild` the sizes are unconstrained, which stresses the split logic.
/// Without it most payloads stay small, while the occasional multi-KiB payload
/// is chosen so its local prefix is minimal: it still exercises overflow
/// chains but does not create a cell that nearly fills a page.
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
            // Keep ordinary cells to a small fraction of a page so the
            // engine's two-page split always has room; the wild profile
            // below deliberately does not.
            0..=69 => rng.below(usable / 16 + 1),
            70..=89 => usable / 16 + rng.below(usable / 16 + 1),
            _ => {
                let min_local = ((usable - 12) * 32 / 255) - 23;
                let per_page = usable - 4;
                // The smallest multiple that puts the payload over 4 KiB.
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

/// Rowids are mostly positive but occasionally negative to exercise signed
/// varint ordering.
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

/// Drains the table cursor and compares the exact sequence with the model.
fn check_tree(
    pager: &mut Pager,
    root: u32,
    model: &BTreeMap<i64, Vec<u8>>,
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
        .map(|(&rowid, payload)| (rowid, payload.clone()))
        .collect();
    assert_eq!(
        actual, expected,
        "seed {seed:#018x} step {step}: cursor contents differ from the model"
    );

    let reported_max = max_rowid(pager, root).unwrap();
    let model_max = model.last_key_value().map(|(&rowid, _)| rowid);
    assert_eq!(
        reported_max, model_max,
        "seed {seed:#018x} step {step}: max_rowid differs from the model"
    );
}

/// Applies one random operation to both the b-tree and the model.
#[allow(clippy::too_many_arguments)]
fn apply_operation(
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
            let payload = random_payload(rng, usable, wild);
            match writer.insert_row(rowid, &payload) {
                Ok(()) => {
                    assert!(
                        model.insert(rowid, payload).is_none(),
                        "seed {seed:#018x} step {step}: insert of {rowid} succeeded twice"
                    );
                }
                Err(Error::Constraint(_)) => {
                    assert!(
                        model.contains_key(&rowid),
                        "seed {seed:#018x} step {step}: duplicate error for absent {rowid}"
                    );
                }
                Err(err) => panic!(
                    "seed {seed:#018x} step {step}: insert of {rowid} (payload {} bytes, {} rows) failed: {err:?}",
                    payload.len(),
                    model.len()
                ),
            }
        }
        40..=59 => {
            let rowid = if model.is_empty() || rng.below(2) == 0 {
                random_rowid(rng, span)
            } else {
                random_existing_key(rng, model)
            };
            let existed = writer.delete_row(rowid).unwrap();
            let removed = model.remove(&rowid);
            assert_eq!(
                existed,
                removed.is_some(),
                "seed {seed:#018x} step {step}: delete of {rowid} disagreed"
            );
        }
        60..=79 => {
            if model.is_empty() {
                let rowid = random_rowid(rng, span);
                let payload = random_payload(rng, usable, wild);
                writer.insert_row(rowid, &payload).unwrap();
                model.insert(rowid, payload);
            } else {
                let rowid = random_existing_key(rng, model);
                let payload = random_payload(rng, usable, wild);
                assert!(
                    writer.delete_row(rowid).unwrap(),
                    "seed {seed:#018x} step {step}: update could not delete {rowid}"
                );
                model.remove(&rowid);
                writer.insert_row(rowid, &payload).unwrap();
                model.insert(rowid, payload);
            }
        }
        80..=94 => {
            if model.is_empty() {
                let rowid = random_rowid(rng, span);
                let payload = random_payload(rng, usable, wild);
                writer.insert_row(rowid, &payload).unwrap();
                model.insert(rowid, payload);
            } else {
                let rowid = random_existing_key(rng, model);
                // A fresh, possibly overflow-sized payload must be rejected
                // without changing the tree or leaking its overflow chain.
                let payload = random_payload(rng, usable, wild);
                let result = writer.insert_row(rowid, &payload);
                assert!(
                    matches!(result, Err(Error::Constraint(_))),
                    "seed {seed:#018x} step {step}: duplicate insert of {rowid} returned {result:?}"
                );
            }
        }
        _ => {
            let rowid = random_rowid(rng, span);
            let payload = random_payload(rng, usable, wild);
            match writer.insert_row(rowid, &payload) {
                Ok(()) => {
                    model.insert(rowid, payload);
                }
                Err(Error::Constraint(_)) => {
                    assert!(model.contains_key(&rowid));
                }
                Err(err) => {
                    panic!("seed {seed:#018x} step {step}: large insert failed: {err:?}")
                }
            }
        }
    }
}

/// Runs the model against a database with the given page size.
fn run_model(
    dir: &Path,
    page_size: u32,
    seed: u64,
    operations: usize,
    batch: usize,
    span: i64,
    wild: bool,
) {
    let db = dir.join(format!("model-{page_size}-{seed:#x}.db"));
    let _ = fs::remove_file(&db);

    // Create the empty tree and remember its root in the header's user
    // version so the tree survives reopening the pager.
    let root = {
        let mut pager = Pager::open_or_create_with(&db, page_size, 0).unwrap();
        assert_eq!(pager.header().page_size, page_size);
        let root = create_empty_tree(&mut pager, TreeKind::Table).unwrap();
        pager.set_user_version(root).unwrap();
        pager.commit().unwrap();
        root
    };

    let mut rng = Rng::new(seed);
    let mut model = BTreeMap::new();
    let mut pager = Pager::open_or_create_with(&db, page_size, 0).unwrap();
    assert_eq!(pager.header().page_size, page_size);
    assert_eq!(pager.header().user_version, root);

    let reopen_every = batch * 2;
    let mut since_check = 0;
    for step in 0..operations {
        if step > 0 && step % reopen_every == 0 {
            pager.commit().unwrap();
            drop(pager);
            pager = Pager::open_or_create_with(&db, page_size, 0).unwrap();
            assert_eq!(
                pager.header().user_version,
                root,
                "seed {seed:#018x} step {step}: root page lost across reopen"
            );
            check_tree(&mut pager, root, &model, seed, step);
        }

        apply_operation(
            &mut pager, root, &mut model, &mut rng, span, page_size, wild, seed, step,
        );

        since_check += 1;
        if since_check == batch {
            pager.commit().unwrap();
            check_tree(&mut pager, root, &model, seed, step);
            since_check = 0;
        }
    }
    pager.commit().unwrap();
    check_tree(&mut pager, root, &model, seed, operations);
}

#[test]
fn table_btree_matches_btreemap_default_page_size() {
    let dir = TempDir::new("default");
    // Several seeds so a failure points at one reproducible sequence.
    for index in 0..3_u64 {
        let seed = BASE_SEED ^ index.wrapping_mul(0xdead_beef_1234_5678);
        run_model(&dir.0, 4096, seed, 400, 40, 250, false);
    }
}

#[test]
fn table_btree_matches_btreemap_small_pages() {
    // 512-byte pages force far more splits and overflow chains.
    let dir = TempDir::new("small");
    run_model(&dir.0, 512, BASE_SEED, 300, 25, 300, false);
}

#[test]
fn table_btree_matches_btreemap_wild_payloads() {
    // Reproduces with seed 0x9e3779b97f4a7c15, step 113 on 4096-byte pages.
    let dir = TempDir::new("wild");
    run_model(&dir.0, 4096, BASE_SEED, 400, 40, 250, true);
}

/// A leaf holding a few large cells may have no valid two-way split at all.
///
/// The cells below total more than a page yet no prefix of them leaves both
/// halves under the 4096-byte limit, so the insert must spread the leaf over
/// three pages.
#[test]
fn table_btree_splits_a_leaf_into_three_pages() {
    let dir = TempDir::new("three-way");
    let db = dir.0.join("three-way.db");
    let mut pager = Pager::open_or_create_with(&db, 4096, 0).unwrap();
    let root = create_empty_tree(&mut pager, TreeKind::Table).unwrap();
    {
        let mut writer = BtreeWriter::table(&mut pager, root);
        // Rowid order ends up 1..=6; the 3 KiB row is inserted last.
        for (rowid, len) in [(1, 94), (2, 915), (4, 1642), (5, 4), (6, 43), (3, 3167)] {
            writer.insert_row(rowid, &vec![0_u8; len]).unwrap();
        }
    }
    let mut cursor = TableCursor::new(&mut pager, root).unwrap();
    let mut seen = Vec::new();
    while let Some(row) = cursor.next_row() {
        let (rowid, payload) = row.unwrap();
        seen.push((rowid, payload.len()));
    }
    assert_eq!(
        seen,
        vec![(1, 94), (2, 915), (3, 3167), (4, 1642), (5, 4), (6, 43)]
    );
}

/// A record with a unique id, repeated keys, mixed case text and a payload
/// large enough to spill into overflow pages.
fn random_index_record(rng: &mut Rng, id: i64, wild: bool) -> Vec<Value> {
    let words = [
        "Alpha", "alpha", "Beta", "beta", "Gamma", "gamma", "delta", "Delta",
    ];
    let word = words[usize::try_from(rng.below(words.len() as u64)).unwrap()];
    let extra_len = if wild { rng.below(700) } else { rng.below(120) };
    let mut extra = vec![0_u8; usize::try_from(extra_len).unwrap()];
    for byte in &mut extra {
        *byte = (rng.next_u64() & 0xff) as u8;
    }
    vec![
        Value::Integer(rng.range(-20, 20)),
        Value::Text(word.to_owned()),
        Value::Integer(id),
        Value::Blob(extra),
    ]
}

/// Checks an index cursor seek against the sorted model suffix.
#[allow(clippy::too_many_arguments)]
fn check_index_cursor(
    pager: &mut Pager,
    root: u32,
    model: &[Vec<Value>],
    probe: &[Value],
    key_info: &KeyInfo,
    seed: u64,
    step: usize,
) {
    let mut sorted = model.to_vec();
    sorted.sort_by(|a, b| key_info.compare_values(a, b));
    let expected: Vec<Vec<Value>> = sorted
        .into_iter()
        .filter(|entry| key_info.compare_values(entry, probe) != Ordering::Less)
        .collect();
    let mut actual = Vec::new();
    {
        let mut cursor = IndexCursor::seek_with_key_info(pager, root, probe, key_info).unwrap();
        while let Some(row) = cursor.next_row() {
            actual.push(record::parse(&row.unwrap()).unwrap());
        }
    }
    assert_eq!(
        actual, expected,
        "seed {seed:#018x} step {step}: index cursor differs for probe {probe:?}"
    );
}

/// Runs random insert/delete/seek operations on an index b-tree and compares
/// the cursor against a sorted vector model after every batch.
fn run_index_model(
    dir: &Path,
    page_size: u32,
    seed: u64,
    operations: usize,
    batch: usize,
    wild: bool,
) {
    let db = dir.join(format!("index-model-{page_size}-{seed:#x}.db"));
    let _ = fs::remove_file(&db);
    let root = {
        let mut pager = Pager::open_or_create_with(&db, page_size, 0).unwrap();
        let root = create_empty_tree(&mut pager, TreeKind::Index).unwrap();
        pager.set_user_version(root).unwrap();
        pager.commit().unwrap();
        root
    };
    // Mixed ascending, descending and NOCASE fields.
    let key_info = KeyInfo::new(vec![
        KeyField::new(Collation::Binary, false),
        KeyField::new(Collation::NoCase, true),
        KeyField::new(Collation::Binary, false),
    ]);
    let mut rng = Rng::new(seed);
    let mut model: Vec<Vec<Value>> = Vec::new();
    let mut next_id = 0_i64;
    let mut pager = Pager::open_or_create_with(&db, page_size, 0).unwrap();
    for step in 0..operations {
        let op = rng.below(100);
        if op < 60 || model.is_empty() {
            let values = random_index_record(&mut rng, next_id, wild);
            next_id += 1;
            let payload = record::encode(&values);
            let mut writer = BtreeWriter::index_with_key_info(&mut pager, root, key_info.clone());
            writer.insert_entry(&payload).unwrap();
            model.push(values);
        } else if op < 85 {
            let index = usize::try_from(rng.below(model.len() as u64)).unwrap();
            let values = model.swap_remove(index);
            let payload = record::encode(&values);
            let mut writer = BtreeWriter::index_with_key_info(&mut pager, root, key_info.clone());
            assert!(
                writer.delete_entry(&payload).unwrap(),
                "seed {seed:#018x} step {step}: deleting an existing index entry failed"
            );
        } else {
            let probe = if rng.below(2) == 0 {
                Vec::new()
            } else {
                let index = usize::try_from(rng.below(model.len() as u64)).unwrap();
                let entry = &model[index];
                let fields = usize::try_from(rng.below(entry.len() as u64 + 1)).unwrap();
                entry[..fields].to_vec()
            };
            check_index_cursor(&mut pager, root, &model, &probe, &key_info, seed, step);
        }
        if (step + 1) % batch == 0 {
            pager.commit().unwrap();
            check_index_cursor(&mut pager, root, &model, &[], &key_info, seed, step);
        }
    }
    pager.commit().unwrap();
    check_index_cursor(&mut pager, root, &model, &[], &key_info, seed, operations);
}

#[test]
fn index_btree_matches_sorted_model() {
    let dir = TempDir::new("index");
    for index in 0..2_u64 {
        let seed = BASE_SEED ^ index.wrapping_mul(0xa5a5_5a5a_1234_9876);
        run_index_model(&dir.0, 4096, seed, 300, 30, false);
    }
}

#[test]
fn index_btree_matches_sorted_model_small_pages() {
    let dir = TempDir::new("index-small");
    run_index_model(&dir.0, 512, BASE_SEED, 200, 20, true);
}

/// Finds a table's root page by scanning `sqlite_schema` through the b-tree.
fn root_page_of(pager: &mut Pager, table: &str) -> u32 {
    let mut cursor = TableCursor::new(pager, 1).unwrap();
    while let Some(row) = cursor.next_row() {
        let (_, payload) = row.unwrap();
        let values = record::parse(&payload).unwrap();
        let (Some(Value::Text(name)), Some(Value::Integer(root))) = (values.get(1), values.get(3))
        else {
            continue;
        };
        if name == table {
            return u32::try_from(*root).unwrap();
        }
    }
    panic!("table {table} not found in sqlite_schema");
}

/// Reads the oracle-built fixture databases and compares every row with the
/// reference engine when it is available.
#[test]
fn fixture_tables_match_the_reference() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures");
    let oracle = Path::new("no rust/sqlite3");
    if !oracle.exists() {
        eprintln!(
            "skipping: reference sqlite3 not found at {}",
            oracle.display()
        );
        return;
    }
    for (file, table) in [("sample.db", "apples"), ("created.db", "people")] {
        let db = fixtures.join(file);
        if !db.exists() {
            eprintln!("skipping: fixture {} does not exist", db.display());
            continue;
        }
        let output = Command::new(oracle)
            .arg(&db)
            .arg(format!("SELECT * FROM {table};"))
            .output()
            .expect("failed to run the reference sqlite3");
        assert!(
            output.status.success(),
            "sqlite3 failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let expected = String::from_utf8(output.stdout).unwrap();

        let mut pager = Pager::open(&db).unwrap();
        let root = root_page_of(&mut pager, table);
        let mut cursor = TableCursor::new(&mut pager, root).unwrap();
        let mut actual = String::new();
        while let Some(row) = cursor.next_row() {
            let (rowid, payload) = row.unwrap();
            let mut values = record::parse(&payload).unwrap();
            // An INTEGER PRIMARY KEY column is stored as NULL in the record;
            // the rowid is its real value, exactly as SELECT * reports it.
            if matches!(values.first(), Some(Value::Null)) {
                values[0] = Value::Integer(rowid);
            }
            let line = values
                .iter()
                .map(Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|");
            actual.push_str(&line);
            actual.push('\n');
        }
        assert_eq!(actual, expected, "{file}: {table}");
    }
}
