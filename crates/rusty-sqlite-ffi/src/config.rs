//! Connection configuration: `sqlite3_db_config`, limits, interrupt,
//! progress handlers, busy-handler registration, diagnostics, file controls
//! and db status.
//!
//! Limits are stored per connection. The statement layer enforces SQL text
//! length, variable number, column count, expression depth, compound terms,
//! function arguments and attached databases; bindings and zeroblobs enforce
//! the blob length limit. The remaining limit categories are recorded for
//! `sqlite3_limit` queries. Interrupt and progress callbacks are wired into
//! the pager through [`Pager::set_exec_control`].

use core::ffi::{c_char, c_int, c_void};
use std::sync::Mutex;

use crate::{
    SQLITE_ERROR, SQLITE_MISUSE, SQLITE_OK,
    db::sqlite3,
    error::{cstring, errstr_bytes},
};

/// Number of `sqlite3_limit` categories (`SQLITE_LIMIT_CTES + 1`).
pub const LIMIT_COUNT: usize = 16;

/// `sqlite3_limit` id: maximum size of a string or blob.
pub const SQLITE_LIMIT_LENGTH: c_int = 0;
/// `sqlite3_limit` id: maximum SQL text length.
pub const SQLITE_LIMIT_SQL_LENGTH: c_int = 1;
/// `sqlite3_limit` id: maximum number of columns.
pub const SQLITE_LIMIT_COLUMN: c_int = 2;
/// `sqlite3_limit` id: maximum expression depth.
pub const SQLITE_LIMIT_EXPR_DEPTH: c_int = 3;
/// `sqlite3_limit` id: maximum terms in a compound SELECT.
pub const SQLITE_LIMIT_COMPOUND_SELECT: c_int = 4;
/// `sqlite3_limit` id: maximum opcodes in a prepared statement.
pub const SQLITE_LIMIT_VDBE_OP: c_int = 5;
/// `sqlite3_limit` id: maximum arguments to a function.
pub const SQLITE_LIMIT_FUNCTION_ARG: c_int = 6;
/// `sqlite3_limit` id: maximum attached databases.
pub const SQLITE_LIMIT_ATTACHED: c_int = 7;
/// `sqlite3_limit` id: maximum LIKE/GLOB pattern length.
pub const SQLITE_LIMIT_LIKE_PATTERN_LENGTH: c_int = 8;
/// `sqlite3_limit` id: maximum host parameter number.
pub const SQLITE_LIMIT_VARIABLE_NUMBER: c_int = 9;
/// `sqlite3_limit` id: maximum trigger recursion depth.
pub const SQLITE_LIMIT_TRIGGER_DEPTH: c_int = 10;
/// `sqlite3_limit` id: maximum worker threads.
pub const SQLITE_LIMIT_WORKER_THREADS: c_int = 11;
/// `sqlite3_limit` id: maximum LALR(1) parser stack depth.
pub const SQLITE_LIMIT_PARSER_DEPTH: c_int = 12;
/// `sqlite3_limit` id: maximum number of objects in a schema.
pub const SQLITE_LIMIT_SCHEMA: c_int = 13;
/// `sqlite3_limit` id: maximum steps in a trigger program.
pub const SQLITE_LIMIT_TRIGGER_STEPS: c_int = 14;
/// `sqlite3_limit` id: maximum number of common table expressions.
pub const SQLITE_LIMIT_CTES: c_int = 15;

/// `sqlite3_db_config` op: name of the main database (string argument).
pub const SQLITE_DBCONFIG_MAINDBNAME: c_int = 1000;
/// `sqlite3_db_config` op: lookaside memory configuration.
pub const SQLITE_DBCONFIG_LOOKASIDE: c_int = 1001;
/// `sqlite3_db_config` op: enable foreign key enforcement.
pub const SQLITE_DBCONFIG_ENABLE_FKEY: c_int = 1002;
/// `sqlite3_db_config` op: enable triggers.
pub const SQLITE_DBCONFIG_ENABLE_TRIGGER: c_int = 1003;
/// `sqlite3_db_config` op: enable the FTS3 tokenizer interface.
pub const SQLITE_DBCONFIG_ENABLE_FTS3_TOKENIZER: c_int = 1004;
/// `sqlite3_db_config` op: enable `load_extension()`.
pub const SQLITE_DBCONFIG_ENABLE_LOAD_EXTENSION: c_int = 1005;
/// `sqlite3_db_config` op: skip the checkpoint on close.
pub const SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE: c_int = 1006;
/// `sqlite3_db_config` op: enable query planner stability guarantee.
pub const SQLITE_DBCONFIG_ENABLE_QPSG: c_int = 1007;
/// `sqlite3_db_config` op: trigger EXPLAIN QUERY PLAN output.
pub const SQLITE_DBCONFIG_TRIGGER_EQP: c_int = 1008;
pub const SQLITE_DBCONFIG_RESET_DATABASE: c_int = 1009;
pub const SQLITE_DBCONFIG_DEFENSIVE: c_int = 1010;
pub const SQLITE_DBCONFIG_WRITABLE_SCHEMA: c_int = 1011;
pub const SQLITE_DBCONFIG_LEGACY_ALTER_TABLE: c_int = 1012;
pub const SQLITE_DBCONFIG_DQS_DML: c_int = 1013;
pub const SQLITE_DBCONFIG_DQS_DDL: c_int = 1014;
pub const SQLITE_DBCONFIG_ENABLE_VIEW: c_int = 1015;
pub const SQLITE_DBCONFIG_LEGACY_FILE_FORMAT: c_int = 1016;
pub const SQLITE_DBCONFIG_TRUSTED_SCHEMA: c_int = 1017;
pub const SQLITE_DBCONFIG_STMT_SCANSTATUS: c_int = 1018;
pub const SQLITE_DBCONFIG_REVERSE_SCANORDER: c_int = 1019;
pub const SQLITE_DBCONFIG_ENABLE_ATTACH_CREATE: c_int = 1020;
pub const SQLITE_DBCONFIG_ENABLE_ATTACH_WRITE: c_int = 1021;
pub const SQLITE_DBCONFIG_ENABLE_COMMENTS: c_int = 1022;
pub const SQLITE_DBCONFIG_FP_DIGITS: c_int = 1023;
pub const SQLITE_DBCONFIG_VDBE_TRACE: c_int = 1024;

/// Hard upper bounds for each limit, matching a normal SQLite build
/// (`SQLITE_MAX_*`).
const HARD_LIMITS: [c_int; LIMIT_COUNT] = [
    1_000_000_000,
    1_000_000_000,
    2000,
    1000,
    500,
    250_000_000,
    1000,
    10,
    50_000,
    32_766,
    1000,
    8,
    2500,
    10_000_000,
    65_000,
    50_000,
];

/// Minimum allowed value for `SQLITE_LIMIT_LENGTH`.
const MIN_LENGTH_LIMIT: c_int = 30;

/// The default limits, matching a normal SQLite build.
pub(crate) fn default_limits() -> [c_int; LIMIT_COUNT] {
    [
        1_000_000_000,
        1_000_000_000,
        2000,
        1000,
        500,
        250_000_000,
        1000,
        10,
        50_000,
        32_766,
        1000,
        0,
        2500,
        10_000_000,
        65_000,
        50_000,
    ]
}

/// The limit with `id`, or `None` when out of range.
pub(crate) fn limit(db: &sqlite3, id: c_int) -> Option<c_int> {
    usize::try_from(id)
        .ok()
        .and_then(|id| db.limits.get(id).copied())
}

/// Bookkeeping for retrying a statement that reported `SQLITE_BUSY`.
pub(crate) struct BusyWait {
    attempts: u32,
    started: Option<std::time::Instant>,
}

