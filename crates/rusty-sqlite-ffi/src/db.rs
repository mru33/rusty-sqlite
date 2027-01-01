//! Connection handle and the `sqlite3_open*`/`sqlite3_close` family.

use core::ffi::{c_char, c_int, c_void};
use std::{
    collections::HashMap,
    ffi::{CStr, CString},
    path::Path,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use rusty_sqlite::storage::pager::Pager;

use crate::value::utf16_native_nul;

use crate::{
    SQLITE_OPEN_CREATE, SQLITE_OPEN_MEMORY, SQLITE_OPEN_READONLY, SQLITE_OPEN_READWRITE,
    SQLITE_OPEN_URI,
    error::{
        SQLITE_BUSY, SQLITE_CANTOPEN, SQLITE_ERROR, SQLITE_MISUSE, SQLITE_NOMEM, SQLITE_OK,
        code_for, cstring, errstr_bytes,
    },
    func::{CollationEntry, FunctionEntry},
    hooks::{CommitHook, PreupdateHook, RollbackHook, UpdateHook, WalHook},
    stmt::sqlite3_stmt,
};

/// A database connection, the C-side `sqlite3` handle.
///
/// Created by [`sqlite3_open`]/[`sqlite3_open_v2`] and destroyed by
/// [`sqlite3_close`]. Statements prepared on it borrow it through a raw
/// pointer; finalize every statement before closing.
pub struct sqlite3 {
    pub(crate) pager: Option<Pager>,
    pub(crate) last_error: CString,
    pub(crate) last_code: c_int,
    /// Byte offset reported by `sqlite3_error_offset`, or -1.
    pub(crate) last_error_offset: c_int,
    /// OS error number reported by `sqlite3_system_errno`.
    pub(crate) last_system_errno: c_int,
    /// Rows changed by the most recent INSERT/UPDATE/DELETE (`sqlite3_changes`).
    pub(crate) changes: i64,
    /// Sum of every reported change on this connection (`sqlite3_total_changes`).
    pub(crate) total_changes: i64,
    /// Rowid of the most recent successful insert (`sqlite3_last_insert_rowid`).
    pub(crate) last_insert_rowid: i64,
    /// Busy timeout in milliseconds (`sqlite3_busy_timeout`).
    pub(crate) busy_timeout_ms: c_int,
    /// Application busy handler (`sqlite3_busy_handler`).
    pub(crate) busy_handler: Option<unsafe extern "C" fn(*mut c_void, c_int) -> c_int>,
    /// Argument passed to the busy handler.
    pub(crate) busy_arg: *mut c_void,
    /// Functions registered through `sqlite3_create_function_v2`.
    pub(crate) functions: HashMap<(String, c_int, c_int), FunctionEntry>,
    /// Collations registered through `sqlite3_create_collation_v2`.
    pub(crate) collations: HashMap<String, CollationEntry>,
    /// Per-connection limits (`sqlite3_limit`), indexed by limit id.
    pub(crate) limits: [c_int; crate::config::LIMIT_COUNT],
    /// Boolean configuration switches set through `sqlite3_db_config`.
    pub(crate) config: HashMap<c_int, c_int>,
    /// Set by `sqlite3_interrupt`; shared with the pager so the statement
    /// currently running stops between operations, not just the next one.
    pub(crate) interrupted: Arc<AtomicBool>,
    /// Progress callback and its argument (`sqlite3_progress_handler`).
    pub(crate) progress_handler: Option<(unsafe extern "C" fn(*mut c_void) -> c_int, *mut c_void)>,
    /// Operations between two progress callbacks (`sqlite3_progress_handler`
    /// `N`); zero disables the handler.
    pub(crate) progress_ops: c_int,
    /// Event mask, callback and argument of `sqlite3_trace_v2`.
    pub(crate) trace_v2: Option<(u32, crate::hooks::TraceCallback, *mut c_void)>,
    /// Legacy trace callback and argument (`sqlite3_trace`).
    pub(crate) trace_legacy:
        Option<(unsafe extern "C" fn(*mut c_void, *const c_char), *mut c_void)>,
    /// Legacy profile callback and argument (`sqlite3_profile`).
    pub(crate) profile_legacy:
        Option<(unsafe extern "C" fn(*mut c_void, *const c_char, u64), *mut c_void)>,
    /// Auto-vacuum page-count callback (`sqlite3_autovacuum_pages`).
    pub(crate) autovacuum_pages: Option<crate::config::AutovacuumEntry>,
    /// Unknown-collation callback (`sqlite3_collation_needed`), its argument
    /// and whether it expects a UTF-16 name.
    pub(crate) collation_needed: Option<(crate::func::CollationNeededCallback, *mut c_void, bool)>,
    /// Whether `sqlite3_errcode` should report extended codes.
    pub(crate) extended_result_codes: bool,
    /// Update hook and its argument.
    pub(crate) update_hook: Option<UpdateHook>,
    /// Commit hook and its argument.
    pub(crate) commit_hook: Option<CommitHook>,
    /// Rollback hook and its argument.
    pub(crate) rollback_hook: Option<RollbackHook>,
    /// WAL hook and its argument.
    pub(crate) wal_hook: Option<WalHook>,
    /// Pre-update hook and its argument.
    pub(crate) preupdate_hook: Option<PreupdateHook>,
    /// `sqlite3_wal_autocheckpoint` value in pages (0 disables).
    pub(crate) wal_autocheckpoint: c_int,
    /// Buffer handed to `sqlite3_deserialize` with FREEONCLOSE, released
    /// when the connection closes.
    pub(crate) deserialize_buffer: *mut c_void,
    /// Cached NUL-terminated backing path for `sqlite3_db_filename`.
    pub(crate) filename_object: *mut c_char,
    /// Head of the doubly linked list of prepared statements that have not
    /// been finalized yet (`sqlite3_next_stmt`, `sqlite3_close`).
    pub(crate) stmts: *mut sqlite3_stmt,
    /// Statement currently being stepped by `sqlite3_exec_inner` while its
    /// row callback runs, or NULL. Owned by the connection so it stays
    /// readable after the callback finalizes (and frees) that statement.
    pub(crate) exec_active_stmt: *mut sqlite3_stmt,
    /// Set by `sqlite3_finalize` when it frees `exec_active_stmt` from
    /// inside the exec row callback; `sqlite3_exec_inner` checks this
    /// before touching the statement again.
    pub(crate) exec_stmt_finalized: bool,
    /// Set by `sqlite3_close_v2` while statements are still alive: the
    /// connection is freed when the last statement is finalized.
    pub(crate) zombie: bool,
    /// Cached UTF-16 form of `last_error` for `sqlite3_errmsg16`.
    pub(crate) last_error16: Option<Vec<u8>>,
    /// Named client data (`sqlite3_get_clientdata`) with its destructors.
    pub(crate) clientdata:
        HashMap<CString, (*mut c_void, Option<unsafe extern "C" fn(*mut c_void)>)>,
    /// Cached declared type and collation strings returned by
    /// `sqlite3_table_column_metadata`, keyed by (table, column).
    pub(crate) metadata_cache: HashMap<(String, String), (Option<CString>, CString)>,
    /// Authorizer callback and argument (`sqlite3_set_authorizer`).
    pub(crate) authorizer: Option<(crate::authorize::AuthorizerFn, *mut c_void)>,
    /// Live session objects attached to this connection.
    pub(crate) sessions: Vec<*mut crate::session::sqlite3_session>,
    /// Live blob handles referring to this connection.
    pub(crate) blobs: Vec<*mut crate::blob::sqlite3_blob>,
    /// Live backup handles referring to this connection (as source or
    /// destination).
    pub(crate) backups: Vec<*mut crate::backup::sqlite3_backup>,
    /// Whether `sqlite3_load_extension` (and `sqlite3_enable_load_extension`)
    /// enabled the C API loader.
    pub(crate) load_extension_enabled: bool,
    /// Whether the SQL `load_extension()` function is enabled.
    pub(crate) load_extension_sql_enabled: bool,
    /// Handles returned by the dynamic loader for loaded extensions, closed
    /// when the connection is destroyed.
    pub(crate) extension_handles: Vec<*mut c_void>,
}

impl Drop for sqlite3 {
    fn drop(&mut self) {
        self.reset_filename_object();
        // Stop resolving the collations before their xDestroy runs.
        for name in self.collations.keys() {
            rusty_sqlite::storage::record::unregister_collation(name);
        }
        // Run function/collation/autovacuum destructors while the extension
        // libraries that may have supplied them are still loaded.
        self.functions.clear();
        self.collations.clear();
        self.autovacuum_pages = None;
        for (_, (pointer, destructor)) in self.clientdata.drain() {
            if let Some(destructor) = destructor
                && !pointer.is_null()
            {
                // SAFETY: the destructor was registered with this pointer and
                // runs once, when the entry is replaced or the connection dies.
                unsafe { destructor(pointer) };
            }
        }
        if !self.deserialize_buffer.is_null() {
            // The pointer was accepted from sqlite3_deserialize with
            // SQLITE_DESERIALIZE_FREEONCLOSE, which promises it came from the
            // sqlite3_malloc family (freed by our allocator).
            crate::memory::free_raw(self.deserialize_buffer);
            self.deserialize_buffer = std::ptr::null_mut();
        }
        crate::extension::close_extension_handles(&mut self.extension_handles);
    }
}

impl sqlite3 {
    pub(crate) fn new() -> Self {
        Self {
            pager: None,
            last_error: cstring("not an error"),
            last_code: SQLITE_OK,
            last_error_offset: -1,
            last_system_errno: 0,
            changes: 0,
            total_changes: 0,
            last_insert_rowid: 0,
            busy_timeout_ms: 0,
            busy_handler: None,
            busy_arg: std::ptr::null_mut(),
            functions: HashMap::new(),
            collations: HashMap::new(),
            limits: crate::config::default_limits(),
            config: HashMap::new(),
            interrupted: Arc::new(AtomicBool::new(false)),
            progress_handler: None,
            progress_ops: 0,
            trace_v2: None,
            trace_legacy: None,
            profile_legacy: None,
            autovacuum_pages: None,
            collation_needed: None,
            extended_result_codes: false,
            update_hook: None,
            commit_hook: None,
            rollback_hook: None,
            wal_hook: None,
            preupdate_hook: None,
            wal_autocheckpoint: 1000,
            deserialize_buffer: std::ptr::null_mut(),
            filename_object: std::ptr::null_mut(),
            stmts: std::ptr::null_mut(),
            exec_active_stmt: std::ptr::null_mut(),
            exec_stmt_finalized: false,
            zombie: false,
            last_error16: None,
            clientdata: HashMap::new(),
            metadata_cache: HashMap::new(),
            authorizer: None,
            sessions: Vec::new(),
            blobs: Vec::new(),
            backups: Vec::new(),
            load_extension_enabled: false,
            load_extension_sql_enabled: false,
            extension_handles: Vec::new(),
        }
    }

    /// Whether any live handle (statement, blob, backup or session) still
    /// refers to this connection.
    pub(crate) fn has_live_handles(&self) -> bool {
        !self.stmts.is_null()
            || !self.sessions.is_empty()
            || !self.blobs.is_empty()
            || !self.backups.is_empty()
    }

    /// Frees the cached filename object, if any.
    pub(crate) fn reset_filename_object(&mut self) {
        if !self.filename_object.is_null() {
            // SAFETY: the object came from sqlite3_create_filename and is
            // freed exactly once.
            unsafe { crate::filename::sqlite3_free_filename(self.filename_object) };
            self.filename_object = std::ptr::null_mut();
        }
    }

    pub(crate) fn set_error(&mut self, code: c_int, message: impl AsRef<str>) {
        self.last_code = code;
        self.last_error = cstring(message);
        self.last_error16 = None;
        self.last_error_offset = -1;
        self.last_system_errno = 0;
    }

    /// Clears the connection's error state after a successful API call.
    pub(crate) fn clear_error(&mut self) {
        self.set_error(SQLITE_OK, "not an error");
    }

    /// Records an engine error with its extended code, byte offset and OS
    /// error, returning the code public API calls should report.
    pub(crate) fn set_engine_error(&mut self, err: &rusty_sqlite::Error) -> c_int {
        let code = crate::error::extended_code_for(err);
        self.last_code = code;
        self.last_error = cstring(crate::error::message_for(err));
        self.last_error16 = None;
        self.last_error_offset = match err {
            rusty_sqlite::Error::Syntax { offset, .. } => {
                c_int::try_from(*offset).unwrap_or(c_int::MAX)
            }
            _ => -1,
        };
        self.last_system_errno = match err {
            rusty_sqlite::Error::Io(error) => error.raw_os_error().unwrap_or(0),
            _ => 0,
        };
        self.visible_code(code)
    }

    /// Records an error and returns the code to report to the C caller.
    pub(crate) fn report_error(&mut self, code: c_int, message: impl AsRef<str>) -> c_int {
        self.set_error(code, message);
        self.visible_code(code)
    }

    /// The code visible to the C caller under the current
    /// `sqlite3_extended_result_codes` setting.
    pub(crate) fn visible_code(&self, code: c_int) -> c_int {
        if self.extended_result_codes {
            code
        } else {
            code & 0xff
        }
    }

    /// The file backing this connection, or `None` for an in-memory database.
    pub(crate) fn backing_path(&self) -> Option<&Path> {
        self.pager.as_ref().and_then(Pager::path)
    }

    /// Reinstalls the pager execution-control callbacks from the current
    /// connection state.
    ///
    /// Called after opening and whenever `sqlite3_progress_handler` changes.
    /// The interrupt flag is shared (`Arc`) with `sqlite3_interrupt`, so a
    /// running statement sees it between operations.
    /// Invokes the `sqlite3_trace_v2` callback when `event` is masked in.
    ///
    /// `p` and `x` are the event payloads described by the C API.
    pub(crate) fn trace(&mut self, event: u32, p: *mut c_void, x: *mut c_void) {
        if let Some((mask, callback, arg)) = self.trace_v2
            && mask & event != 0
        {
            // SAFETY: the callback and its argument were registered by the C
            // caller and stay valid until replaced; payloads follow the C
            // contract of each event.
            unsafe { callback(event, arg, p, x) };
        }
    }

    /// Invokes the legacy `sqlite3_trace` callback, when registered.
    pub(crate) fn trace_statement(&mut self, sql: *const c_char) {
        if let Some((callback, arg)) = self.trace_legacy {
            // SAFETY: the callback and argument were registered by the C
            // caller and stay valid until replaced; sql is NUL-terminated.
            unsafe { callback(arg, sql) };
        }
    }

    /// Invokes the legacy `sqlite3_profile` callback, when registered.
    pub(crate) fn profile_statement(&mut self, sql: *const c_char, elapsed_ns: u64) {
        if let Some((callback, arg)) = self.profile_legacy {
            // SAFETY: as for `trace_statement`; elapsed is nanoseconds.
            unsafe { callback(arg, sql, elapsed_ns) };
        }
    }

    /// Reinstalls every callback bridge after the pager was replaced or
    /// opened, and drops any cached filename object.
    pub(crate) fn refresh_after_pager_replace(&mut self) {
        self.refresh_exec_control();
        crate::hooks::refresh_change_hooks(self);
        crate::func::refresh_dynamic_functions(self);
        crate::config::refresh_autovacuum_pages(self);
        crate::func::refresh_collation_needed(self);
        self.reset_filename_object();
    }

    pub(crate) fn refresh_exec_control(&mut self) {
        let interrupted = Arc::clone(&self.interrupted);
        let progress =
            self.progress_handler
                .filter(|_| self.progress_ops > 0)
                .map(|(callback, arg)| {
                    Box::new(move || {
                        // SAFETY: the callback was registered by the C caller and
                        // stays valid until it is replaced or the connection dies.
                        unsafe { callback(arg) == 0 }
                    }) as Box<dyn FnMut() -> bool>
                });
        let interval = u32::try_from(self.progress_ops).unwrap_or(u32::MAX).max(1);
        if let Some(pager) = self.pager.as_mut() {
            pager.set_exec_control(Some(rusty_sqlite::storage::pager::ExecControl {
                interrupted: Box::new(move || interrupted.load(Ordering::Relaxed)),
                progress,
                interval,
                countdown: interval - 1,
            }));
        }
    }
}

/// Opens a connection. `filename` is `None` for a private temporary
/// database, matching SQLite's `NULL`/empty filename behaviour.
fn open(filename: Option<&str>, flags: c_int) -> (Box<sqlite3>, c_int) {
    let mut handle = Box::new(sqlite3::new());

    if flags & SQLITE_OPEN_URI != 0 && filename.is_some_and(|name| name.starts_with("file:")) {
        let message = "URI filenames are not supported yet";
        handle.set_error(SQLITE_CANTOPEN, message);
        return (handle, SQLITE_CANTOPEN);
    }

    let readonly = flags & SQLITE_OPEN_READONLY != 0 && flags & SQLITE_OPEN_READWRITE == 0;
    let in_memory = filename.is_none()
        || filename == Some("")
        || filename == Some(":memory:")
        || flags & SQLITE_OPEN_MEMORY != 0;

    let result = if in_memory {
        Pager::open_memory()
    } else {
        let path = Path::new(filename.unwrap_or_default());
        if readonly {
            Pager::open(path)
        } else {
            Pager::open_or_create(path)
        }
    };

    match result {
        Ok(pager) => {
            handle.pager = Some(pager);
            handle.refresh_after_pager_replace();
            let db_pointer: *mut sqlite3 = &mut *handle;
            crate::extension::install_load_extension_sql(db_pointer);
            let auto_code = crate::extension::run_auto_extensions(db_pointer);
            if auto_code != SQLITE_OK {
                return (handle, auto_code);
            }
            (handle, SQLITE_OK)
        }
        Err(err) => {
            let code = code_for(&err);
            // A missing file in read-only mode is the usual "cannot open",
            // not a generic logic error.
            let code = if code == crate::error::SQLITE_IOERR {
                SQLITE_CANTOPEN
            } else {
                crate::error::extended_code_for(&err)
            };
            handle.set_engine_error(&err);
            handle.last_code = code;
            let visible = handle.visible_code(code);
            (handle, visible)
        }
    }
}

/// Converts an optional C filename into a UTF-8 string.
///
/// # Safety
///
/// `filename` must be either NULL or a valid NUL-terminated C string.
unsafe fn filename_str(filename: *const c_char) -> Result<Option<String>, ()> {
    if filename.is_null() {
        return Ok(None);
    }
    // SAFETY: the caller guarantees a valid NUL-terminated string.
    let bytes = unsafe { CStr::from_ptr(filename) }.to_bytes();
    std::str::from_utf8(bytes)
        .map(|name| Some(name.to_owned()))
        .map_err(|_| ())
}

/// Opens a database connection (`sqlite3_open`).
///
/// # Safety
///
/// `filename` must be NULL or a valid NUL-terminated C string, and `pp_db`
/// must be NULL or point to writable storage for one pointer.
unsafe fn sqlite3_open_inner(filename: *const c_char, pp_db: *mut *mut sqlite3) -> c_int {
    // SAFETY: forwarded contract from the caller.
    unsafe {
        sqlite3_open_v2(
            filename,
            pp_db,
            SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE,
            std::ptr::null(),
        )
    }
}

/// Panic-guarded `sqlite3_open` entry point. A Rust panic from the engine is
/// converted to `SQLITE_ERROR` instead of unwinding across the C ABI.
///
/// # Safety
///
/// The caller must uphold the same contract as `sqlite3_open_inner`:
/// `filename` must be NULL or a valid NUL-terminated C string, and `pp_db`
/// must be NULL or point to writable storage for one pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_open(filename: *const c_char, pp_db: *mut *mut sqlite3) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe {
        sqlite3_open_inner(filename, pp_db)
    })
}

