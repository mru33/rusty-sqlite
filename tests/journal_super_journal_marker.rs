//! Hot-journal recovery must ignore a fake super-journal trailer whose
//! page-number marker is not the lock page.

use std::{fs, path::PathBuf, process::Command};

use rusty_sqlite::{exec::executor, storage::pager::Pager};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    std::path::Path::new(SQLITE3).exists()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-journal-{name}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn our_query(db: &std::path::Path, sql: &str) -> Vec<String> {
    let mut pager = Pager::open_rw(db).expect("failed to open the database");
    let result = executor::execute(&mut pager, sql).expect("query failed");
    result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(rusty_sqlite::storage::record::Value::to_cli_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

fn be_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_be_bytes(bytes[offset..offset + 2].try_into().unwrap())
}

fn checksum(nonce: u32, page: &[u8]) -> u32 {
    let mut sum = nonce;
    let mut offset = page.len();
    while offset > 200 {
        offset -= 200;
        sum = sum.wrapping_add(u32::from(page[offset]));
    }
    sum
}

#[test]
fn fake_super_journal_marker_does_not_skip_hot_journal() {
    assert!(oracle_available(), "reference sqlite3 not found");

    let dir = temp_dir("fake-sj-marker");
    let db_path = dir.join("test.db");
    let journal_path = dir.join("test.db-journal");

    let status = Command::new(SQLITE3)
        .arg(&db_path)
        .arg("PRAGMA page_size=1024; CREATE TABLE t(x); INSERT INTO t VALUES('original');")
        .status()
        .unwrap();
    assert!(status.success());

    let db = fs::read(&db_path).unwrap();
    let ps = be_u16(&db, 16) as usize;
    assert_eq!(ps, 1024);
    let mut tampered_page2 = db[ps..ps * 2].to_vec();
    let pos = tampered_page2
        .windows(8)
        .position(|w| w == b"original")
        .expect("row text not found");
    tampered_page2[pos..pos + 8].copy_from_slice(b"STALE!!!");
    let mut tampered_db = db.clone();
    tampered_db[ps..ps * 2].copy_from_slice(&tampered_page2);
    fs::write(&db_path, &tampered_db).unwrap();

    // Journal that would restore the original page 2.
    let nonce = 0x1234_5678u32;
    let nrec = 1u32;
    let original_pages = 2u32;
    let sector_size = 512u32;
    let page_size = 1024u32;
    let mut header = vec![0u8; 512];
    header[0..8].copy_from_slice(&[0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7]);
    header[8..12].copy_from_slice(&nrec.to_be_bytes());
    header[12..16].copy_from_slice(&nonce.to_be_bytes());
    header[16..20].copy_from_slice(&original_pages.to_be_bytes());
    header[20..24].copy_from_slice(&sector_size.to_be_bytes());
    header[24..28].copy_from_slice(&page_size.to_be_bytes());

    let original_page2 = &db[ps..ps * 2];
    let mut record = Vec::new();
    record.extend_from_slice(&2u32.to_be_bytes());
    record.extend_from_slice(original_page2);
    record.extend_from_slice(&checksum(nonce, original_page2).to_be_bytes());

    // A fake super-journal trailer: wrong page-number marker, but a valid
    // name/checksum/magic. The named master journal does not exist.
    let name = b"/tmp/opencode-rsq-journal/no-such-master";
    let name_len = u32::try_from(name.len()).unwrap();
    let name_cksum: u32 = name.iter().fold(0u32, |s, &b| s.wrapping_add(u32::from(b)));
    let wrong_pgno = 0xDEAD_BEEFu32;
    let mut sj = Vec::new();
    sj.extend_from_slice(&wrong_pgno.to_be_bytes());
    sj.extend_from_slice(name);
    sj.extend_from_slice(&name_len.to_be_bytes());
    sj.extend_from_slice(&name_cksum.to_be_bytes());
    sj.extend_from_slice(&[0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7]);

    let mut journal = header;
    journal.extend_from_slice(&record);
    journal.extend_from_slice(&sj);
    fs::write(&journal_path, &journal).unwrap();

    // Oracle rolls the hot journal back (the fake SJ marker is invalid).
    let oracle_out = Command::new(SQLITE3)
        .arg(&db_path)
        .arg("SELECT * FROM t;")
        .output()
        .unwrap();
    assert!(oracle_out.status.success());
    let oracle = String::from_utf8(oracle_out.stdout).unwrap();
    assert_eq!(oracle.trim(), "original");

    // Rebuild the tampered db + fake journal for our engine.
    fs::write(&db_path, &tampered_db).unwrap();
    let mut journal2 = Vec::new();
    let mut header2 = vec![0u8; 512];
    header2[0..8].copy_from_slice(&[0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7]);
    header2[8..12].copy_from_slice(&nrec.to_be_bytes());
    header2[12..16].copy_from_slice(&nonce.to_be_bytes());
    header2[16..20].copy_from_slice(&original_pages.to_be_bytes());
    header2[20..24].copy_from_slice(&sector_size.to_be_bytes());
    header2[24..28].copy_from_slice(&page_size.to_be_bytes());
    journal2.extend_from_slice(&header2);
    journal2.extend_from_slice(&record);
    journal2.extend_from_slice(&sj);
    fs::write(&journal_path, &journal2).unwrap();
    eprintln!("db exists={} journal exists={} wal exists={}", db_path.exists(), journal_path.exists(), dir.join("test.db-wal").exists());
    let ours = our_query(&db_path, "SELECT * FROM t");
    assert_eq!(ours, vec!["original".to_owned()]);
}