impl BusyWait {
    pub(crate) fn new() -> Self {
        Self {
            attempts: 0,
            started: None,
        }
    }
}

/// Decides whether a busy statement should be retried.
///
/// Calls the application busy handler when one is registered (non-zero means
/// retry). Otherwise honours `sqlite3_busy_timeout` by sleeping one
/// millisecond between attempts. `sqlite3_interrupt` stops the retry loop
/// before and after each attempt. Attempts are bounded so a handler that
/// always returns non-zero cannot loop forever.
pub(crate) fn retry_busy(db: &mut sqlite3, wait: &mut BusyWait) -> bool {
    const MAX_ATTEMPTS: u32 = 1_000_000;
    if db.interrupted.load(std::sync::atomic::Ordering::Relaxed) {
        return false;
    }
    if wait.attempts >= MAX_ATTEMPTS {
        return false;
    }
    wait.attempts += 1;
    if let Some(handler) = db.busy_handler {
        // SAFETY: the handler is a valid function pointer per its registration
        // contract and busy_arg stays valid while it is registered. The second
        // argument is the number of prior invocations for this locking event.
        let should_retry = unsafe { handler(db.busy_arg, (wait.attempts - 1) as c_int) } != 0;
        return should_retry && !db.interrupted.load(std::sync::atomic::Ordering::Relaxed);
    }
    if db.busy_timeout_ms > 0 {
        let started = *wait.started.get_or_insert_with(std::time::Instant::now);
        if started.elapsed().as_millis() < db.busy_timeout_ms as u128 {
            std::thread::sleep(std::time::Duration::from_millis(1));
            return !db.interrupted.load(std::sync::atomic::Ordering::Relaxed);
        }
    }
    false
}

/// Default value of a boolean `sqlite3_db_config` switch, matching the
/// flags of a default SQLite 3.55 connection (with `SQLITE_DQS=0`).
fn boolean_default(op: c_int) -> c_int {
    match op {
        SQLITE_DBCONFIG_ENABLE_TRIGGER
        | SQLITE_DBCONFIG_ENABLE_VIEW
        | SQLITE_DBCONFIG_TRUSTED_SCHEMA
        | SQLITE_DBCONFIG_ENABLE_ATTACH_CREATE
        | SQLITE_DBCONFIG_ENABLE_ATTACH_WRITE
        | SQLITE_DBCONFIG_ENABLE_COMMENTS => 1,
        _ => 0,
    }
}

/// Applies a boolean `sqlite3_db_config` switch, reporting the resulting
/// value through `out` when it is not NULL.
///
/// `onoff < 0` queries the current setting without changing it, `0` clears
/// it and a positive value sets it, matching SQLite. Returns `true` when `op`
/// is a known boolean switch.
fn boolean_config(db: &mut sqlite3, op: c_int, onoff: c_int, out: *mut c_int) -> bool {
    let known = matches!(
        op,
        SQLITE_DBCONFIG_ENABLE_FKEY
            | SQLITE_DBCONFIG_ENABLE_TRIGGER
            | SQLITE_DBCONFIG_ENABLE_VIEW
            | SQLITE_DBCONFIG_ENABLE_FTS3_TOKENIZER
            | SQLITE_DBCONFIG_ENABLE_LOAD_EXTENSION
            | SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE
            | SQLITE_DBCONFIG_ENABLE_QPSG
            | SQLITE_DBCONFIG_TRIGGER_EQP
            | SQLITE_DBCONFIG_RESET_DATABASE
            | SQLITE_DBCONFIG_DEFENSIVE
            | SQLITE_DBCONFIG_WRITABLE_SCHEMA
            | SQLITE_DBCONFIG_LEGACY_ALTER_TABLE
            | SQLITE_DBCONFIG_DQS_DML
            | SQLITE_DBCONFIG_DQS_DDL
            | SQLITE_DBCONFIG_LEGACY_FILE_FORMAT
            | SQLITE_DBCONFIG_ENABLE_COMMENTS
            | SQLITE_DBCONFIG_TRUSTED_SCHEMA
            | SQLITE_DBCONFIG_STMT_SCANSTATUS
            | SQLITE_DBCONFIG_REVERSE_SCANORDER
            | SQLITE_DBCONFIG_ENABLE_ATTACH_CREATE
            | SQLITE_DBCONFIG_ENABLE_ATTACH_WRITE
    );
    if !known {
        return false;
    }
    if onoff < 0 {
        let current = if op == SQLITE_DBCONFIG_ENABLE_FKEY
            && let Some(pager) = db.pager.as_ref()
        {
            i32::from(pager.foreign_keys())
        } else if op == SQLITE_DBCONFIG_ENABLE_LOAD_EXTENSION {
            i32::from(db.load_extension_enabled)
        } else {
            db.config
                .get(&op)
                .copied()
                .unwrap_or_else(|| boolean_default(op))
        };
        if !out.is_null() {
            // SAFETY: out is non-null and writable per the caller contract.
            unsafe { *out = current };
        }
        return true;
    }
    let value = i32::from(onoff != 0);
    db.config.insert(op, value);
    if op == SQLITE_DBCONFIG_ENABLE_FKEY
        && let Some(pager) = db.pager.as_mut()
    {
        pager.set_foreign_keys(value != 0);
    }
    if op == SQLITE_DBCONFIG_ENABLE_LOAD_EXTENSION {
        db.load_extension_enabled = value != 0;
    }
    if !out.is_null() {
        // SAFETY: out is non-null and writable per the caller contract.
        unsafe { *out = value };
    }
    true
}

unsafe fn sqlite3_db_config_inner(
    db: *mut sqlite3,
    op: c_int,
    arg: *mut c_void,
    out: *mut c_int,
) -> c_int {
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    if op == SQLITE_DBCONFIG_MAINDBNAME {
        if arg.is_null() {
            return SQLITE_ERROR;
        }
        // SAFETY: for this option arg is a NUL-terminated string.
        let name = unsafe { core::ffi::CStr::from_ptr(arg.cast::<c_char>()) };
        return if name.to_bytes() == b"main" {
            SQLITE_OK
        } else {
            SQLITE_ERROR
        };
    }
    // Boolean options pass an `int`; on every supported ABI it shares the
    // third argument slot with a pointer.
    let value = arg as usize as c_int;
    if boolean_config(db, op, value, out) {
        SQLITE_OK
    } else {
        SQLITE_ERROR
    }
}

/// Changes or queries connection settings (`sqlite3_db_config`).
///
/// The real SQLite function is variadic. This implementation takes the two
/// arguments every supported option uses: an `int` (or `const char *`) value
/// in `arg` and an optional `int *` result in `out`. Boolean options,
/// `SQLITE_DBCONFIG_MAINDBNAME` and `SQLITE_DBCONFIG_ENABLE_FKEY` (which also
/// toggles the engine's `PRAGMA foreign_keys` state) are supported;
/// `LOOKASIDE` and other pointer/length options return `SQLITE_ERROR`.
///
/// # Safety
///
/// `db` must be NULL or a live connection; `arg` must be the argument the
/// option expects; `out` must be NULL or writable for one `int`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_db_config(
    db: *mut sqlite3,
    op: c_int,
    arg: *mut c_void,
    out: *mut c_int,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_db_config_inner(db, op, arg, out) })
}