unsafe fn sqlite3_open_v2_inner(
    filename: *const c_char,
    pp_db: *mut *mut sqlite3,
    flags: c_int,
    _z_vfs: *const c_char,
) -> c_int {
    if pp_db.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: pp_db is non-null and writable per the caller contract.
    unsafe { *pp_db = std::ptr::null_mut() };

    // SAFETY: filename is NULL or a valid C string per the caller contract.
    let name = match unsafe { filename_str(filename) } {
        Ok(name) => name,
        Err(()) => {
            let (mut handle, code) = open(None, flags);
            handle.set_error(SQLITE_CANTOPEN, "filename is not valid UTF-8");
            // SAFETY: pp_db is non-null and writable.
            unsafe { *pp_db = Box::into_raw(handle) };
            return code;
        }
    };

    let (handle, code) = open(name.as_deref(), flags);
    // SAFETY: pp_db is non-null and writable.
    unsafe { *pp_db = Box::into_raw(handle) };
    code
}

/// Opens a database connection with flags (`sqlite3_open_v2`).
///
/// `z_vfs` is accepted and ignored; only the engine's default pager is
/// available. `SQLITE_OPEN_URI` filenames are refused for now.
///
/// # Safety
///
/// `filename` must be NULL or a valid NUL-terminated C string, `z_vfs`
/// must be NULL or a valid NUL-terminated C string, and `pp_db` must be
/// NULL or point to writable storage for one pointer.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_open_v2(
    filename: *const c_char,
    pp_db: *mut *mut sqlite3,
    flags: c_int,
    _z_vfs: *const c_char,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_open_v2_inner(filename, pp_db, flags, _z_vfs) })
}

