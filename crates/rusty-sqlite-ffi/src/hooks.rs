//! Callback registration: update, commit, rollback, WAL, pre-update and
//! trace-v2 hooks.
//!
//! The pager reports row changes, about-to-change row images, transaction
//! end and WAL appends through [`ChangeHooks`], and the bridge below calls
//! the registered C functions. Trace callbacks are driven by the statement
//! execution path in `stmt.rs`.
//!
//! As SQLite documents, a hook callback must not modify the database
//! connection that invoked it.

use core::ffi::{c_char, c_int, c_void};
use std::ffi::CString;

use rusty_sqlite::storage::pager::{ChangeHooks, ChangeOp, PreupdateEvent};

use crate::{
    SQLITE_ERROR, SQLITE_MISUSE, SQLITE_OK, SQLITE_RANGE, db::sqlite3, value::sqlite3_value,
};

/// Trace event: a statement is about to run (`sqlite3_trace_v2`).
pub const SQLITE_TRACE_STMT: u32 = 0x01;
/// Trace event: a statement finished, with its elapsed nanoseconds.
pub const SQLITE_TRACE_PROFILE: u32 = 0x02;
/// Trace event: a result row is ready.
pub const SQLITE_TRACE_ROW: u32 = 0x04;
/// Trace event: a connection is closing.
pub const SQLITE_TRACE_CLOSE: u32 = 0x08;

/// Operation code passed to the update hook: a row was deleted.
pub const SQLITE_DELETE: c_int = 9;
/// Operation code passed to the update hook: a row was inserted.
pub const SQLITE_INSERT: c_int = 18;
/// Operation code passed to the update hook: a row was updated.
pub const SQLITE_UPDATE: c_int = 23;

/// An update-hook callback (`xUpdate`).
pub type UpdateCallback =
    unsafe extern "C" fn(*mut c_void, c_int, *const c_char, *const c_char, i64);
/// A commit-hook callback (`xCommit`).
pub type CommitCallback = unsafe extern "C" fn(*mut c_void) -> c_int;
/// A rollback-hook callback (`xRollback`).
pub type RollbackCallback = unsafe extern "C" fn(*mut c_void);
/// A WAL-hook callback (`xWal`).
pub type WalCallback =
    unsafe extern "C" fn(*mut c_void, *mut sqlite3, *const c_char, c_int) -> c_int;
/// A trace callback (`xTrace` of `sqlite3_trace_v2`).
pub type TraceCallback = unsafe extern "C" fn(u32, *mut c_void, *mut c_void, *mut c_void) -> c_int;
/// A pre-update-hook callback (`xPreupdate`).
///
/// `i_key1` is the initial rowid (undefined for inserts) and `i_key2` the
/// final rowid (undefined for deletes).
pub type PreupdateCallback =
    unsafe extern "C" fn(*mut c_void, *mut sqlite3, c_int, *const c_char, *const c_char, i64, i64);

/// A registered update hook.
pub struct UpdateHook {
    pub(crate) callback: UpdateCallback,
    pub(crate) arg: *mut c_void,
}

/// A registered commit hook.
pub struct CommitHook {
    pub(crate) callback: CommitCallback,
    pub(crate) arg: *mut c_void,
}

/// A registered rollback hook.
pub struct RollbackHook {
    pub(crate) callback: RollbackCallback,
    pub(crate) arg: *mut c_void,
}

/// Forwards pager notifications to the C hooks registered on a connection.
struct ChangeHookBridge {
    /// Connection passed to the pre-update callback; stable for the life of
    /// the handle.
    db: *mut sqlite3,
    /// Sessions recording changes on this connection.
    sessions: Vec<*mut crate::session::sqlite3_session>,
    update: Option<(UpdateCallback, *mut c_void)>,
    preupdate: Option<(PreupdateCallback, *mut c_void)>,
    commit: Option<(CommitCallback, *mut c_void)>,
    rollback: Option<(RollbackCallback, *mut c_void)>,
    wal: Option<(WalCallback, *mut c_void)>,
}

/// Row images of the pre-update callback that is currently running.
struct PreupdateState {
    depth: c_int,
    old: Vec<sqlite3_value>,
    new: Vec<sqlite3_value>,
}

thread_local! {
    /// Pointer to the [`PreupdateState`] of the running callback, so the
    /// `sqlite3_preupdate_*` accessors can reach it without `db`.
    static PREUPDATE_STATE: std::cell::Cell<*mut PreupdateState> =
        const { std::cell::Cell::new(std::ptr::null_mut()) };
}

