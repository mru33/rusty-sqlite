//! ABI tests for the update, commit and rollback hooks.

use core::ffi::{c_char, c_int, c_void};
use std::ffi::{CStr, CString};
use std::ptr;
use std::sync::{
    Mutex,
    atomic::{AtomicI32, Ordering},
};

use rusty_sqlite_ffi::{
    SQLITE_BUSY, SQLITE_CHECKPOINT_NOOP, SQLITE_CHECKPOINT_PASSIVE, SQLITE_DELETE, SQLITE_ERROR,
    SQLITE_INSERT, SQLITE_INTEGER, SQLITE_NULL, SQLITE_OK, SQLITE_ROW, SQLITE_TEXT,
    SQLITE_TRACE_CLOSE, SQLITE_TRACE_PROFILE, SQLITE_TRACE_ROW, SQLITE_TRACE_STMT, SQLITE_UPDATE,
    sqlite3, sqlite3_close, sqlite3_commit_hook, sqlite3_exec, sqlite3_finalize, sqlite3_open,
    sqlite3_prepare_v2, sqlite3_preupdate_count, sqlite3_preupdate_depth, sqlite3_preupdate_hook,
    sqlite3_preupdate_new, sqlite3_preupdate_old, sqlite3_rollback_hook, sqlite3_step,
    sqlite3_trace_v2, sqlite3_update_hook, sqlite3_value, sqlite3_value_int64, sqlite3_value_text,
    sqlite3_value_type, sqlite3_wal_checkpoint_v2, sqlite3_wal_hook,
};

fn c(text: &str) -> CString {
    CString::new(text).unwrap()
}

unsafe fn open_memory() -> *mut sqlite3 {
    let mut db: *mut sqlite3 = ptr::null_mut();
    let name = c(":memory:");
    // SAFETY: name is a valid C string and db is writable.
    assert_eq!(unsafe { sqlite3_open(name.as_ptr(), &mut db) }, SQLITE_OK);
    db
}

unsafe fn exec(db: *mut sqlite3, sql: &str) -> i32 {
    let sql = c(sql);
    // SAFETY: db is live, sql is NUL-terminated, no callback/errmsg.
    unsafe { sqlite3_exec(db, sql.as_ptr(), None, ptr::null_mut(), ptr::null_mut()) }
}

static CHANGES: Mutex<Vec<(i32, String, String, i64)>> = Mutex::new(Vec::new());

unsafe extern "C" fn on_update(
    _arg: *mut c_void,
    operation: c_int,
    database: *const c_char,
    table: *const c_char,
    rowid: i64,
) {
    // SAFETY: the engine passes NUL-terminated names for the call only.
    let database = unsafe { CStr::from_ptr(database) }
        .to_string_lossy()
        .into_owned();
    let table = unsafe { CStr::from_ptr(table) }
        .to_string_lossy()
        .into_owned();
    CHANGES
        .lock()
        .unwrap()
        .push((operation, database, table, rowid));
}

#[test]
fn update_hook_reports_row_changes() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        assert_eq!(
            exec(db, "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT)"),
            SQLITE_OK
        );
        let arg = 0x55usize as *mut c_void;
        assert!(sqlite3_update_hook(db, Some(on_update), arg).is_null());
        CHANGES.lock().unwrap().clear();

        assert_eq!(exec(db, "INSERT INTO t(b) VALUES ('x')"), SQLITE_OK);
        assert_eq!(exec(db, "UPDATE t SET b='y' WHERE a=1"), SQLITE_OK);
        assert_eq!(exec(db, "DELETE FROM t WHERE a=1"), SQLITE_OK);
        {
            let changes = CHANGES.lock().unwrap();
            assert_eq!(
                changes.as_slice(),
                &[
                    (SQLITE_INSERT, "main".to_owned(), "t".to_owned(), 1),
                    (SQLITE_UPDATE, "main".to_owned(), "t".to_owned(), 1),
                    (SQLITE_DELETE, "main".to_owned(), "t".to_owned(), 1),
                ]
            );
        }

        // Re-registering returns the previous argument; NULL removes it.
        assert_eq!(
            sqlite3_update_hook(db, Some(on_update), ptr::null_mut()),
            arg
        );
        assert_eq!(
            sqlite3_update_hook(db, None, ptr::null_mut()),
            ptr::null_mut()
        );
        assert_eq!(exec(db, "INSERT INTO t(b) VALUES ('z')"), SQLITE_OK);
        assert_eq!(CHANGES.lock().unwrap().len(), 3);

        // WITHOUT ROWID tables never report changes.
        assert_eq!(
            exec(db, "CREATE TABLE w(a TEXT PRIMARY KEY) WITHOUT ROWID"),
            SQLITE_OK
        );
        sqlite3_update_hook(db, Some(on_update), arg);
        assert_eq!(exec(db, "INSERT INTO w VALUES ('k')"), SQLITE_OK);
        assert_eq!(CHANGES.lock().unwrap().len(), 3);

        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