unsafe fn sqlite3_open16_inner(
    filename: *const c_void,
    pp_db: *mut *mut sqlite3,
) -> c_int {
    if pp_db.is_null() {
        return SQLITE_MISUSE;
    }
    if filename.is_null() {
        // SAFETY: pp_db is writable per the guard above.
        return unsafe { sqlite3_open(std::ptr::null(), pp_db) };
    }
    let mut units = Vec::new();
    let mut index = 0usize;
    loop {
        // Bound the scan and the Vec growth so a missing terminator cannot
        // make open16 read or allocate without limit.
        if !crate::utf16_scan_within_limit(index, crate::MAX_UTF16_UNITS) {
            // Mirror the invalid-encoding path: still hand back a connection
            // carrying the error, as sqlite3_open16 does.
            // SAFETY: pp_db is writable and sqlite3_open accepts a NULL name.
            let code = unsafe { sqlite3_open(std::ptr::null(), pp_db) };
            if !pp_db.is_null() {
                // SAFETY: the connection was just created (or is NULL on failure).
                let handle = unsafe { *pp_db };
                if !handle.is_null() {
                    unsafe {
                        (*handle).set_error(SQLITE_ERROR, "UTF-16 filename is too long");
                    }
                }
            }
            return if code == SQLITE_OK {
                SQLITE_ERROR
            } else {
                code
            };
        }
        // SAFETY: filename is a NUL-terminated UTF-16 string per the contract.
        let unit = unsafe { filename.cast::<u16>().add(index).read() };
        if unit == 0 {
            break;
        }
        units.push(unit);
        index += 1;
    }
    let Some(name) = String::from_utf16(&units).ok() else {
        // SAFETY: pp_db is writable and sqlite3_open accepts a NULL filename.
        let code = unsafe { sqlite3_open(std::ptr::null(), pp_db) };
        if !pp_db.is_null() {
            // SAFETY: the connection was just created (or is NULL on failure).
            let handle = unsafe { *pp_db };
            if !handle.is_null() {
                unsafe { (*handle).set_error(SQLITE_CANTOPEN, "filename is not valid UTF-16") };
            }
        }
        return if code == SQLITE_OK {
            SQLITE_CANTOPEN
        } else {
            code
        };
    };
    let name = CString::new(name).unwrap_or_default();
    // SAFETY: name is a valid C string and pp_db is writable.
    unsafe {
        sqlite3_open_v2(
            name.as_ptr(),
            pp_db,
            SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE,
            std::ptr::null(),
        )
    }
}