/// The state of the callback currently running, or NULL outside one.
fn preupdate_state() -> *mut PreupdateState {
    PREUPDATE_STATE.with(std::cell::Cell::get)
}

impl ChangeHooks for ChangeHookBridge {
    fn update(&mut self, op: ChangeOp, database: &str, table: &str, rowid: i64) {
        let Some((callback, arg)) = self.update else {
            return;
        };
        let operation = match op {
            ChangeOp::Insert => SQLITE_INSERT,
            ChangeOp::Update => SQLITE_UPDATE,
            ChangeOp::Delete => SQLITE_DELETE,
        };
        let database = CString::new(database).unwrap_or_default();
        let table = CString::new(table).unwrap_or_default();
        // SAFETY: the callback and its argument were registered by the C
        // caller and stay valid while registered; the strings live for the
        // duration of the call.
        unsafe { callback(arg, operation, database.as_ptr(), table.as_ptr(), rowid) };
    }

    fn preupdate(&mut self, event: &PreupdateEvent<'_>) {
        for session in &self.sessions {
            // SAFETY: every pointer is a live session of this connection and
            // is removed from the list when deleted.
            unsafe { crate::session::record_event(*session, event) };
        }
        let Some((callback, arg)) = self.preupdate else {
            return;
        };
        if self.db.is_null() {
            return;
        }
        let operation = match event.op {
            ChangeOp::Insert => SQLITE_INSERT,
            ChangeOp::Update => SQLITE_UPDATE,
            ChangeOp::Delete => SQLITE_DELETE,
        };
        let mut state = Box::new(PreupdateState {
            depth: c_int::try_from(event.depth).unwrap_or(c_int::MAX),
            old: event
                .old
                .map(|values| values.iter().cloned().map(sqlite3_value::new).collect())
                .unwrap_or_default(),
            new: event
                .new
                .map(|values| values.iter().cloned().map(sqlite3_value::new).collect())
                .unwrap_or_default(),
        });
        let state_pointer = (&raw mut *state).cast::<PreupdateState>();
        let database = CString::new(event.database).unwrap_or_default();
        let table = CString::new(event.table).unwrap_or_default();
        let previous = PREUPDATE_STATE.with(|slot| slot.replace(state_pointer));
        // SAFETY: the callback and argument were registered by the C caller
        // and stay valid; the row images live in `state` until it returns.
        unsafe {
            callback(
                arg,
                self.db,
                operation,
                database.as_ptr(),
                table.as_ptr(),
                event.key1,
                event.key2,
            );
        }
        PREUPDATE_STATE.with(|slot| slot.set(previous));
        drop(state);
    }

    fn wal(&mut self, database: &str, frames: u32) -> Option<c_int> {
        let (callback, arg) = self.wal?;
        let database = CString::new(database).unwrap_or_default();
        // SAFETY: the callback and its argument were registered by the C
        // caller and stay valid while registered; db is the connection that
        // registered them.
        Some(unsafe {
            callback(
                arg,
                self.db,
                database.as_ptr(),
                c_int::try_from(frames).unwrap_or(c_int::MAX),
            )
        })
    }

    fn commit(&mut self) -> bool {
        let Some((callback, arg)) = self.commit else {
            return true;
        };
        // SAFETY: as above; a non-zero return converts the commit into a
        // rollback, which the pager does.
        unsafe { callback(arg) == 0 }
    }

    fn rollback(&mut self) {
        let Some((callback, arg)) = self.rollback else {
            return;
        };
        // SAFETY: as above.
        unsafe { callback(arg) };
    }
}

/// Reinstalls the pager change hooks from the callbacks registered on `db`.
pub(crate) fn refresh_change_hooks(db: &mut sqlite3) {
    let db_pointer = db as *mut sqlite3;
    let update = db
        .update_hook
        .as_ref()
        .map(|hook| (hook.callback, hook.arg));
    let preupdate = db
        .preupdate_hook
        .as_ref()
        .map(|hook| (hook.callback, hook.arg));
    let commit = db
        .commit_hook
        .as_ref()
        .map(|hook| (hook.callback, hook.arg));
    let rollback = db
        .rollback_hook
        .as_ref()
        .map(|hook| (hook.callback, hook.arg));
    let wal = db.wal_hook.as_ref().map(|hook| (hook.callback, hook.arg));
    if let Some(pager) = db.pager.as_mut() {
        pager.set_change_hooks(Some(Box::new(ChangeHookBridge {
            db: db_pointer,
            sessions: db.sessions.clone(),
            update,
            preupdate,
            commit,
            rollback,
            wal,
        })));
    }
}

