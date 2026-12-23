//! Connection configuration: `sqlite3_db_config`, limits, interrupt and the
//! busy-handler registration.
//!
//! The engine does not expose a busy handler, a limits table, or an interrupt
//! flag, so this module keeps them on the FFI connection. Limits that the FFI
//! layer can enforce itself (SQL text length and parameter count) are checked
//! in the statement layer; the rest are recorded and documented as advisory.

use core::ffi::{c_char, c_int, c_void};

use crate::{SQLITE_ERROR, SQLITE_MISUSE, SQLITE_OK, db::sqlite3, error::cstring};

/// Number of `sqlite3_limit` categories (`SQLITE_LIMIT_WORKER_THREADS + 1`).
pub const LIMIT_COUNT: usize = 12;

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
pub const SQLITE_DBCONFIG_ENABLE_COMMENTS: c_int = 1015;
pub const SQLITE_DBCONFIG_TRUSTED_SCHEMA: c_int = 1017;
pub const SQLITE_DBCONFIG_STMT_SCANSTATUS: c_int = 1018;
pub const SQLITE_DBCONFIG_REVERSE_SCANORDER: c_int = 1019;

/// The default limits, matching a normal SQLite build.
pub(crate) fn default_limits() -> [c_int; LIMIT_COUNT] {
    [
        1_000_000_000,
        1_000_000_000,
        2000,
        1000,
        500,
        250_000,
        127,
        10,
        50_000,
        32_766,
        1000,
        0,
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
/// millisecond between attempts. Attempts are bounded so a handler that always
/// returns non-zero cannot loop forever.
pub(crate) fn retry_busy(db: &mut sqlite3, wait: &mut BusyWait) -> bool {
    const MAX_ATTEMPTS: u32 = 1_000_000;
    if wait.attempts >= MAX_ATTEMPTS {
        return false;
    }
    wait.attempts += 1;
    if let Some(handler) = db.busy_handler {
        // SAFETY: the handler is a valid function pointer per its registration
        // contract and busy_arg stays valid while it is registered.
        return unsafe { handler(db.busy_arg) } != 0;
    }
    if db.busy_timeout_ms > 0 {
        let started = *wait.started.get_or_insert_with(std::time::Instant::now);
        if started.elapsed().as_millis() < db.busy_timeout_ms as u128 {
            std::thread::sleep(std::time::Duration::from_millis(1));
            return true;
        }
    }
    false
}

/// Applies a boolean `sqlite3_db_config` switch, reporting the new value
/// through `out` when it is not NULL.
///
/// Returns `true` when `op` is a known boolean switch.
fn boolean_config(db: &mut sqlite3, op: c_int, value: c_int, out: *mut c_int) -> bool {
    let known = matches!(
        op,
        SQLITE_DBCONFIG_ENABLE_FKEY
            | SQLITE_DBCONFIG_ENABLE_TRIGGER
            | SQLITE_DBCONFIG_ENABLE_FTS3_TOKENIZER
            | SQLITE_DBCONFIG_ENABLE_LOAD_EXTENSION
            | SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE
            | SQLITE_DBCONFIG_ENABLE_QPSG
            | SQLITE_DBCONFIG_TRIGGER_EQP
            | SQLITE_DBCONFIG_DEFENSIVE
            | SQLITE_DBCONFIG_WRITABLE_SCHEMA
            | SQLITE_DBCONFIG_LEGACY_ALTER_TABLE
            | SQLITE_DBCONFIG_DQS_DML
            | SQLITE_DBCONFIG_DQS_DDL
            | SQLITE_DBCONFIG_ENABLE_COMMENTS
            | SQLITE_DBCONFIG_TRUSTED_SCHEMA
            | SQLITE_DBCONFIG_STMT_SCANSTATUS
            | SQLITE_DBCONFIG_REVERSE_SCANORDER
    );
    if !known {
        return false;
    }
    let value = i32::from(value != 0);
    db.config.insert(op, value);
    if op == SQLITE_DBCONFIG_ENABLE_FKEY
        && let Some(pager) = db.pager.as_mut()
    {
        pager.set_foreign_keys(value != 0);
    }
    if !out.is_null() {
        // SAFETY: out is non-null and writable per the caller contract.
        unsafe { *out = value };
    }
    true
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
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_db_config(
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

/// Changes or queries a connection limit (`sqlite3_limit`).
///
/// A negative `new_value` queries without changing anything. Out-of-range
/// limit ids return -1. The FFI layer enforces `SQLITE_LIMIT_SQL_LENGTH` while
/// preparing and `SQLITE_LIMIT_VARIABLE_NUMBER` while binding; the engine has
/// no limits hook for the others, so they are recorded per connection only.
///
/// # Safety
///
/// `db` must be NULL or a live connection.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_limit(db: *mut sqlite3, id: c_int, new_value: c_int) -> c_int {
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
        db.limits[index] = new_value;
    }
    old
}

/// Aborts running statements (`sqlite3_interrupt`).
///
/// The engine executes a statement as one call, so the flag is checked when
/// the next statement starts (or before the next result row): that step then
/// returns `SQLITE_INTERRUPT`. A statement already inside the engine finishes
/// first because the core exposes no interruption hook.
///
/// # Safety
///
/// `db` must be NULL or a live connection.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_interrupt(db: *mut sqlite3) {
    if db.is_null() {
        return;
    }
    // SAFETY: db is a live handle per the caller contract.
    unsafe { &mut *db }.interrupted = true;
}

/// Registers a busy-handler callback (`sqlite3_busy_handler`).
///
/// The callback is stored and called with `arg` when a statement step reports
/// `SQLITE_BUSY`: a non-zero return retries the statement. A NULL callback
/// removes the handler. Returns `SQLITE_OK`.
///
/// # Safety
///
/// `db` must be NULL or a live connection; `callback` must be NULL or a valid
/// function pointer and `arg` must stay valid while it is registered.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_busy_handler(
    db: *mut sqlite3,
    callback: Option<unsafe extern "C" fn(*mut c_void) -> c_int>,
    arg: *mut c_void,
) -> c_int {
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    db.busy_handler = callback;
    db.busy_arg = arg;
    SQLITE_OK
}