/// Opens a connection from a UTF-16 filename (`sqlite3_open16`).
///
/// Like `sqlite3_open`, it always requests a read/write connection that is
/// created when missing; there is no flags or VFS argument in this API.
///
/// # Safety
///
/// `filename` must be NULL or a NUL-terminated UTF-16 string in native byte
/// order, and `pp_db` must be NULL or writable for one pointer.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_open16(
    filename: *const c_void,
    pp_db: *mut *mut sqlite3,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_open16_inner(filename, pp_db) })
}

/// Frees a connection that was marked as a zombie by
/// [`sqlite3_close_v2`], once its last statement, blob, backup and session
/// handle is gone.
///
/// # Safety
///
/// `db` must be NULL or a live connection handle.
pub(crate) unsafe fn finish_zombie(db: *mut sqlite3) {
    if db.is_null() {
        return;
    }
    // SAFETY: db is a live handle per the caller contract.
    let handle = unsafe { &mut *db };
    if !handle.zombie || handle.has_live_handles() {
        return;
    }
    handle.trace(
        crate::hooks::SQLITE_TRACE_CLOSE,
        db.cast(),
        std::ptr::null_mut(),
    );
    // SAFETY: the connection is unreachable from C after close_v2 and has no
    // live handles left, so this is the single owning Box.
    drop(unsafe { Box::from_raw(db) });
}

