//! Differential parity test for the VFS trait delete contract.
//!
//! SQLite's xDelete treats a missing file (ENOENT) as success. The VFS trait
//! default must match that contract, not just the `StdVfs` override.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

use rusty_sqlite::{
    error::Result,
    storage::vfs::{FileLock, OpenFlags, Vfs},
};

const SQLITE3: &str = "no rust/sqlite3";

fn oracle_available() -> bool {
    Path::new(SQLITE3).exists()
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-vfs-default-delete-{tag}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A minimal VFS that only supplies the required methods and relies on the
/// trait's default delete contract.
struct DefaultDeleteVfs;

impl Vfs for DefaultDeleteVfs {
    fn open(&self, path: &Path, flags: OpenFlags) -> Result<std::fs::File> {
        let mut options = std::fs::OpenOptions::new();
        options
            .read(flags.read)
            .write(flags.write)
            .create(flags.create)
            .create_new(flags.create_new)
            .truncate(flags.truncate);
        Ok(options.open(path)?)
    }
    fn read_at(&self, file: &mut std::fs::File, offset: u64, buffer: &mut [u8]) -> Result<()> {
        use std::os::unix::fs::FileExt;
        file.read_exact_at(buffer, offset)?;
        Ok(())
    }
    fn write_at(&self, file: &mut std::fs::File, offset: u64, data: &[u8]) -> Result<()> {
        use std::os::unix::fs::FileExt;
        file.write_all_at(data, offset)?;
        Ok(())
    }
    fn truncate(&self, file: &std::fs::File, length: u64) -> Result<()> {
        file.set_len(length)?;
        Ok(())
    }
    fn sync(&self, file: &std::fs::File) -> Result<()> {
        file.sync_all()?;
        Ok(())
    }
    fn lock(&self, file: &std::fs::File, level: FileLock) -> Result<()> {
        match level {
            FileLock::Shared => file.lock_shared()?,
            FileLock::Exclusive => file.lock()?,
        }
        Ok(())
    }
    fn try_lock(&self, file: &std::fs::File, level: FileLock) -> Result<bool> {
        let result = match level {
            FileLock::Shared => file.try_lock_shared(),
            FileLock::Exclusive => file.try_lock(),
        };
        match result {
            Ok(()) => Ok(true),
            Err(std::fs::TryLockError::WouldBlock) => Ok(false),
            Err(std::fs::TryLockError::Error(err)) => Err(err.into()),
        }
    }
    fn unlock(&self, file: &std::fs::File) -> Result<()> {
        file.unlock()?;
        Ok(())
    }
    fn shared_memory(&self, _path: &Path) -> Result<Option<std::fs::File>> {
        Ok(None)
    }
    // delete intentionally uses the trait default from mod.rs
}

fn journal_path(db: &Path) -> PathBuf {
    let mut name = db.as_os_str().to_os_string();
    name.push("-journal");
    PathBuf::from(name)
}

#[test]
fn trait_default_delete_missing_file_matches_oracle_contract() {
    assert!(oracle_available(), "reference sqlite3 not found");

    let dir = temp_dir("missing");
    let db = dir.join("test.db");

    let status = Command::new(SQLITE3)
        .arg(&db)
        .arg("CREATE TABLE t(x); INSERT INTO t VALUES(1);")
        .status()
        .expect("failed to run oracle sqlite3");
    assert!(status.success(), "oracle setup failed");

    let journal = journal_path(&db);
    assert!(
        !journal.exists(),
        "oracle should not leave a -journal after a clean commit"
    );

    let output = Command::new(SQLITE3)
        .arg(&db)
        .arg("SELECT x FROM t;")
        .output()
        .expect("failed to run oracle sqlite3");
    assert!(output.status.success(), "oracle query failed");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "1\n");

    // The VFS trait contract (mod.rs) must treat a missing file as success,
    // matching SQLite's unixDelete (ENOENT -> SQLITE_OK).
    let vfs = DefaultDeleteVfs;
    vfs.delete(&journal)
        .expect("trait-default delete of a missing file should be ok (oracle unixDelete contract)");
    vfs.delete(&journal)
        .expect("trait-default delete of a missing file twice should be ok");

    let _ = fs::remove_dir_all(dir);
}