/// A registered WAL hook.
pub struct WalHook {
    #[allow(dead_code)]
    pub(crate) callback: WalCallback,
    pub(crate) arg: *mut c_void,
}

/// A registered pre-update hook.
pub struct PreupdateHook {
    #[allow(dead_code)]
    pub(crate) callback: PreupdateCallback,
    pub(crate) arg: *mut c_void,
}

unsafe fn sqlite3_update_hook_inner(
    db: *mut sqlite3,
    callback: Option<UpdateCallback>,
    arg: *mut c_void,
) -> *mut c_void {
    if db.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    let previous = db
        .update_hook
        .take()
        .map_or(core::ptr::null_mut(), |hook| hook.arg);
    if let Some(callback) = callback {
        db.update_hook = Some(UpdateHook { callback, arg });
    }
    refresh_change_hooks(db);
    previous
}

/// Registers the update hook (`sqlite3_update_hook`).
///
/// Returns the previous hook argument, or NULL. The callback runs for every
/// inserted, updated or deleted row of a rowid table, with the operation
/// code, the database and table names and the rowid (after an update). As in
/// SQLite it does not run for WITHOUT ROWID tables, nor for rows removed by an
/// `ON CONFLICT REPLACE` conflict.
///
/// # Safety
///
/// `db` must be NULL or a live connection; `callback` must be NULL or a valid
/// function pointer and `arg` must remain valid while registered.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_update_hook(
    db: *mut sqlite3,
    callback: Option<UpdateCallback>,
    arg: *mut c_void,
) -> *mut c_void {
    crate::ffi_catch_unwind(std::ptr::null_mut(), || unsafe {
        sqlite3_update_hook_inner(db, callback, arg)
    })
}

unsafe fn sqlite3_commit_hook_inner(
    db: *mut sqlite3,
    callback: Option<CommitCallback>,
    arg: *mut c_void,
) -> *mut c_void {
    if db.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    let previous = db
        .commit_hook
        .take()
        .map_or(core::ptr::null_mut(), |hook| hook.arg);
    if let Some(callback) = callback {
        db.commit_hook = Some(CommitHook { callback, arg });
    }
    refresh_change_hooks(db);
    previous
}

/// Registers the commit hook (`sqlite3_commit_hook`).
///
/// Returns the previous hook argument, or NULL.
///
/// # Safety
///
/// See [`sqlite3_update_hook`].
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_commit_hook(
    db: *mut sqlite3,
    callback: Option<CommitCallback>,
    arg: *mut c_void,
) -> *mut c_void {
    crate::ffi_catch_unwind(std::ptr::null_mut(), || unsafe {
        sqlite3_commit_hook_inner(db, callback, arg)
    })
}

unsafe fn sqlite3_rollback_hook_inner(
    db: *mut sqlite3,
    callback: Option<RollbackCallback>,
    arg: *mut c_void,
) -> *mut c_void {
    if db.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    let previous = db
        .rollback_hook
        .take()
        .map_or(core::ptr::null_mut(), |hook| hook.arg);
    if let Some(callback) = callback {
        db.rollback_hook = Some(RollbackHook { callback, arg });
    }
    refresh_change_hooks(db);
    previous
}

/// Registers the rollback hook (`sqlite3_rollback_hook`).
///
/// Returns the previous hook argument, or NULL.
///
/// # Safety
///
/// See [`sqlite3_update_hook`].
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_rollback_hook(
    db: *mut sqlite3,
    callback: Option<RollbackCallback>,
    arg: *mut c_void,
) -> *mut c_void {
    crate::ffi_catch_unwind(std::ptr::null_mut(), || unsafe {
        sqlite3_rollback_hook_inner(db, callback, arg)
    })
}

unsafe fn sqlite3_wal_hook_inner(
    db: *mut sqlite3,
    callback: Option<WalCallback>,
    arg: *mut c_void,
) -> *mut c_void {
    if db.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    let previous = db
        .wal_hook
        .take()
        .map_or(core::ptr::null_mut(), |hook| hook.arg);
    if let Some(callback) = callback {
        db.wal_hook = Some(WalHook { callback, arg });
    }
    refresh_change_hooks(db);
    previous
}