/// Closes a connection and frees it (`sqlite3_close`).
///
/// Returns `SQLITE_BUSY` and leaves the connection open when there are
/// unfinalized statements, open blob handles, unfinished backups or live
/// sessions, like SQLite. Returns `SQLITE_OK` for a NULL handle.
///
/// # Safety
///
/// `db` must be NULL or a pointer returned by `sqlite3_open*` that has not
/// been closed yet.
unsafe fn sqlite3_close_inner(db: *mut sqlite3) -> c_int {
    if db.is_null() {
        return SQLITE_OK;
    }
    // SAFETY: db is a live handle per the caller contract.
    let handle = unsafe { &mut *db };
    if handle.has_live_handles() {
        handle.set_error(
            SQLITE_BUSY,
            "unable to close due to unfinalized statements or unfinished backups",
        );
        return SQLITE_BUSY;
    }
    handle.trace(
        crate::hooks::SQLITE_TRACE_CLOSE,
        db.cast(),
        std::ptr::null_mut(),
    );
    // SAFETY: db came from Box::into_raw, has no live handles, and is
    // closed once per contract.
    drop(unsafe { Box::from_raw(db) });
    SQLITE_OK
}

/// Panic-guarded `sqlite3_close` entry point. A Rust panic from the engine is
/// converted to `SQLITE_ERROR` instead of unwinding across the C ABI.
///
/// # Safety
///
/// The caller must uphold the same contract as `sqlite3_close_inner`:
/// `db` must be NULL or a pointer returned by `sqlite3_open*` that has not
/// been closed yet.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_close(db: *mut sqlite3) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe {
        sqlite3_close_inner(db)
    })
}