static TRACED: Mutex<Vec<(u32, String)>> = Mutex::new(Vec::new());

unsafe extern "C" fn on_trace(
    event: u32,
    _arg: *mut c_void,
    _p: *mut c_void,
    x: *mut c_void,
) -> c_int {
    let text = match event {
        // SAFETY: for STMT, x is the NUL-terminated SQL text.
        SQLITE_TRACE_STMT => unsafe { CStr::from_ptr(x.cast()) }
            .to_string_lossy()
            .into_owned(),
        // SAFETY: for PROFILE, x points to a sqlite3_int64.
        SQLITE_TRACE_PROFILE => format!("{}", unsafe { *x.cast::<i64>() }),
        _ => String::new(),
    };
    TRACED.lock().unwrap().push((event, text));
    0
}

#[test]
fn trace_v2_reports_statement_rows_profile_and_close() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        assert_eq!(exec(db, "CREATE TABLE t(a)"), SQLITE_OK);
        assert_eq!(exec(db, "INSERT INTO t VALUES (1),(2)"), SQLITE_OK);
        TRACED.lock().unwrap().clear();

        let mask = SQLITE_TRACE_STMT | SQLITE_TRACE_ROW | SQLITE_TRACE_PROFILE | SQLITE_TRACE_CLOSE;
        assert_eq!(
            sqlite3_trace_v2(db, mask, Some(on_trace), ptr::null_mut()),
            SQLITE_OK
        );

        let sql = c("SELECT a FROM t");
        let mut stmt: *mut rusty_sqlite_ffi::sqlite3_stmt = ptr::null_mut();
        assert_eq!(
            sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()),
            SQLITE_OK
        );
        while sqlite3_step(stmt) == SQLITE_ROW {}
        sqlite3_finalize(stmt);
        assert_eq!(sqlite3_close(db), SQLITE_OK);

        let events = TRACED.lock().unwrap().clone();
        let kinds: Vec<u32> = events.iter().map(|event| event.0).collect();
        assert_eq!(
            kinds
                .iter()
                .filter(|kind| **kind == SQLITE_TRACE_STMT)
                .count(),
            1
        );
        assert_eq!(
            kinds
                .iter()
                .filter(|kind| **kind == SQLITE_TRACE_ROW)
                .count(),
            2
        );
        assert_eq!(
            kinds
                .iter()
                .filter(|kind| **kind == SQLITE_TRACE_PROFILE)
                .count(),
            1
        );
        assert_eq!(kinds.last(), Some(&SQLITE_TRACE_CLOSE));
        assert!(
            events
                .iter()
                .any(|(kind, text)| *kind == SQLITE_TRACE_STMT && text.contains("SELECT a FROM t"))
        );
    }
}

#[derive(Debug, PartialEq)]
struct PreupdateEvent {
    operation: i32,
    depth: i32,
    count: i32,
    key1: i64,
    key2: i64,
    old: Vec<String>,
    new: Vec<String>,
}

static PREUPDATES: Mutex<Vec<PreupdateEvent>> = Mutex::new(Vec::new());

/// Copies column `index` of one row image into a printable string.
unsafe fn image(db: *mut sqlite3, index: i32, new: bool) -> String {
    let mut value: *mut sqlite3_value = ptr::null_mut();
    // SAFETY: db and the slot are valid inside the callback.
    let code = unsafe {
        if new {
            sqlite3_preupdate_new(db, index, &mut value)
        } else {
            sqlite3_preupdate_old(db, index, &mut value)
        }
    };
    if code != SQLITE_OK || value.is_null() {
        return format!("<rc {code}>");
    }
    // SAFETY: value points to a protected sqlite3_value for this callback.
    match unsafe { sqlite3_value_type(value) } {
        SQLITE_INTEGER => unsafe { sqlite3_value_int64(value) }.to_string(),
        SQLITE_TEXT => {
            // SAFETY: a text value is NUL-terminated for this callback.
            let text = unsafe { CStr::from_ptr(sqlite3_value_text(value).cast()) };
            text.to_string_lossy().into_owned()
        }
        SQLITE_NULL => "NULL".to_owned(),
        other => format!("<type {other}>"),
    }
}