unsafe fn sqlite3_limit_inner(db: *mut sqlite3, id: c_int, new_value: c_int) -> c_int {
    if db.is_null() {
        return -1;
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    let Ok(index) = usize::try_from(id) else {
        return -1;
    };
    let Some(old) = db.limits.get(index).copied() else {
        return -1;
    };
    if new_value >= 0 {
        let mut value = new_value;
        if value > HARD_LIMITS[index] {
            value = HARD_LIMITS[index];
        } else if id == SQLITE_LIMIT_LENGTH && value < MIN_LENGTH_LIMIT {
            value = MIN_LENGTH_LIMIT;
        }
        db.limits[index] = value;
    }
    old
}

/// Changes or queries a connection limit (`sqlite3_limit`).
///
/// A negative `new_value` queries without changing anything. Out-of-range
/// limit ids return -1. The FFI layer enforces the prepare-time limits
/// (`SQLITE_LIMIT_SQL_LENGTH`, `SQLITE_LIMIT_VARIABLE_NUMBER`,
/// `SQLITE_LIMIT_COLUMN`, `SQLITE_LIMIT_EXPR_DEPTH`,
/// `SQLITE_LIMIT_COMPOUND_SELECT`, `SQLITE_LIMIT_FUNCTION_ARG`,
/// `SQLITE_LIMIT_ATTACHED`) and `SQLITE_LIMIT_LENGTH` on bindings; the other
/// categories are recorded per connection.
///
/// # Safety
///
/// `db` must be NULL or a live connection.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_limit(db: *mut sqlite3, id: c_int, new_value: c_int) -> c_int {
    crate::ffi_catch_unwind(-1, || unsafe { sqlite3_limit_inner(db, id, new_value) })
}

unsafe fn sqlite3_interrupt_inner(db: *mut sqlite3) {
    if db.is_null() {
        return;
    }
    // SAFETY: db is a live handle per the caller contract. The flag is
    // atomic, so a concurrent reader sees the store.
    let handle = unsafe { &*db };
    handle
        .interrupted
        .store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Aborts running statements (`sqlite3_interrupt`).
///
/// The flag is shared with the pager, so the statement currently running stops
/// between operations and returns `SQLITE_INTERRUPT`; a statement that has not
/// started yet is stopped before its first operation. As SQLite documents, an
/// interrupted statement may still leave partial changes behind unless it runs
/// inside a transaction.
///
/// # Safety
///
/// `db` must be NULL or a live connection. It is safe to call this from
/// another thread while the connection is in use, as long as the connection is
/// not closed concurrently.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_interrupt(db: *mut sqlite3) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_interrupt_inner(db) })
}

unsafe fn sqlite3_progress_handler_inner(
    db: *mut sqlite3,
    n: c_int,
    callback: Option<unsafe extern "C" fn(*mut c_void) -> c_int>,
    arg: *mut c_void,
) {
    if db.is_null() {
        return;
    }
    // SAFETY: db is a live handle per the caller contract.
    let handle = unsafe { &mut *db };
    match callback {
        Some(callback) if n > 0 => {
            handle.progress_handler = Some((callback, arg));
            handle.progress_ops = n;
        }
        _ => {
            handle.progress_handler = None;
            handle.progress_ops = 0;
        }
    }
    handle.refresh_exec_control();
}

/// Registers a progress-handler callback (`sqlite3_progress_handler`).
///
/// The callback is invoked every `n` engine operations while a statement runs,
/// with `arg` as its argument. A non-zero return aborts the statement with
/// `SQLITE_INTERRUPT`. A NULL callback, or `n` less than one, removes the
/// handler, as SQLite documents.
///
/// # Safety
///
/// `db` must be NULL or a live connection; `callback` must be NULL or a valid
/// function pointer and `arg` must stay valid while it is registered.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_progress_handler(
    db: *mut sqlite3,
    n: c_int,
    callback: Option<unsafe extern "C" fn(*mut c_void) -> c_int>,
    arg: *mut c_void,
) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_progress_handler_inner(db, n, callback, arg) })
}

unsafe fn sqlite3_busy_handler_inner(
    db: *mut sqlite3,
    callback: Option<unsafe extern "C" fn(*mut c_void, c_int) -> c_int>,
    arg: *mut c_void,
) -> c_int {
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    db.busy_handler = callback;
    db.busy_arg = arg;
    // sqlite3_busy_handler and sqlite3_busy_timeout share one slot.
    db.busy_timeout_ms = 0;
    if let Some(pager) = db.pager.as_mut() {
        pager.set_lock_timeout(Some(std::time::Duration::ZERO));
    }
    SQLITE_OK
}

/// Registers a busy-handler callback (`sqlite3_busy_handler`).
///
/// The callback is stored and called with `arg` when a statement step reports
/// `SQLITE_BUSY`: a non-zero return retries the statement. A NULL callback
/// removes the handler. Registering a handler also clears any busy timeout set
/// by `sqlite3_busy_timeout`, matching SQLite (the two share one slot).
/// Returns `SQLITE_OK`.
///
/// # Safety
///
/// `db` must be NULL or a live connection; `callback` must be NULL or a valid
/// function pointer and `arg` must stay valid while it is registered.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_busy_handler(
    db: *mut sqlite3,
    callback: Option<unsafe extern "C" fn(*mut c_void, c_int) -> c_int>,
    arg: *mut c_void,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_busy_handler_inner(db, callback, arg) })
}

unsafe fn sqlite3_extended_result_codes_inner(db: *mut sqlite3, onoff: c_int) -> c_int {
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: db is a live handle per the caller contract.
    unsafe { &mut *db }.extended_result_codes = onoff != 0;
    SQLITE_OK
}

/// Enables or disables extended result codes (`sqlite3_extended_result_codes`).
///
/// When enabled, `sqlite3_errcode` and public API return codes are extended
/// codes such as `SQLITE_CONSTRAINT_UNIQUE`; `sqlite3_extended_errcode`
/// always reports the extended code.
///
/// # Safety
///
/// `db` must be NULL or a live connection.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_extended_result_codes(db: *mut sqlite3, onoff: c_int) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_extended_result_codes_inner(db, onoff) })
}

unsafe fn sqlite3_db_readonly_inner(db: *mut sqlite3, name: *const c_char) -> c_int {
    if db.is_null() {
        return -1;
    }
    // SAFETY: db is live; name is NULL or a valid C string.
    let db = unsafe { &mut *db };
    let is_main = name.is_null()
        || unsafe { core::ffi::CStr::from_ptr(name) }
            .to_bytes()
            .eq_ignore_ascii_case(b"main");
    if !is_main {
        return -1;
    }
    db.pager
        .as_ref()
        .map_or(-1, |pager| i32::from(!pager.is_writable()))
}

/// Whether a database was opened read-only (`sqlite3_db_readonly`).
///
/// Returns 1 for read-only, 0 for read-write and -1 for an unknown database
/// name. Only `main` exists here.
///
/// # Safety
///
/// `db` must be NULL or a live connection; `name` must be NULL or a valid
/// NUL-terminated string.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_db_readonly(db: *mut sqlite3, name: *const c_char) -> c_int {
    crate::ffi_catch_unwind(-1, || unsafe { sqlite3_db_readonly_inner(db, name) })
}

unsafe fn sqlite3_db_filename_inner(
    db: *mut sqlite3,
    name: *const c_char,
) -> *const c_char {
    if db.is_null() {
        return core::ptr::null();
    }
    // SAFETY: db is live; name is NULL or a valid C string.
    let db = unsafe { &mut *db };
    if !name.is_null()
        && !unsafe { core::ffi::CStr::from_ptr(name) }
            .to_bytes()
            .eq_ignore_ascii_case(b"main")
    {
        return core::ptr::null();
    }
    if db.filename_object.is_null() {
        let path = db
            .backing_path()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        let database = cstring(path.clone());
        let journal = cstring(format!("{path}-journal"));
        let wal = cstring(format!("{path}-wal"));
        // SAFETY: every string is valid and the parameter list is empty.
        db.filename_object = unsafe {
            crate::filename::sqlite3_create_filename(
                database.as_ptr(),
                journal.as_ptr(),
                wal.as_ptr(),
                0,
                core::ptr::null_mut(),
            )
        };
    }
    db.filename_object
}