unsafe fn sqlite3_close_v2_inner(db: *mut sqlite3) -> c_int {
    if db.is_null() {
        return SQLITE_OK;
    }
    // SAFETY: db is a live handle per the caller contract.
    let handle = unsafe { &mut *db };
    if handle.has_live_handles() {
        handle.zombie = true;
        return SQLITE_OK;
    }
    // SAFETY: forwarded contract from the caller.
    unsafe { sqlite3_close(db) }
}

/// Closes a connection, deferring the actual free until all statements,
/// blobs, backups and sessions are gone (`sqlite3_close_v2`).
///
/// # Safety
///
/// `db` must be NULL or a pointer returned by `sqlite3_open*` that has not
/// been closed yet.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_close_v2(db: *mut sqlite3) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_close_v2_inner(db) })
}

unsafe fn sqlite3_next_stmt_inner(
    db: *mut sqlite3,
    stmt: *mut sqlite3_stmt,
) -> *mut sqlite3_stmt {
    if db.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: db is a live handle per the caller contract.
    let handle = unsafe { &*db };
    if stmt.is_null() {
        handle.stmts
    } else {
        // SAFETY: stmt is a live statement per the caller contract.
        unsafe { (*stmt).next }
    }
}

/// Iterates over the statements of a connection (`sqlite3_next_stmt`).
///
/// Passing NULL for `stmt` returns the first statement; passing the previous
/// result returns the next one; NULL means there are no more.
///
/// # Safety
///
/// `db` must be NULL or a live connection, and `stmt` must be NULL or a
/// statement of that connection that is still alive.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_next_stmt(
    db: *mut sqlite3,
    stmt: *mut sqlite3_stmt,
) -> *mut sqlite3_stmt {
    crate::ffi_catch_unwind(core::ptr::null_mut(), || unsafe { sqlite3_next_stmt_inner(db, stmt) })
}

