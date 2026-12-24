//! Callback registration: update, commit, rollback, WAL and pre-update hooks.
//!
//! The update, commit and rollback hooks are invoked by the engine: the
//! pager reports row changes and transaction end through
//! [`ChangeHooks`], and the bridge below calls the registered C function.
//!
//! Still missing core hooks, precisely:
//! - before/after row images for `sqlite3_preupdate_hook`;
//! - a WAL-append notification carrying the database name and frame count for
//!   `sqlite3_wal_hook`.
//!
//! As SQLite documents, a hook callback must not modify the database
//! connection that invoked it.

use core::ffi::{c_char, c_int, c_void};
use std::ffi::CString;

use rusty_sqlite::storage::pager::{ChangeHooks, ChangeOp};

use crate::{SQLITE_ERROR, SQLITE_MISUSE, SQLITE_OK, db::sqlite3, value::sqlite3_value};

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
/// A pre-update-hook callback (`xPreupdate`).
pub type PreupdateCallback = unsafe extern "C" fn(
    *mut c_void,
    *mut sqlite3,
    c_int,
    *const c_char,
    *const c_char,
    i64,
    *mut sqlite3_value,
    *mut sqlite3_value,
);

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
    update: Option<(UpdateCallback, *mut c_void)>,
    commit: Option<(CommitCallback, *mut c_void)>,
    rollback: Option<(RollbackCallback, *mut c_void)>,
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
    let update = db
        .update_hook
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
    if let Some(pager) = db.pager.as_mut() {
        pager.set_change_hooks(Some(Box::new(ChangeHookBridge {
            update,
            commit,
            rollback,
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
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_update_hook(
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

/// Registers the commit hook (`sqlite3_commit_hook`).
///
/// Returns the previous hook argument, or NULL.
///
/// # Safety
///
/// See [`sqlite3_update_hook`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_commit_hook(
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

/// Registers the rollback hook (`sqlite3_rollback_hook`).
///
/// Returns the previous hook argument, or NULL.
///
/// # Safety
///
/// See [`sqlite3_update_hook`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_rollback_hook(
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

/// Registers the WAL hook (`sqlite3_wal_hook`).
///
/// Returns the previous hook argument, or NULL.
///
/// # Safety
///
/// See [`sqlite3_update_hook`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_wal_hook(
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
    previous
}

/// Registers the pre-update hook (`sqlite3_preupdate_hook`).
///
/// Returns the previous hook argument, or NULL.
///
/// # Safety
///
/// See [`sqlite3_update_hook`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_preupdate_hook(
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
    previous
}

/// Sets the WAL auto-checkpoint threshold in pages (`sqlite3_wal_autocheckpoint`).
///
/// The value is stored; the pager performs its own automatic checkpoint when
/// the log grows, so the FFI threshold is not consulted.
///
/// # Safety
///
/// `db` must be NULL or a live connection.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_wal_autocheckpoint(db: *mut sqlite3, n: c_int) -> c_int {
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: db is a live handle per the caller contract.
    unsafe { &mut *db }.wal_autocheckpoint = n.max(0);
    SQLITE_OK
}

/// Checkpoints a WAL database (`sqlite3_wal_checkpoint_v2`).
///
/// Calls the pager's real checkpoint. `pn_log` and `pn_ckpt` receive 0 on
/// success because the pager does not report frame counts. The `mode`
/// argument is accepted; TRUNCATE/RESTART behave like PASSIVE.
///
/// # Safety
///
/// `db` must be NULL or a live connection; `z_db` must be NULL or a valid
/// NUL-terminated string; `pn_log` and `pn_ckpt` must be NULL or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_wal_checkpoint_v2(
    db: *mut sqlite3,
    z_db: *const c_char,
    _mode: c_int,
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
    let Some(pager) = db.pager.as_mut() else {
        db.set_error(SQLITE_MISUSE, "database connection is not open");
        return SQLITE_MISUSE;
    };
    match pager.checkpoint() {
        Ok(()) => {
            if !pn_log.is_null() {
                // SAFETY: writable per the caller contract.
                unsafe { *pn_log = 0 };
            }
            if !pn_ckpt.is_null() {
                // SAFETY: writable per the caller contract.
                unsafe { *pn_ckpt = 0 };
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

/// Checkpoints a WAL database (`sqlite3_wal_checkpoint`).
///
/// # Safety
///
/// `db` must be NULL or a live connection and `z_db` must be NULL or a valid
/// NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_wal_checkpoint(db: *mut sqlite3, z_db: *const c_char) -> c_int {
    // SAFETY: forwarded contract from the caller.
    unsafe { sqlite3_wal_checkpoint_v2(db, z_db, 0, core::ptr::null_mut(), core::ptr::null_mut()) }
}