/// The filename of an open database (`sqlite3_db_filename`).
///
/// Returns the cached NUL-terminated path, or NULL for an unknown database
/// name. In-memory connections report an empty string, as SQLite does.
///
/// # Safety
///
/// `db` must be NULL or a live connection; `name` must be NULL or a valid
/// NUL-terminated string.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_db_filename(
    db: *mut sqlite3,
    name: *const c_char,
) -> *const c_char {
    crate::ffi_catch_unwind(core::ptr::null(), || unsafe { sqlite3_db_filename_inner(db, name) })
}

unsafe fn sqlite3_system_errno_inner(db: *mut sqlite3) -> c_int {
    if db.is_null() {
        return 0;
    }
    // SAFETY: db is a live connection per the caller contract.
    unsafe { &*db }.last_system_errno
}

/// The OS error of the most recent I/O failure (`sqlite3_system_errno`).
///
/// Returns 0 when the most recent error did not come from the operating
/// system.
///
/// # Safety
///
/// `db` must be NULL or a live connection.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_system_errno(db: *mut sqlite3) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_system_errno_inner(db) })
}

unsafe fn sqlite3_error_offset_inner(db: *mut sqlite3) -> c_int {
    if db.is_null() {
        return -1;
    }
    // SAFETY: db is a live connection per the caller contract.
    unsafe { &*db }.last_error_offset
}

/// Byte offset of the most recent syntax error (`sqlite3_error_offset`).
///
/// Returns the SQLite-compatible byte offset of the offending token for a
/// syntax error, or -1 when the most recent error has no offset available.
///
/// # Safety
///
/// `db` must be NULL or a live connection.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_error_offset(db: *mut sqlite3) -> c_int {
    crate::ffi_catch_unwind(-1, || unsafe { sqlite3_error_offset_inner(db) })
}

/// `sqlite3_txn_state` value: no transaction is open.
pub const SQLITE_TXN_NONE: c_int = 0;
/// `sqlite3_txn_state` value: a read transaction is open.
pub const SQLITE_TXN_READ: c_int = 1;
/// `sqlite3_txn_state` value: a write transaction is open.
pub const SQLITE_TXN_WRITE: c_int = 2;

unsafe fn sqlite3_get_autocommit_inner(db: *mut sqlite3) -> c_int {
    if db.is_null() {
        return 1;
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &*db };
    db.pager
        .as_ref()
        .map_or(1, |pager| c_int::from(!pager.in_transaction()))
}

/// Whether the connection is in autocommit mode (`sqlite3_get_autocommit`).
///
/// Returns 1 outside a transaction and 0 while one is open.
///
/// # Safety
///
/// `db` must be NULL or a live connection.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_get_autocommit(db: *mut sqlite3) -> c_int {
    crate::ffi_catch_unwind(1, || unsafe { sqlite3_get_autocommit_inner(db) })
}

unsafe fn sqlite3_txn_state_inner(db: *mut sqlite3, schema: *const c_char) -> c_int {
    if db.is_null() {
        return -1;
    }
    let is_temp = if schema.is_null() {
        false
    } else {
        let name = unsafe { core::ffi::CStr::from_ptr(schema) }.to_bytes();
        if name.eq_ignore_ascii_case(b"main") {
            false
        } else if name.eq_ignore_ascii_case(b"temp") {
            true
        } else {
            return -1;
        }
    };
    if is_temp {
        // The FFI layer tracks only the main pager; temp has no
        // independently tracked transaction state here.
        return SQLITE_TXN_NONE;
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &*db };
    match db.pager.as_ref() {
        Some(pager) if pager.in_transaction() => {
            if pager.has_uncommitted_changes() {
                SQLITE_TXN_WRITE
            } else {
                SQLITE_TXN_READ
            }
        }
        _ => SQLITE_TXN_NONE,
    }
}

/// Transaction state of a schema (`sqlite3_txn_state`).
///
/// Reports `SQLITE_TXN_WRITE` when the open transaction has uncommitted
/// writes, `SQLITE_TXN_READ` for a read transaction and `SQLITE_TXN_NONE`
/// outside a transaction. An unknown schema name reports -1.
///
/// # Safety
///
/// `db` must be NULL or a live connection; `schema` must be NULL or a valid
/// NUL-terminated string.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_txn_state(db: *mut sqlite3, schema: *const c_char) -> c_int {
    crate::ffi_catch_unwind(-1, || unsafe { sqlite3_txn_state_inner(db, schema) })
}

unsafe fn sqlite3_is_interrupted_inner(db: *mut sqlite3) -> c_int {
    if db.is_null() {
        return 0;
    }
    // SAFETY: db is a live handle per the caller contract.
    c_int::from(
        unsafe { &*db }
            .interrupted
            .load(std::sync::atomic::Ordering::Relaxed),
    )
}

/// Whether `sqlite3_interrupt` was called for this connection
/// (`sqlite3_is_interrupted`).
///
/// # Safety
///
/// `db` must be NULL or a live connection.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_is_interrupted(db: *mut sqlite3) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_is_interrupted_inner(db) })
}

unsafe fn sqlite3_get_clientdata_inner(
    db: *mut sqlite3,
    name: *const c_char,
) -> *mut c_void {
    if db.is_null() || name.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: db is live and name is a valid C string.
    let db = unsafe { &*db };
    // SAFETY: name is a valid NUL-terminated string.
    let key = unsafe { core::ffi::CStr::from_ptr(name) };
    db.clientdata
        .get(key)
        .map_or(core::ptr::null_mut(), |(pointer, _)| *pointer)
}

/// Client data previously registered under `name`
/// (`sqlite3_get_clientdata`).
///
/// # Safety
///
/// `db` must be NULL or a live connection and `name` must be NULL or a valid
/// NUL-terminated string.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_get_clientdata(
    db: *mut sqlite3,
    name: *const c_char,
) -> *mut c_void {
    crate::ffi_catch_unwind(core::ptr::null_mut(), || unsafe { sqlite3_get_clientdata_inner(db, name) })
}

unsafe fn sqlite3_set_clientdata_inner(
    db: *mut sqlite3,
    name: *const c_char,
    data: *mut c_void,
    destructor: Option<unsafe extern "C" fn(*mut c_void)>,
) -> c_int {
    if db.is_null() || name.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: db is live and name is a valid C string.
    let db = unsafe { &mut *db };
    // SAFETY: name is a valid NUL-terminated string.
    let key: std::ffi::CString = unsafe { core::ffi::CStr::from_ptr(name) }.to_owned();
    let previous = if data.is_null() {
        db.clientdata.remove(&key)
    } else {
        db.clientdata.insert(key, (data, destructor))
    };
    if let Some((pointer, Some(destructor))) = previous
        && !pointer.is_null()
    {
        // SAFETY: the destructor was registered with this pointer.
        unsafe { destructor(pointer) };
    }
    SQLITE_OK
}

/// Registers or removes client data (`sqlite3_set_clientdata`).
///
/// A NULL `data` removes the entry. Replacing or removing an entry calls its
/// destructor. Returns `SQLITE_OK`, or `SQLITE_MISUSE` for a NULL connection or
/// name.
///
/// # Safety
///
/// `db` must be NULL or a live connection, `name` must be NULL or a valid
/// NUL-terminated string, and `data`/`destructor` follow SQLite's contract
/// (the destructor runs once, when the entry is replaced or the connection
/// closes).
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_set_clientdata(
    db: *mut sqlite3,
    name: *const c_char,
    data: *mut c_void,
    destructor: Option<unsafe extern "C" fn(*mut c_void)>,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_set_clientdata_inner(db, name, data, destructor) })
}