unsafe fn sqlite3_db_name_inner(db: *mut sqlite3, n: c_int) -> *const c_char {
    if db.is_null() {
        return std::ptr::null();
    }
    match n {
        0 => c"main".as_ptr(),
        1 => c"temp".as_ptr(),
        _ => std::ptr::null(),
    }
}

/// Name of the database schema at index `n` (`sqlite3_db_name`).
///
/// Returns `"main"` for index 0 and `"temp"` for index 1, matching the
/// fixed schema slots SQLite always exposes. Other indices return NULL. The
/// returned pointer has static lifetime.
///
/// # Safety
///
/// `db` must be NULL or a live connection.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_db_name(db: *mut sqlite3, n: c_int) -> *const c_char {
    crate::ffi_catch_unwind(core::ptr::null(), || unsafe { sqlite3_db_name_inner(db, n) })
}

unsafe fn sqlite3_errmsg_inner(db: *mut sqlite3) -> *const c_char {
    if db.is_null() {
        return c"out of memory".as_ptr();
    }
    // SAFETY: db is a live handle per the caller contract.
    unsafe { &*db }.last_error.as_ptr()
}

/// The most recent error message for a connection (`sqlite3_errmsg`).
///
/// The returned pointer is owned by the connection and stays valid until the
/// next error or until the connection is closed.
///
/// # Safety
///
/// `db` must be NULL or a live connection handle.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_errmsg(db: *mut sqlite3) -> *const c_char {
    crate::ffi_catch_unwind(core::ptr::null(), || unsafe { sqlite3_errmsg_inner(db) })
}

/// Cached UTF-16 "out of memory" for a NULL connection.
static NULL_ERRMSG16: OnceLock<Vec<u8>> = OnceLock::new();

unsafe fn sqlite3_errmsg16_inner(db: *mut sqlite3) -> *const c_void {
    if db.is_null() {
        return NULL_ERRMSG16
            .get_or_init(|| utf16_native_nul("out of memory"))
            .as_ptr()
            .cast();
    }
    // SAFETY: db is a live handle per the caller contract.
    let handle = unsafe { &mut *db };
    if handle.last_error16.is_none() {
        let text = handle.last_error.to_string_lossy();
        handle.last_error16 = Some(utf16_native_nul(&text));
    }
    handle
        .last_error16
        .as_ref()
        .map_or(std::ptr::null(), |bytes| bytes.as_ptr().cast())
}

/// The most recent error message as UTF-16 (`sqlite3_errmsg16`).
///
/// The pointer is owned by the connection and valid until the next error.
///
/// # Safety
///
/// `db` must be NULL or a live connection handle.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_errmsg16(db: *mut sqlite3) -> *const c_void {
    crate::ffi_catch_unwind(core::ptr::null(), || unsafe { sqlite3_errmsg16_inner(db) })
}

unsafe fn sqlite3_errcode_inner(db: *mut sqlite3) -> c_int {
    if db.is_null() {
        return SQLITE_NOMEM;
    }
    // SAFETY: db is a live handle per the caller contract.
    let handle = unsafe { &*db };
    handle.visible_code(handle.last_code)
}

/// The primary result code of the most recent error (`sqlite3_errcode`).
///
/// # Safety
///
/// `db` must be NULL or a live connection handle.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_errcode(db: *mut sqlite3) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_errcode_inner(db) })
}

unsafe fn sqlite3_extended_errcode_inner(db: *mut sqlite3) -> c_int {
    if db.is_null() {
        return SQLITE_NOMEM;
    }
    // SAFETY: db is a live handle per the caller contract.
    unsafe { &*db }.last_code
}

/// The extended result code of the most recent error
/// (`sqlite3_extended_errcode`).
///
/// Always reports the extended code, regardless of
/// `sqlite3_extended_result_codes`.
///
/// # Safety
///
/// `db` must be NULL or a live connection handle.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_extended_errcode(db: *mut sqlite3) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_extended_errcode_inner(db) })
}

fn sqlite3_errstr_inner(code: c_int) -> *const c_char {
    errstr_bytes(code).as_ptr().cast::<c_char>()
}

/// A static English description of a result code (`sqlite3_errstr`).
///
/// Safety: Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_errstr(code: c_int) -> *const c_char {
    crate::ffi_catch_unwind(core::ptr::null(), || sqlite3_errstr_inner(code))
}

unsafe fn sqlite3_changes_inner(db: *mut sqlite3) -> c_int {
    if db.is_null() {
        return 0;
    }
    // SAFETY: db is a live handle per the caller contract.
    let changes = unsafe { &*db }.changes;
    c_int::try_from(changes).unwrap_or(c_int::MAX)
}

/// Rows changed by the most recent INSERT/UPDATE/DELETE (`sqlite3_changes`).
///
/// The engine does not report a change count, so the FFI layer derives it
/// from the statement's `RETURNING` rows (it executes tracked DML with an
/// appended `RETURNING rowid`). Other statements leave the value unchanged,
/// as SQLite specifies. `NULL` returns 0.
///
/// # Safety
///
/// `db` must be NULL or a live connection handle.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_changes(db: *mut sqlite3) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_changes_inner(db) })
}