/// Registers the WAL hook (`sqlite3_wal_hook`).
///
/// Returns the previous hook argument, or NULL.
///
/// # Safety
///
/// See [`sqlite3_update_hook`].
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_wal_hook(
    db: *mut sqlite3,
    callback: Option<WalCallback>,
    arg: *mut c_void,
) -> *mut c_void {
    crate::ffi_catch_unwind(std::ptr::null_mut(), || unsafe {
        sqlite3_wal_hook_inner(db, callback, arg)
    })
}

unsafe fn sqlite3_preupdate_hook_inner(
    db: *mut sqlite3,
    callback: Option<PreupdateCallback>,
    arg: *mut c_void,
) -> *mut c_void {
    if db.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    let previous = db
        .preupdate_hook
        .take()
        .map_or(core::ptr::null_mut(), |hook| hook.arg);
    if let Some(callback) = callback {
        db.preupdate_hook = Some(PreupdateHook { callback, arg });
    }
    refresh_change_hooks(db);
    previous
}

/// Registers the pre-update hook (`sqlite3_preupdate_hook`).
///
/// Returns the previous hook argument, or NULL.
///
/// # Safety
///
/// See [`sqlite3_update_hook`].
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_preupdate_hook(
    db: *mut sqlite3,
    callback: Option<PreupdateCallback>,
    arg: *mut c_void,
) -> *mut c_void {
    crate::ffi_catch_unwind(std::ptr::null_mut(), || unsafe {
        sqlite3_preupdate_hook_inner(db, callback, arg)
    })
}

unsafe fn sqlite3_preupdate_count_inner(_db: *mut sqlite3) -> c_int {
    let state = preupdate_state();
    if state.is_null() {
        return 0;
    }
    // SAFETY: the pointer is valid until the callback that set it returns.
    let state = unsafe { &*state };
    c_int::try_from(state.old.len().max(state.new.len())).unwrap_or(c_int::MAX)
}

/// Number of columns in the row being changed (`sqlite3_preupdate_count`).
///
/// Returns 0 when no pre-update callback is running.
///
/// # Safety
///
/// `db` must be the connection passed to the running callback.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_preupdate_count(_db: *mut sqlite3) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_preupdate_count_inner(_db) })
}

unsafe fn sqlite3_preupdate_depth_inner(_db: *mut sqlite3) -> c_int {
    let state = preupdate_state();
    if state.is_null() {
        return 0;
    }
    // SAFETY: the pointer is valid until the callback that set it returns.
    unsafe { &*state }.depth
}

/// Trigger/foreign-key depth of the running callback
/// (`sqlite3_preupdate_depth`).
///
/// Returns 0 when no pre-update callback is running.
///
/// # Safety
///
/// `db` must be the connection passed to the running callback.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_preupdate_depth(_db: *mut sqlite3) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_preupdate_depth_inner(_db) })
}

unsafe fn sqlite3_preupdate_old_inner(
    _db: *mut sqlite3,
    index: c_int,
    slot: *mut *mut sqlite3_value,
) -> c_int {
    let state = preupdate_state();
    if state.is_null() || slot.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: the pointer is valid until the callback that set it returns.
    let state = unsafe { &mut *state };
    let Ok(index) = usize::try_from(index) else {
        return SQLITE_RANGE;
    };
    let Some(value) = state.old.get_mut(index) else {
        return SQLITE_RANGE;
    };
    // SAFETY: slot is writable per the caller contract.
    unsafe { *slot = value };
    SQLITE_OK
}

/// Column of the row before the change (`sqlite3_preupdate_old`).
///
/// Only meaningful in an UPDATE or DELETE callback; the returned value is
/// valid until the callback returns.
///
/// # Safety
///
/// `db` must be the connection passed to the running callback and `slot`
/// must be writable for one pointer.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_preupdate_old(
    _db: *mut sqlite3,
    index: c_int,
    slot: *mut *mut sqlite3_value,
) -> c_int {
    crate::ffi_catch_unwind(SQLITE_ERROR, || unsafe {
        sqlite3_preupdate_old_inner(_db, index, slot)
    })
}

unsafe fn sqlite3_preupdate_new_inner(
    _db: *mut sqlite3,
    index: c_int,
    slot: *mut *mut sqlite3_value,
) -> c_int {
    let state = preupdate_state();
    if state.is_null() || slot.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: the pointer is valid until the callback that set it returns.
    let state = unsafe { &mut *state };
    let Ok(index) = usize::try_from(index) else {
        return SQLITE_RANGE;
    };
    let Some(value) = state.new.get_mut(index) else {
        return SQLITE_RANGE;
    };
    // SAFETY: slot is writable per the caller contract.
    unsafe { *slot = value };
    SQLITE_OK
}