unsafe fn sqlite3_set_errmsg_inner(
    db: *mut sqlite3,
    errcode: c_int,
    message: *const c_char,
) -> c_int {
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    let text = if message.is_null() {
        let bytes = errstr_bytes(errcode);
        String::from_utf8_lossy(&bytes[..bytes.len().saturating_sub(1)]).into_owned()
    } else {
        // SAFETY: message is a valid NUL-terminated string.
        unsafe { core::ffi::CStr::from_ptr(message) }
            .to_string_lossy()
            .into_owned()
    };
    db.set_error(errcode, text);
    SQLITE_OK
}

/// Sets the connection's error code and message (`sqlite3_set_errmsg`).
///
/// A NULL `message` uses the default text for `errcode`.
///
/// # Safety
///
/// `db` must be NULL or a live connection; `message` must be NULL or a valid
/// NUL-terminated string.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_set_errmsg(
    db: *mut sqlite3,
    errcode: c_int,
    message: *const c_char,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_set_errmsg_inner(db, errcode, message) })
}

/// Error-log callback signature (`SQLITE_CONFIG_LOG`).
pub type LogCallback = Option<unsafe extern "C" fn(*mut c_void, c_int, *const c_char)>;

/// Registered error-log callback and its argument, updated as one pair so
/// concurrent `sqlite3_config(SQLITE_CONFIG_LOG)` calls can never mismatch a
/// callback with another registration's argument.
static LOG_STATE: Mutex<(LogCallback, usize)> = Mutex::new((None, 0));

/// Installs or removes the global error-log callback.
pub(crate) fn set_log(callback: LogCallback, arg: *mut c_void) {
    let mut state = LOG_STATE
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    *state = (callback, arg as usize);
}

unsafe fn sqlite3_log_inner(
    error_code: c_int,
    fmt: *const c_char,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
    a6: usize,
    a7: usize,
    a8: usize,
) {
    let (callback, arg) = {
        let state = LOG_STATE
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        (state.0, state.1 as *mut c_void)
    };
    let Some(callback) = callback else {
        return;
    };
    if fmt.is_null() {
        return;
    }
    // SAFETY: fmt is a valid C string per the caller contract.
    let fmt = unsafe { core::ffi::CStr::from_ptr(fmt) }.to_bytes();
    let message = crate::str::format(fmt, &[a1, a2, a3, a4, a5, a6, a7, a8]);
    let Ok(message) = std::ffi::CString::new(message) else {
        return;
    };
    // SAFETY: the callback and argument were registered together and the
    // message is NUL-terminated.
    unsafe { callback(arg, error_code, message.as_ptr()) };
}

/// Writes a message to the error log (`sqlite3_log`).
///
/// The real function is variadic; this shim formats with the fixed-arity
/// argument convention documented in [`crate::str`]. It is a no-op when no
/// log callback is configured.
///
/// # Safety
///
/// `fmt` must be NULL or a valid C string, and the arguments it consumes must
/// be valid for their conversions.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_log(
    error_code: c_int,
    fmt: *const c_char,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
    a6: usize,
    a7: usize,
    a8: usize,
) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_log_inner(error_code, fmt, a1, a2, a3, a4, a5, a6, a7, a8) })
}

/// `sqlite3_file_control` op: report the current lock level.
pub const SQLITE_FCNTL_LOCKSTATE: c_int = 1;
/// `sqlite3_file_control` op: report the last OS error number.
pub const SQLITE_FCNTL_LAST_ERRNO: c_int = 4;
/// `sqlite3_file_control` op: hint the file size.
pub const SQLITE_FCNTL_SIZE_HINT: c_int = 5;
/// `sqlite3_file_control` op: report the `sqlite3_file*` of the database.
pub const SQLITE_FCNTL_FILE_POINTER: c_int = 7;
/// `sqlite3_file_control` op: the sync was omitted.
pub const SQLITE_FCNTL_SYNC_OMITTED: c_int = 8;
/// `sqlite3_file_control` op: report whether the WAL is kept after close.
pub const SQLITE_FCNTL_PERSIST_WAL: c_int = 10;
/// `sqlite3_file_control` op: overwrite the database file.
pub const SQLITE_FCNTL_OVERWRITE: c_int = 11;
/// `sqlite3_file_control` op: report the VFS name.
pub const SQLITE_FCNTL_VFSNAME: c_int = 12;
/// `sqlite3_file_control` op: report the temporary file name.
pub const SQLITE_FCNTL_TEMPFILENAME: c_int = 16;
/// Legacy alias of [`SQLITE_FCNTL_TEMPFILENAME`].
pub const SQLITE_FCNTL_TEMPNAME: c_int = SQLITE_FCNTL_TEMPFILENAME;
/// `sqlite3_file_control` op: report the memory-mapped size.
pub const SQLITE_FCNTL_MMAP_SIZE: c_int = 18;
/// `sqlite3_file_control` op: flush file contents.
pub const SQLITE_FCNTL_SYNC: c_int = 21;
/// `sqlite3_file_control` op: report the WAL block size.
pub const SQLITE_FCNTL_WAL_BLOCK: c_int = 24;
/// Legacy alias of [`SQLITE_FCNTL_WAL_BLOCK`].
pub const SQLITE_FCNTL_WAL_BLOCK_SIZE: c_int = SQLITE_FCNTL_WAL_BLOCK;

/// Lock level: no lock held.
pub const SQLITE_LOCK_NONE: c_int = 0;
/// Lock level: shared lock.
pub const SQLITE_LOCK_SHARED: c_int = 1;
/// Lock level: reserved lock.
pub const SQLITE_LOCK_RESERVED: c_int = 2;
/// Lock level: pending lock.
pub const SQLITE_LOCK_PENDING: c_int = 3;
/// Lock level: exclusive lock.
pub const SQLITE_LOCK_EXCLUSIVE: c_int = 4;

unsafe fn sqlite3_db_cacheflush_inner(db: *mut sqlite3) -> c_int {
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    let outcome = match db.pager.as_mut() {
        Some(pager) => pager.cache_flush(),
        None => return SQLITE_MISUSE,
    };
    match outcome {
        Ok(()) => SQLITE_OK,
        Err(err) => {
            let code = crate::error::code_for(&err);
            db.set_error(code, crate::error::message_for(&err));
            code
        }
    }
}

/// Flushes dirty pages to disk without committing (`sqlite3_db_cacheflush`).
///
/// Returns `SQLITE_OK` when every dirty page reached the file, or the first
/// error code. In WAL mode uncommitted pages are not written (the log is
/// atomic at commit); committed data is already durable.
///
/// # Safety
///
/// `db` must be NULL or a live connection.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_db_cacheflush(db: *mut sqlite3) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_db_cacheflush_inner(db) })
}

unsafe fn sqlite3_setlk_timeout_inner(
    db: *mut sqlite3,
    milliseconds: c_int,
    _flags: c_int,
) -> c_int {
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    let timeout = match milliseconds {
        0 => Some(std::time::Duration::ZERO),
        value if value < 0 => None,
        value => Some(std::time::Duration::from_millis(value as u64)),
    };
    if let Some(pager) = db.pager.as_mut() {
        pager.set_lock_timeout(timeout);
    }
    SQLITE_OK
}

/// Sets the timeout for blocking WAL locks (`sqlite3_setlk_timeout`).
///
/// `0` disables blocking, `-1` waits indefinitely and a positive value is a
/// timeout in milliseconds. The value configures the pager's lock wait, like
/// the busy timeout does for rollback-mode locks.
///
/// # Safety
///
/// `db` must be NULL or a live connection.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_setlk_timeout(
    db: *mut sqlite3,
    milliseconds: c_int,
    _flags: c_int,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_setlk_timeout_inner(db, milliseconds, _flags) })
}