unsafe fn sqlite3_changes64_inner(db: *mut sqlite3) -> i64 {
    if db.is_null() {
        return 0;
    }
    // SAFETY: db is a live handle per the caller contract.
    unsafe { &*db }.changes
}

/// Like [`sqlite3_changes`] but 64-bit (`sqlite3_changes64`).
///
/// # Safety
///
/// `db` must be NULL or a live connection handle.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_changes64(db: *mut sqlite3) -> i64 {
    crate::ffi_catch_unwind(0i64, || unsafe { sqlite3_changes64_inner(db) })
}

unsafe fn sqlite3_total_changes_inner(db: *mut sqlite3) -> c_int {
    if db.is_null() {
        return 0;
    }
    // SAFETY: db is a live handle per the caller contract.
    let total = unsafe { &*db }.total_changes;
    c_int::try_from(total).unwrap_or(c_int::MAX)
}

/// Total rows changed on this connection (`sqlite3_total_changes`).
///
/// # Safety
///
/// `db` must be NULL or a live connection handle.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_total_changes(db: *mut sqlite3) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_total_changes_inner(db) })
}

unsafe fn sqlite3_total_changes64_inner(db: *mut sqlite3) -> i64 {
    if db.is_null() {
        return 0;
    }
    // SAFETY: db is a live handle per the caller contract.
    unsafe { &*db }.total_changes
}

/// Like [`sqlite3_total_changes`] but 64-bit (`sqlite3_total_changes64`).
///
/// # Safety
///
/// `db` must be NULL or a live connection handle.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_total_changes64(db: *mut sqlite3) -> i64 {
    crate::ffi_catch_unwind(0i64, || unsafe { sqlite3_total_changes64_inner(db) })
}

unsafe fn sqlite3_last_insert_rowid_inner(db: *mut sqlite3) -> i64 {
    if db.is_null() {
        return 0;
    }
    // SAFETY: db is a live handle per the caller contract.
    unsafe { &*db }.last_insert_rowid
}

/// Rowid of the most recent successful insert (`sqlite3_last_insert_rowid`).
///
/// Tracked through the `RETURNING rowid` rows the FFI layer requests for
/// ordinary rowid-table inserts. Inserts the engine cannot return a rowid
/// for (WITHOUT ROWID tables, views) leave the previous value in place,
/// matching SQLite's "not modified" wording.
///
/// # Safety
///
/// `db` must be NULL or a live connection handle.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_last_insert_rowid(db: *mut sqlite3) -> i64 {
    crate::ffi_catch_unwind(0i64, || unsafe { sqlite3_last_insert_rowid_inner(db) })
}

unsafe fn sqlite3_set_last_insert_rowid_inner(db: *mut sqlite3, rowid: i64) {
    if db.is_null() {
        return;
    }
    // SAFETY: db is a live handle per the caller contract.
    unsafe { &mut *db }.last_insert_rowid = rowid;
}

/// Overrides the value returned by [`sqlite3_last_insert_rowid`]
/// (`sqlite3_set_last_insert_rowid`).
///
/// # Safety
///
/// `db` must be NULL or a live connection handle.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_set_last_insert_rowid(db: *mut sqlite3, rowid: i64) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_set_last_insert_rowid_inner(db, rowid) })
}

unsafe fn sqlite3_busy_timeout_inner(db: *mut sqlite3, milliseconds: c_int) -> c_int {
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: db is a live handle per the caller contract.
    let handle = unsafe { &mut *db };
    handle.busy_timeout_ms = milliseconds.max(0);
    if let Some(pager) = handle.pager.as_mut() {
        // Let retry_busy own waits so interrupt checks run between retries.
        pager.set_lock_timeout(Some(std::time::Duration::ZERO));
    }
    // sqlite3_busy_timeout replaces any previously registered busy handler.
    handle.busy_handler = None;
    handle.busy_arg = std::ptr::null_mut();
    SQLITE_OK
}

/// Sets how long a locked database is retried before giving up
/// (`sqlite3_busy_timeout`).
///
/// The timeout is consulted when a statement step reports `SQLITE_BUSY`
/// (sleeping one millisecond between retries until the timeout elapses or
/// `sqlite3_interrupt` is called). The pager's lock timeout is set to zero so
/// lock contention returns `SQLITE_BUSY` to the retry loop instead of blocking
/// inside the OS. A non-positive timeout disables retries. Calling this always
/// clears any busy handler previously installed with `sqlite3_busy_handler`,
/// matching SQLite (a timeout installs its own handler).
///
/// # Safety
///
/// `db` must be NULL or a live connection handle.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_busy_timeout(db: *mut sqlite3, milliseconds: c_int) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_busy_timeout_inner(db, milliseconds) })
}