/// Column of the row after the change (`sqlite3_preupdate_new`).
///
/// Only meaningful in an INSERT or UPDATE callback; the returned value is
/// valid until the callback returns.
///
/// # Safety
///
/// `db` must be the connection passed to the running callback and `slot`
/// must be writable for one pointer.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_preupdate_new(
    _db: *mut sqlite3,
    index: c_int,
    slot: *mut *mut sqlite3_value,
) -> c_int {
    crate::ffi_catch_unwind(SQLITE_ERROR, || unsafe {
        sqlite3_preupdate_new_inner(_db, index, slot)
    })
}

unsafe fn sqlite3_preupdate_blobwrite_inner(db: *mut sqlite3) -> c_int {
    let _ = db;
    -1
}

/// Column written by `sqlite3_blob_write` (`sqlite3_preupdate_blobwrite`).
///
/// This implementation writes blobs with ordinary UPDATE statements, so the
/// special DELETE-during-blob-write case never occurs and this returns -1,
/// as SQLite does outside that case.
///
/// # Safety
///
/// `db` must be NULL or a live connection.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_preupdate_blobwrite(db: *mut sqlite3) -> c_int {
    crate::ffi_catch_unwind(-1, || unsafe { sqlite3_preupdate_blobwrite_inner(db) })
}

unsafe fn sqlite3_trace_v2_inner(
    db: *mut sqlite3,
    mask: u32,
    callback: Option<TraceCallback>,
    arg: *mut c_void,
) -> c_int {
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    db.trace_v2 = match callback {
        Some(callback) if mask != 0 => Some((mask, callback, arg)),
        _ => None,
    };
    SQLITE_OK
}

/// Registers a trace callback (`sqlite3_trace_v2`).
///
/// The callback receives the events selected by `mask` ([`SQLITE_TRACE_STMT`],
/// [`SQLITE_TRACE_PROFILE`], [`SQLITE_TRACE_ROW`], [`SQLITE_TRACE_CLOSE`]). A
/// NULL callback or an empty mask removes it. Returns `SQLITE_OK` (and
/// `SQLITE_MISUSE` for a NULL connection), as SQLite documents.
///
/// # Safety
///
/// `db` must be NULL or a live connection; `callback` must be NULL or a valid
/// function pointer and `arg` must stay valid while it is registered.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_trace_v2(
    db: *mut sqlite3,
    mask: u32,
    callback: Option<TraceCallback>,
    arg: *mut c_void,
) -> c_int {
    crate::ffi_catch_unwind(SQLITE_ERROR, || unsafe {
        sqlite3_trace_v2_inner(db, mask, callback, arg)
    })
}

unsafe fn sqlite3_wal_autocheckpoint_inner(db: *mut sqlite3, n: c_int) -> c_int {
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    db.wal_autocheckpoint = n.max(0);
    db.wal_hook = None;
    if let Some(pager) = db.pager.as_mut() {
        pager.settings_mut().wal_autocheckpoint = u32::try_from(n.max(0)).unwrap_or(0);
    }
    refresh_change_hooks(db);
    SQLITE_OK
}

/// Sets the WAL auto-checkpoint threshold in pages (`sqlite3_wal_autocheckpoint`).
///
/// Like SQLite, this replaces any registered WAL hook with the built-in
/// automatic checkpoint behaviour; a threshold of 0 or less disables it.
///
/// # Safety
///
/// `db` must be NULL or a live connection.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_wal_autocheckpoint(db: *mut sqlite3, n: c_int) -> c_int {
    crate::ffi_catch_unwind(SQLITE_ERROR, || unsafe {
        sqlite3_wal_autocheckpoint_inner(db, n)
    })
}

/// Checkpoint mode: do not wait for readers (`sqlite3_wal_checkpoint_v2`).
pub const SQLITE_CHECKPOINT_PASSIVE: c_int = 0;
/// Checkpoint mode: wait for readers and writers.
pub const SQLITE_CHECKPOINT_FULL: c_int = 1;
/// Checkpoint mode: also wait until readers use the database file only.
pub const SQLITE_CHECKPOINT_RESTART: c_int = 2;
/// Checkpoint mode: also truncate the log.
pub const SQLITE_CHECKPOINT_TRUNCATE: c_int = 3;
/// Checkpoint mode: checkpoint nothing, only report the counts.
pub const SQLITE_CHECKPOINT_NOOP: c_int = 4;