unsafe fn sqlite3_file_control_inner(
    db: *mut sqlite3,
    name: *const c_char,
    op: c_int,
    arg: *mut c_void,
) -> c_int {
    use crate::SQLITE_NOTFOUND;

    if db.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    if !name.is_null() {
        // SAFETY: name is a valid C string per the caller contract.
        let name = unsafe { core::ffi::CStr::from_ptr(name) }.to_bytes();
        if !name.is_empty() && !name.eq_ignore_ascii_case(b"main") {
            db.set_error(SQLITE_ERROR, "unknown database");
            return SQLITE_ERROR;
        }
    }
    let Some(pager) = db.pager.as_mut() else {
        return SQLITE_MISUSE;
    };
    match op {
        SQLITE_FCNTL_LOCKSTATE => {
            if arg.is_null() {
                return SQLITE_MISUSE;
            }
            // SAFETY: arg points to an int per the op contract.
            unsafe { *arg.cast::<c_int>() = pager.lock_state() };
            SQLITE_OK
        }
        SQLITE_FCNTL_LAST_ERRNO => {
            if !arg.is_null() {
                // SAFETY: arg points to an int per the op contract.
                unsafe { *arg.cast::<c_int>() = 0 };
            }
            SQLITE_OK
        }
        SQLITE_FCNTL_SIZE_HINT => {
            let size = if arg.is_null() {
                0
            } else {
                // SAFETY: arg points to a sqlite3_int64 per the op contract.
                u64::try_from(unsafe { *arg.cast::<i64>() }).unwrap_or(0)
            };
            match pager.size_hint(size) {
                Ok(()) => SQLITE_OK,
                Err(err) => crate::error::code_for(&err),
            }
        }
        SQLITE_FCNTL_SYNC | SQLITE_FCNTL_SYNC_OMITTED => match pager.sync_file() {
            Ok(()) => SQLITE_OK,
            Err(err) => crate::error::code_for(&err),
        },
        SQLITE_FCNTL_FILE_POINTER => {
            // SQLite expects a `sqlite3_file*` in a pointer-sized slot; this
            // storage layer has no sqlite3_file object, so report the op as
            // unsupported instead of writing a 32-bit descriptor into it.
            SQLITE_NOTFOUND
        }
        SQLITE_FCNTL_MMAP_SIZE => {
            if !arg.is_null() {
                // SAFETY: arg points to a sqlite3_int64 per the op contract.
                unsafe { *arg.cast::<i64>() = 0 };
            }
            SQLITE_OK
        }
        SQLITE_FCNTL_PERSIST_WAL => {
            if !arg.is_null() {
                // SAFETY: arg points to an int per the op contract.
                unsafe { *arg.cast::<c_int>() = 0 };
            }
            SQLITE_OK
        }
        SQLITE_FCNTL_WAL_BLOCK => {
            if !arg.is_null() {
                // SAFETY: arg points to an int per the op contract.
                unsafe { *arg.cast::<c_int>() = 0 };
            }
            SQLITE_OK
        }
        SQLITE_FCNTL_VFSNAME => {
            if arg.is_null() {
                return SQLITE_MISUSE;
            }
            // The caller frees the string with sqlite3_free.
            let text = crate::memory::alloc_bytes(b"unix\0");
            // SAFETY: arg points to a char* per the op contract.
            unsafe { *arg.cast::<*mut c_char>() = text };
            if text.is_null() {
                crate::SQLITE_NOMEM
            } else {
                SQLITE_OK
            }
        }
        SQLITE_FCNTL_TEMPFILENAME => {
            if arg.is_null() {
                return SQLITE_MISUSE;
            }
            let path = pager
                .path()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default();
            let mut bytes = cstring(path).into_bytes_with_nul();
            bytes.shrink_to_fit();
            let text = crate::memory::alloc_bytes(&bytes);
            // SAFETY: arg points to a char* per the op contract.
            unsafe { *arg.cast::<*mut c_char>() = text };
            if text.is_null() {
                crate::SQLITE_NOMEM
            } else {
                SQLITE_OK
            }
        }
        _ => SQLITE_NOTFOUND,
    }
}

/// Sends a control message to the database file's VFS layer
/// (`sqlite3_file_control`).
///
/// Handles the operations this storage layer can answer
/// ([`SQLITE_FCNTL_LOCKSTATE`], [`SQLITE_FCNTL_SIZE_HINT`],
/// [`SQLITE_FCNTL_SYNC`], [`SQLITE_FCNTL_MMAP_SIZE`],
/// [`SQLITE_FCNTL_PERSIST_WAL`], [`SQLITE_FCNTL_VFSNAME`],
/// [`SQLITE_FCNTL_TEMPFILENAME`], [`SQLITE_FCNTL_WAL_BLOCK`] and
/// [`SQLITE_FCNTL_LAST_ERRNO`]); every other op (including
/// [`SQLITE_FCNTL_FILE_POINTER`], since this storage layer has no
/// `sqlite3_file` object) returns `SQLITE_NOTFOUND`, as SQLite documents for a
/// VFS that does not recognise it.
///
/// # Safety
///
/// `db` must be NULL or a live connection; `name` must be NULL or a valid C
/// string; `arg` must point to the type each op expects (or be NULL).
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_file_control(
    db: *mut sqlite3,
    name: *const c_char,
    op: c_int,
    arg: *mut c_void,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_file_control_inner(db, name, op, arg) })
}

/// `sqlite3_db_status` op: lookaside slots in use (no lookaside allocator).
pub const SQLITE_DBSTATUS_LOOKASIDE_USED: c_int = 0;
/// `sqlite3_db_status` op: bytes of page-cache memory.
pub const SQLITE_DBSTATUS_CACHE_USED: c_int = 1;
/// `sqlite3_db_status` op: bytes of schema metadata.
pub const SQLITE_DBSTATUS_SCHEMA_USED: c_int = 2;
/// `sqlite3_db_status` op: bytes held by prepared statements.
pub const SQLITE_DBSTATUS_STMT_USED: c_int = 3;
/// `sqlite3_db_status` op: lookaside cache hits (no lookaside allocator).
pub const SQLITE_DBSTATUS_LOOKASIDE_HIT: c_int = 4;
/// `sqlite3_db_status` op: lookaside misses by size (no lookaside allocator).
pub const SQLITE_DBSTATUS_LOOKASIDE_MISS_SIZE: c_int = 5;
/// `sqlite3_db_status` op: lookaside misses by capacity (no lookaside allocator).
pub const SQLITE_DBSTATUS_LOOKASIDE_MISS_FULL: c_int = 6;
/// `sqlite3_db_status` op: page-cache hits.
pub const SQLITE_DBSTATUS_CACHE_HIT: c_int = 7;
/// `sqlite3_db_status` op: page-cache misses.
pub const SQLITE_DBSTATUS_CACHE_MISS: c_int = 8;
/// `sqlite3_db_status` op: page-cache writes.
pub const SQLITE_DBSTATUS_CACHE_WRITE: c_int = 9;
/// `sqlite3_db_status` op: deferred foreign key checks outstanding.
pub const SQLITE_DBSTATUS_DEFERRED_FKS: c_int = 10;
/// `sqlite3_db_status` op: shared page-cache memory (no shared cache).
pub const SQLITE_DBSTATUS_CACHE_USED_SHARED: c_int = 11;
/// `sqlite3_db_status` op: pages spilled to disk.
pub const SQLITE_DBSTATUS_CACHE_SPILL: c_int = 12;
/// `sqlite3_db_status` op: bytes spilled to temporary files.
pub const SQLITE_DBSTATUS_TEMPBUF_SPILL: c_int = 13;
/// `sqlite3_db_status` op: largest defined status.
pub const SQLITE_DBSTATUS_MAX: c_int = 13;