unsafe extern "C" fn on_preupdate(
    _arg: *mut c_void,
    db: *mut sqlite3,
    operation: c_int,
    _database: *const c_char,
    _table: *const c_char,
    key1: i64,
    key2: i64,
) {
    // SAFETY: the accessors are only valid inside this callback, which is
    // exactly where they are called.
    unsafe {
        let count = sqlite3_preupdate_count(db);
        let depth = sqlite3_preupdate_depth(db);
        let old = (0..count).map(|index| image(db, index, false)).collect();
        let new = (0..count).map(|index| image(db, index, true)).collect();
        PREUPDATES.lock().unwrap().push(PreupdateEvent {
            operation,
            depth,
            count,
            key1,
            key2,
            old,
            new,
        });
    }
}

#[test]
fn preupdate_hook_reports_row_images() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        assert_eq!(
            exec(db, "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT)"),
            SQLITE_OK
        );
        let arg = 0x77usize as *mut c_void;
        assert!(sqlite3_preupdate_hook(db, Some(on_preupdate), arg).is_null());
        PREUPDATES.lock().unwrap().clear();

        assert_eq!(exec(db, "INSERT INTO t VALUES (1, 'x')"), SQLITE_OK);
        assert_eq!(exec(db, "UPDATE t SET b='y' WHERE a=1"), SQLITE_OK);
        assert_eq!(exec(db, "DELETE FROM t WHERE a=1"), SQLITE_OK);

        let events = PREUPDATES.lock().unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].operation, SQLITE_INSERT);
        assert_eq!(events[0].count, 2);
        assert_eq!(events[0].depth, 0);
        assert_eq!(events[0].new, ["1", "x"]);
        assert_eq!(events[1].operation, SQLITE_UPDATE);
        assert_eq!(events[1].old, ["1", "x"]);
        assert_eq!(events[1].new, ["1", "y"]);
        assert_eq!((events[1].key1, events[1].key2), (1, 1));
        assert_eq!(events[2].operation, SQLITE_DELETE);
        assert_eq!(events[2].old, ["1", "y"]);
        drop(events);

        // The hook can be replaced and removed.
        assert_eq!(
            sqlite3_preupdate_hook(db, Some(on_preupdate), ptr::null_mut()),
            arg
        );
        assert_eq!(
            sqlite3_preupdate_hook(db, None, ptr::null_mut()),
            ptr::null_mut()
        );
        assert_eq!(exec(db, "INSERT INTO t VALUES (2, 'z')"), SQLITE_OK);
        assert_eq!(PREUPDATES.lock().unwrap().len(), 3);

        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}

static WAL_EVENTS: Mutex<Vec<(String, i32)>> = Mutex::new(Vec::new());

unsafe extern "C" fn on_wal(
    _arg: *mut c_void,
    _db: *mut sqlite3,
    database: *const c_char,
    frames: c_int,
) -> c_int {
    // SAFETY: the engine passes a NUL-terminated database name for the call.
    let database = unsafe { CStr::from_ptr(database) }
        .to_string_lossy()
        .into_owned();
    WAL_EVENTS.lock().unwrap().push((database, frames));
    SQLITE_OK
}

unsafe extern "C" fn on_wal_fail(
    _arg: *mut c_void,
    _db: *mut sqlite3,
    _database: *const c_char,
    _frames: c_int,
) -> c_int {
    SQLITE_BUSY
}

fn temp_db_path(tag: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "rusty-sqlite-ffi-{tag}-{}-{nanos}.db",
        std::process::id()
    ))
}

fn remove_db(path: &std::path::Path) {
    let _ = std::fs::remove_file(path);
    for suffix in ["-journal", "-wal", "-shm"] {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        let _ = std::fs::remove_file(std::path::PathBuf::from(sidecar));
    }
}