/// Enables or disables extended result codes (`sqlite3_extended_result_codes`).
///
/// The engine only produces primary codes, so this is recorded and returned
/// by `sqlite3_errcode` unchanged; `sqlite3_extended_errcode` is still equal
/// to the primary code.
///
/// # Safety
///
/// `db` must be NULL or a live connection.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_extended_result_codes(db: *mut sqlite3, onoff: c_int) -> c_int {
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: db is a live handle per the caller contract.
    unsafe { &mut *db }.extended_result_codes = onoff != 0;
    SQLITE_OK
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
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_db_readonly(db: *mut sqlite3, name: *const c_char) -> c_int {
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

/// The filename of an open database (`sqlite3_db_filename`).
///
/// Returns the cached NUL-terminated path, or NULL for an unknown database
/// name. `:memory:` connections report the private temporary file the engine
/// uses; an actual in-memory pager would report an empty string.
///
/// # Safety
///
/// `db` must be NULL or a live connection; `name` must be NULL or a valid
/// NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_db_filename(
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
    if db.filename_c.is_none() {
        let path = db
            .backing_path()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        db.filename_c = Some(cstring(path));
    }
    db.filename_c
        .as_ref()
        .map_or(core::ptr::null(), |name| name.as_ptr())
}

/// The OS error of the most recent I/O failure (`sqlite3_system_errno`).
///
/// The engine's `Error::Io` value is not retained on the connection, so this
/// returns 0.
///
/// # Safety
///
/// `db` must be NULL or a live connection.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_system_errno(db: *mut sqlite3) -> c_int {
    let _ = db;
    0
}

/// Byte offset of the most recent syntax error (`sqlite3_error_offset`).
///
/// The engine does not report token offsets, so this returns -1 ("no
/// offset available").
///
/// # Safety
///
/// `db` must be NULL or a live connection.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_error_offset(db: *mut sqlite3) -> c_int {
    let _ = db;
    -1
}