unsafe fn sqlite3_db_status64_inner(
    db: *mut sqlite3,
    op: c_int,
    current: *mut i64,
    highwater: *mut i64,
    reset: c_int,
) -> c_int {
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    let mut current_value = 0i64;
    let highwater_value = 0i64;
    match op {
        SQLITE_DBSTATUS_LOOKASIDE_USED
        | SQLITE_DBSTATUS_LOOKASIDE_HIT
        | SQLITE_DBSTATUS_LOOKASIDE_MISS_SIZE
        | SQLITE_DBSTATUS_LOOKASIDE_MISS_FULL
        | SQLITE_DBSTATUS_CACHE_USED_SHARED
        | SQLITE_DBSTATUS_CACHE_SPILL
        | SQLITE_DBSTATUS_TEMPBUF_SPILL => {}
        SQLITE_DBSTATUS_CACHE_USED => {
            if let Some(pager) = db.pager.as_ref() {
                let (_, _, _, pages, _) = pager.cache_counters();
                current_value = pages * i64::from(pager.page_size());
            }
        }
        SQLITE_DBSTATUS_SCHEMA_USED => {
            if let Some(pager) = db.pager.as_ref() {
                current_value = pager.schema_memory_used();
            }
        }
        SQLITE_DBSTATUS_STMT_USED => {
            let mut statement = db.stmts;
            while !statement.is_null() {
                // SAFETY: the linked list only holds live statements.
                current_value +=
                    i64::try_from(unsafe { (*statement).memory_used() }).unwrap_or(i64::MAX);
                // SAFETY: as above.
                statement = unsafe { (*statement).next };
            }
        }
        SQLITE_DBSTATUS_CACHE_HIT | SQLITE_DBSTATUS_CACHE_MISS | SQLITE_DBSTATUS_CACHE_WRITE => {
            if let Some(pager) = db.pager.as_ref() {
                let (hits, misses, writes, _, _) = pager.cache_counters();
                current_value = match op {
                    SQLITE_DBSTATUS_CACHE_HIT => hits,
                    SQLITE_DBSTATUS_CACHE_MISS => misses,
                    _ => writes,
                };
            }
        }
        SQLITE_DBSTATUS_DEFERRED_FKS => {
            if let Some(pager) = db.pager.as_ref() {
                current_value = i64::try_from(pager.deferred_foreign_keys()).unwrap_or(i64::MAX);
            }
        }
        _ => return SQLITE_ERROR,
    }
    if !current.is_null() {
        // SAFETY: writable per the caller contract.
        unsafe { *current = current_value };
    }
    if !highwater.is_null() {
        // SAFETY: writable per the caller contract.
        unsafe { *highwater = highwater_value };
    }
    if reset != 0
        && matches!(
            op,
            SQLITE_DBSTATUS_CACHE_HIT | SQLITE_DBSTATUS_CACHE_MISS | SQLITE_DBSTATUS_CACHE_WRITE
        )
        && let Some(pager) = db.pager.as_mut()
    {
        pager.reset_cache_counters();
    }
    SQLITE_OK
}

/// Connection memory and cache statistics (`sqlite3_db_status64`).
///
/// `current` and `highwater` receive the counters for `op`; `reset` clears the
/// cumulative page-cache counters afterwards. Unknown ops return
/// `SQLITE_ERROR`.
///
/// # Safety
///
/// `db` must be NULL or a live connection; the out-pointers must be NULL or
/// writable for one `sqlite3_int64`.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_db_status64(
    db: *mut sqlite3,
    op: c_int,
    current: *mut i64,
    highwater: *mut i64,
    reset: c_int,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_db_status64_inner(db, op, current, highwater, reset) })
}

unsafe fn sqlite3_db_status_inner(
    db: *mut sqlite3,
    op: c_int,
    current: *mut c_int,
    highwater: *mut c_int,
    reset: c_int,
) -> c_int {
    let mut current64 = 0i64;
    let mut highwater64 = 0i64;
    // SAFETY: forwarded contract from the caller with local out-pointers.
    let code =
        unsafe { sqlite3_db_status64(db, op, &raw mut current64, &raw mut highwater64, reset) };
    if code == SQLITE_OK {
        if !current.is_null() {
            // SAFETY: writable per the caller contract.
            unsafe { *current = c_int::try_from(current64).unwrap_or(c_int::MAX) };
        }
        if !highwater.is_null() {
            // SAFETY: writable per the caller contract.
            unsafe { *highwater = c_int::try_from(highwater64).unwrap_or(c_int::MAX) };
        }
    }
    code
}

/// Connection memory and cache statistics (`sqlite3_db_status`).
///
/// The 32-bit form of [`sqlite3_db_status64`], saturating at `INT_MAX`.
///
/// # Safety
///
/// See [`sqlite3_db_status64`]; the out-pointers are `int` here.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_db_status(
    db: *mut sqlite3,
    op: c_int,
    current: *mut c_int,
    highwater: *mut c_int,
    reset: c_int,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_db_status_inner(db, op, current, highwater, reset) })
}

/// An auto-vacuum page-count callback (`sqlite3_autovacuum_pages`).
pub type AutovacuumCallback =
    unsafe extern "C" fn(*mut c_void, *const c_char, u32, u32, u32) -> u32;

/// A registered auto-vacuum callback with its argument and destructor.
pub struct AutovacuumEntry {
    callback: Option<AutovacuumCallback>,
    arg: *mut c_void,
    destructor: Option<unsafe extern "C" fn(*mut c_void)>,
}

impl Drop for AutovacuumEntry {
    fn drop(&mut self) {
        if let Some(destructor) = self.destructor.take() {
            // SAFETY: the destructor was registered with this argument and
            // runs once, when the entry is replaced or the connection dies.
            unsafe { destructor(self.arg) };
        }
    }
}

/// Forwards the pager's auto-vacuum decision to the C callback.
struct AutovacuumBridge {
    callback: AutovacuumCallback,
    arg: *mut c_void,
}

impl rusty_sqlite::storage::pager::AutovacuumPages for AutovacuumBridge {
    fn autovacuum_pages(
        &mut self,
        database: &str,
        db_pages: u32,
        free_pages: u32,
        page_size: u32,
    ) -> u32 {
        let database = cstring(database);
        // SAFETY: the callback and argument were registered by the C caller
        // and stay valid while registered.
        unsafe { (self.callback)(self.arg, database.as_ptr(), db_pages, free_pages, page_size) }
    }
}

/// Reinstalls the auto-vacuum callback from the connection state.
pub(crate) fn refresh_autovacuum_pages(db: &mut sqlite3) {
    let bridge = db.autovacuum_pages.as_ref().and_then(|entry| {
        entry.callback.map(|callback| AutovacuumBridge {
            callback,
            arg: entry.arg,
        })
    });
    if let Some(pager) = db.pager.as_mut() {
        pager.set_autovacuum_pages(bridge.map(|bridge| {
            Box::new(bridge) as Box<dyn rusty_sqlite::storage::pager::AutovacuumPages>
        }));
    }
}