unsafe fn sqlite3_wal_checkpoint_v2_inner(
    db: *mut sqlite3,
    z_db: *const c_char,
    mode: c_int,
    pn_log: *mut c_int,
    pn_ckpt: *mut c_int,
) -> c_int {
    if !pn_log.is_null() {
        // SAFETY: writable per the caller contract.
        unsafe { *pn_log = -1 };
    }
    if !pn_ckpt.is_null() {
        // SAFETY: writable per the caller contract.
        unsafe { *pn_ckpt = -1 };
    }
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    if !z_db.is_null() {
        // SAFETY: z_db is a valid C string per the caller contract.
        let name = unsafe { core::ffi::CStr::from_ptr(z_db) }.to_bytes();
        if !name.eq_ignore_ascii_case(b"main") {
            db.set_error(SQLITE_ERROR, "unknown database");
            return SQLITE_ERROR;
        }
    }
    if !(SQLITE_CHECKPOINT_PASSIVE..=SQLITE_CHECKPOINT_NOOP).contains(&mode) {
        db.set_error(SQLITE_MISUSE, "invalid checkpoint mode");
        return SQLITE_MISUSE;
    }
    let Some(pager) = db.pager.as_mut() else {
        db.set_error(SQLITE_MISUSE, "database connection is not open");
        return SQLITE_MISUSE;
    };
    let Some((frames, backfilled)) = pager.wal_frames() else {
        // Not in WAL mode: SQLITE_OK with the counts left at -1.
        return SQLITE_OK;
    };
    if mode == SQLITE_CHECKPOINT_NOOP {
        if !pn_log.is_null() {
            // SAFETY: writable per the caller contract.
            unsafe { *pn_log = c_int::try_from(frames).unwrap_or(c_int::MAX) };
        }
        if !pn_ckpt.is_null() {
            // SAFETY: writable per the caller contract.
            unsafe { *pn_ckpt = c_int::try_from(backfilled).unwrap_or(c_int::MAX) };
        }
        return SQLITE_OK;
    }
    match pager.checkpoint() {
        Ok(()) => {
            if !pn_log.is_null() {
                // SAFETY: writable per the caller contract.
                unsafe { *pn_log = c_int::try_from(frames).unwrap_or(c_int::MAX) };
            }
            if !pn_ckpt.is_null() {
                // SAFETY: writable per the caller contract.
                unsafe { *pn_ckpt = c_int::try_from(frames).unwrap_or(c_int::MAX) };
            }
            SQLITE_OK
        }
        Err(err) => {
            let code = crate::error::code_for(&err);
            db.set_error(code, crate::error::message_for(&err));
            code
        }
    }
}

/// Checkpoints a WAL database (`sqlite3_wal_checkpoint_v2`).
///
/// Calls the pager's real checkpoint, which writes every committed frame
/// back and restarts the log, so RESTART and TRUNCATE are satisfied and
/// PASSIVE/FULL are accepted with that same effect. `pn_log` receives the
/// log size in frames before the checkpoint and `pn_ckpt` the number of
/// frames checkpointed; both are -1 when the database is not in WAL mode.
///
/// # Safety
///
/// `db` must be NULL or a live connection; `z_db` must be NULL or a valid
/// NUL-terminated string; `pn_log` and `pn_ckpt` must be NULL or writable.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_wal_checkpoint_v2(
    db: *mut sqlite3,
    z_db: *const c_char,
    mode: c_int,
    pn_log: *mut c_int,
    pn_ckpt: *mut c_int,
) -> c_int {
    crate::ffi_catch_unwind(SQLITE_ERROR, || unsafe {
        sqlite3_wal_checkpoint_v2_inner(db, z_db, mode, pn_log, pn_ckpt)
    })
}

unsafe fn sqlite3_wal_checkpoint_inner(db: *mut sqlite3, z_db: *const c_char) -> c_int {
    // SAFETY: forwarded contract from the caller.
    unsafe { sqlite3_wal_checkpoint_v2(db, z_db, 0, core::ptr::null_mut(), core::ptr::null_mut()) }
}

/// Checkpoints a WAL database (`sqlite3_wal_checkpoint`).
///
/// # Safety
///
/// `db` must be NULL or a live connection and `z_db` must be NULL or a valid
/// NUL-terminated string.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_wal_checkpoint(db: *mut sqlite3, z_db: *const c_char) -> c_int {
    crate::ffi_catch_unwind(SQLITE_ERROR, || unsafe {
        sqlite3_wal_checkpoint_inner(db, z_db)
    })
}
