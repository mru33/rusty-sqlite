//! Differential test: overflow/child page number 1 is corruption, like oracle.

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

fn ours(db: &Path, sql: &str) -> Result<String, String> {
    let mut pager = Pager::open(db).expect("failed to open the database");
    let result = executor::execute(&mut pager, sql).map_err(|error| error.to_string())?;
    Ok(result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(rusty_sqlite::storage::record::Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-free-ovf-{}-{name}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("diff.db");
    let _ = fs::remove_file(&db);
    db
}

fn read_varint(buf: &[u8], off: usize) -> (u64, usize) {
    let mut v: u64 = 0;
    for i in 0..9 {
        let b = buf[off + i];
        if i == 8 {
            v = (v << 8) | u64::from(b);
            return (v, i + 1);
        }
        v = (v << 7) | u64::from(b & 0x7f);
        if b & 0x80 == 0 {
            return (v, i + 1);
        }
    }
    (v, 9)
}

fn local_payload_size(usable: usize, payload_len: usize) -> usize {
    let max_local = usable.saturating_sub(35);
    let min_local = ((usable as i64 - 12) * 32 / 255 - 23).max(0) as usize;
    let mut local = min_local + ((payload_len as i64 - min_local as i64) % (usable as i64 - 4)) as usize;
    if local > max_local {
        local = min_local;
    }
    local
}

/// Corrupt the first table-leaf overflow pointer in `db` to point to page 1.
fn corrupt_overflow_ptr_to_header(db: &Path) {
    let mut bytes = fs::read(db).unwrap();
    let ps = u16::from_be_bytes([bytes[16], bytes[17]]) as usize;
    let ps = if ps == 1 { 65536 } else { ps };
    // Find a leaf table page (type 0x0d) that is not page 1 (schema is fine).
    for page_no in 2..=(bytes.len() / ps) {
        let start = (page_no - 1) * ps;
        let kind = bytes[start];
        if kind != 0x0d {
            continue;
        }
        let ncells = u16::from_be_bytes([bytes[start + 3], bytes[start + 4]]) as usize;
        if ncells == 0 {
            continue;
        }
        let cell_ptr = u16::from_be_bytes([bytes[start + 8], bytes[start + 9]]) as usize;
        let cell_off = start + cell_ptr;
        let (payload_len, n1) = read_varint(&bytes, cell_off);
        let (_rowid, n2) = read_varint(&bytes, cell_off + n1);
        let payload_len = payload_len as usize;
        let local = local_payload_size(ps, payload_len);
        if local >= payload_len {
            continue;
        }
        let op_off = cell_off + n1 + n2 + local;
        // Sanity: current pointer should be > 1.
        let cur = u32::from_be_bytes([
            bytes[op_off],
            bytes[op_off + 1],
            bytes[op_off + 2],
            bytes[op_off + 3],
        ]);
        assert!(cur > 1, "expected an overflow page pointer");
        bytes[op_off..op_off + 4].copy_from_slice(&1u32.to_be_bytes());
        fs::write(db, &bytes).unwrap();
        return;
    }
    panic!("no overflow leaf table cell found");
}

#[test]
fn overflow_pointer_to_header_page_is_corruption() {
    if !oracle_available() {
        return;
    }
    let db = setup("ovf-header");
    let output = Command::new(SQLITE3)
        .arg(&db)
        .arg("PRAGMA page_size=512; CREATE TABLE t(x); INSERT INTO t VALUES(zeroblob(1000));")
        .output()
        .expect("failed to run the reference sqlite3");
    assert!(
        output.status.success(),
        "failed to create fixture: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    corrupt_overflow_ptr_to_header(&db);

    let oracle_result = oracle(&db, "DROP TABLE t;");
    let ours_result = ours(&db, "DROP TABLE t;");

    assert!(
        oracle_result.is_err(),
        "oracle should reject overflow pointer to header page, got: {oracle_result:?}"
    );
    assert!(
        ours_result.is_err(),
        "engine should reject overflow pointer to header page, got: {ours_result:?}"
    );
}