unsafe fn sqlite3_autovacuum_pages_inner(
    db: *mut sqlite3,
    callback: Option<AutovacuumCallback>,
    arg: *mut c_void,
    destructor: Option<unsafe extern "C" fn(*mut c_void)>,
) -> c_int {
    if db.is_null() {
        if let Some(destructor) = destructor {
            // SAFETY: the caller supplied both and expects the destructor to
            // run when the registration cannot be stored.
            unsafe { destructor(arg) };
        }
        return SQLITE_MISUSE;
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    // Replacing the entry runs the previous destructor.
    db.autovacuum_pages = Some(AutovacuumEntry {
        callback,
        arg,
        destructor,
    });
    refresh_autovacuum_pages(db);
    SQLITE_OK
}

/// Registers the auto-vacuum page-count callback (`sqlite3_autovacuum_pages`).
///
/// The callback decides how many free pages auto-vacuum removes: 0 disables
/// it and a value at least the free page count removes them all. The
/// destructor runs when the callback is replaced or the connection closes,
/// even when the callback is NULL, matching SQLite.
///
/// # Safety
///
/// `db` must be NULL or a live connection; `callback` and `destructor` must be
/// NULL or valid function pointers, and `arg` must be usable by them.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_autovacuum_pages(
    db: *mut sqlite3,
    callback: Option<AutovacuumCallback>,
    arg: *mut c_void,
    destructor: Option<unsafe extern "C" fn(*mut c_void)>,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_autovacuum_pages_inner(db, callback, arg, destructor) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::sqlite3_busy_timeout;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI32, Ordering},
    };

    struct HandlerState {
        counts: Mutex<Vec<c_int>>,
        result: AtomicI32,
    }

    unsafe extern "C" fn recording_busy_handler(arg: *mut c_void, count: c_int) -> c_int {
        // SAFETY: the test keeps the HandlerState alive for the whole retry.
        let state = unsafe { &*arg.cast::<HandlerState>() };
        state.counts.lock().unwrap().push(count);
        state.result.load(Ordering::SeqCst)
    }

    unsafe extern "C" fn interrupting_busy_handler(arg: *mut c_void, _count: c_int) -> c_int {
        // SAFETY: the test passes a live Arc<AtomicBool> for the whole retry.
        let flag = unsafe { &*arg.cast::<AtomicBool>() };
        flag.store(true, Ordering::Relaxed);
        1
    }

    unsafe extern "C" fn busy_always(_arg: *mut c_void, _count: c_int) -> c_int {
        1
    }

    #[test]
    fn retry_busy_honours_handler_timeout_and_interrupt() {
        let mut db = sqlite3::new();

        // With neither a handler nor a timeout there is no retry.
        let mut wait = BusyWait::new();
        assert!(!retry_busy(&mut db, &mut wait));

        // The handler receives the number of prior calls and its return value
        // decides whether to retry.
        let mut state = HandlerState {
            counts: Mutex::new(Vec::new()),
            result: AtomicI32::new(1),
        };
        db.busy_handler = Some(recording_busy_handler);
        db.busy_arg = (&raw mut state).cast::<c_void>();
        let mut wait = BusyWait::new();
        assert!(retry_busy(&mut db, &mut wait));
        assert!(retry_busy(&mut db, &mut wait));
        state.result.store(0, Ordering::SeqCst);
        assert!(!retry_busy(&mut db, &mut wait));
        assert_eq!(*state.counts.lock().unwrap(), [0, 1, 2]);

        // An interrupt stops retrying before invoking the handler again.
        state.result.store(1, Ordering::SeqCst);
        db.interrupted.store(true, Ordering::Relaxed);
        let before = state.counts.lock().unwrap().len();
        assert!(!retry_busy(&mut db, &mut wait));
        assert_eq!(state.counts.lock().unwrap().len(), before);
        db.interrupted.store(false, Ordering::Relaxed);

        // An interrupt raised by the handler also stops retrying.
        let flag = Arc::new(AtomicBool::new(false));
        db.interrupted = Arc::clone(&flag);
        db.busy_handler = Some(interrupting_busy_handler);
        db.busy_arg = Arc::as_ptr(&flag).cast_mut().cast::<c_void>();
        let mut wait = BusyWait::new();
        assert!(!retry_busy(&mut db, &mut wait));
        assert!(flag.load(Ordering::Relaxed));
        db.interrupted.store(false, Ordering::Relaxed);

        // With no handler, the timeout sleeps in one-millisecond steps until
        // the configured budget is exhausted.
        db.busy_handler = None;
        db.busy_arg = std::ptr::null_mut();
        db.busy_timeout_ms = 20;
        let mut wait = BusyWait::new();
        let started = std::time::Instant::now();
        let mut retries = 0;
        while retry_busy(&mut db, &mut wait) {
            retries += 1;
        }
        let elapsed = started.elapsed();
        assert!(retries >= 1, "busy timeout should retry at least once");
        assert!(
            elapsed >= std::time::Duration::from_millis(20),
            "busy timeout should wait for its budget, elapsed={}ms",
            elapsed.as_millis()
        );

        // Interrupting a connection while it is waiting on the timeout stops
        // the retry loop promptly instead of waiting out the whole budget.
        db.busy_timeout_ms = 10_000;
        db.interrupted.store(false, Ordering::Relaxed);
        let interrupt_flag = Arc::clone(&db.interrupted);
        let setter = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(5));
            interrupt_flag.store(true, Ordering::Relaxed);
        });
        let mut wait = BusyWait::new();
        let started = std::time::Instant::now();
        while retry_busy(&mut db, &mut wait) {}
        let interrupted_after = started.elapsed();
        setter.join().unwrap();
        assert!(
            interrupted_after < std::time::Duration::from_secs(5),
            "interrupt should end the busy wait, elapsed={}ms",
            interrupted_after.as_millis()
        );
    }

    #[test]
    fn busy_registration_slots_replace_each_other() {
        let mut db = sqlite3::new();
        let db_ptr: *mut sqlite3 = &raw mut db;
        let marker = 0x1usize as *mut c_void;

        // Registering a handler clears any timeout and records the callback.
        // SAFETY: db is a live stack handle for the duration of the calls and
        // busy_always is a valid function pointer.
        assert_eq!(
            unsafe { sqlite3_busy_handler(db_ptr, Some(busy_always), marker) },
            SQLITE_OK
        );
        assert_eq!(db.busy_timeout_ms, 0);
        assert!(db.busy_handler.is_some());
        assert_eq!(db.busy_arg, marker);

        // sqlite3_busy_timeout replaces the handler in the shared slot.
        // SAFETY: as above; no callback is installed by the timeout itself.
        assert_eq!(unsafe { sqlite3_busy_timeout(db_ptr, 25) }, SQLITE_OK);
        assert_eq!(db.busy_timeout_ms, 25);
        assert!(db.busy_handler.is_none());
        assert!(db.busy_arg.is_null());

        // sqlite3_busy_handler replaces the timeout in the shared slot.
        // SAFETY: as above.
        assert_eq!(
            unsafe { sqlite3_busy_handler(db_ptr, Some(busy_always), marker) },
            SQLITE_OK
        );
        assert_eq!(db.busy_timeout_ms, 0);
        assert!(db.busy_handler.is_some());

        // NULL handlers remove the slot contents; NULL connections report
        // SQLITE_MISUSE.
        // SAFETY: as above.
        assert_eq!(
            unsafe { sqlite3_busy_handler(db_ptr, None, std::ptr::null_mut()) },
            SQLITE_OK
        );
        assert!(db.busy_handler.is_none());
        assert_eq!(db.busy_timeout_ms, 0);
        // SAFETY: passing NULL is the case under test.
        assert_eq!(
            unsafe { sqlite3_busy_timeout(std::ptr::null_mut(), 10) },
            SQLITE_MISUSE
        );
        // SAFETY: passing NULL is the case under test.
        assert_eq!(
            unsafe {
                sqlite3_busy_handler(std::ptr::null_mut(), None, std::ptr::null_mut())
            },
            SQLITE_MISUSE
        );
    }
}