#[test]
fn wal_hook_and_checkpoint_counts() {
    let path = temp_db_path("wal");
    let name = c(path.to_str().unwrap());
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let mut db: *mut sqlite3 = ptr::null_mut();
        assert_eq!(sqlite3_open(name.as_ptr(), &mut db), SQLITE_OK);
        assert_eq!(exec(db, "PRAGMA journal_mode=WAL"), SQLITE_OK);
        assert_eq!(exec(db, "CREATE TABLE t(a)"), SQLITE_OK);

        WAL_EVENTS.lock().unwrap().clear();
        let arg = 0x99usize as *mut c_void;
        assert!(sqlite3_wal_hook(db, Some(on_wal), arg).is_null());
        assert_eq!(exec(db, "INSERT INTO t VALUES (1)"), SQLITE_OK);
        {
            let events = WAL_EVENTS.lock().unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].0, "main");
            assert!(events[0].1 > 0);
        }

        // NOOP only reports the counts; a real checkpoint checkpoints all.
        let mut log = -2;
        let mut ckpt = -2;
        assert_eq!(
            sqlite3_wal_checkpoint_v2(db, ptr::null(), SQLITE_CHECKPOINT_NOOP, &mut log, &mut ckpt),
            SQLITE_OK
        );
        assert!(log > 0);
        let mut log2 = -2;
        let mut ckpt2 = -2;
        assert_eq!(
            sqlite3_wal_checkpoint_v2(
                db,
                ptr::null(),
                SQLITE_CHECKPOINT_PASSIVE,
                &mut log2,
                &mut ckpt2
            ),
            SQLITE_OK
        );
        assert!(log2 > 0);
        assert_eq!(ckpt2, log2);

        // A hook error propagates even though the commit already happened.
        assert_eq!(sqlite3_wal_hook(db, Some(on_wal_fail), arg), arg);
        assert_eq!(exec(db, "INSERT INTO t VALUES (2)"), SQLITE_BUSY);
        // Removing the hook restores automatic checkpointing.
        assert_eq!(sqlite3_wal_hook(db, None, ptr::null_mut()), arg);
        assert_eq!(exec(db, "INSERT INTO t VALUES (3)"), SQLITE_OK);

        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
    remove_db(&path);
}

static VETO: AtomicI32 = AtomicI32::new(0);
static COMMITS: AtomicI32 = AtomicI32::new(0);
static ROLLBACKS: AtomicI32 = AtomicI32::new(0);

unsafe extern "C" fn on_commit(_arg: *mut c_void) -> c_int {
    COMMITS.fetch_add(1, Ordering::SeqCst);
    VETO.load(Ordering::SeqCst)
}

unsafe extern "C" fn on_rollback(_arg: *mut c_void) {
    ROLLBACKS.fetch_add(1, Ordering::SeqCst);
}

unsafe extern "C" fn count_rows(
    arg: *mut c_void,
    _count: c_int,
    _values: *mut *mut c_char,
    _names: *mut *mut c_char,
) -> c_int {
    // SAFETY: the test passes a pointer to a live i32.
    unsafe { *arg.cast::<i32>() += 1 };
    0
}

unsafe fn row_count(db: *mut sqlite3) -> i32 {
    let mut count = 0i32;
    let sql = c("SELECT * FROM t");
    // SAFETY: db is live, the callback only touches `count`, which outlives
    // the call.
    unsafe {
        sqlite3_exec(
            db,
            sql.as_ptr(),
            Some(count_rows),
            (&raw mut count).cast(),
            ptr::null_mut(),
        )
    };
    count
}

#[test]
fn commit_hook_can_veto_and_rollback_hook_runs() {
    // SAFETY: handles come from the API and are used per its contract.
    unsafe {
        let db = open_memory();
        assert_eq!(exec(db, "CREATE TABLE t(a)"), SQLITE_OK);
        assert!(sqlite3_commit_hook(db, Some(on_commit), ptr::null_mut()).is_null());
        assert!(sqlite3_rollback_hook(db, Some(on_rollback), ptr::null_mut()).is_null());

        COMMITS.store(0, Ordering::SeqCst);
        ROLLBACKS.store(0, Ordering::SeqCst);
        VETO.store(1, Ordering::SeqCst);
        // A vetoed commit is converted into a rollback and reports an error.
        assert_eq!(exec(db, "INSERT INTO t VALUES (1)"), SQLITE_ERROR);
        assert!(COMMITS.load(Ordering::SeqCst) >= 1);
        assert_eq!(ROLLBACKS.load(Ordering::SeqCst), 1);
        assert_eq!(row_count(db), 0);

        // Without a veto the commit succeeds and nothing is rolled back.
        VETO.store(0, Ordering::SeqCst);
        let commits = COMMITS.load(Ordering::SeqCst);
        assert_eq!(exec(db, "INSERT INTO t VALUES (2)"), SQLITE_OK);
        assert!(COMMITS.load(Ordering::SeqCst) > commits);
        assert_eq!(ROLLBACKS.load(Ordering::SeqCst), 1);
        assert_eq!(row_count(db), 1);

        // An explicit ROLLBACK notifies the rollback hook.
        assert_eq!(exec(db, "BEGIN"), SQLITE_OK);
        assert_eq!(exec(db, "INSERT INTO t VALUES (3)"), SQLITE_OK);
        assert_eq!(exec(db, "ROLLBACK"), SQLITE_OK);
        assert_eq!(ROLLBACKS.load(Ordering::SeqCst), 2);
        assert_eq!(row_count(db), 1);

        assert_eq!(sqlite3_close(db), SQLITE_OK);
    }
}
